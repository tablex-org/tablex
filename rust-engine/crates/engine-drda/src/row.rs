//! Rows of the query data (QRYDTA): the bytes are decoded into `Value`s that borrow from them.
//!
//! A row is `SQLCA indicator`, `data group indicator`, then the cells. The SQLCA indicator is 0xFF for
//! the null SQLCA; a non-null SQLCA in the row stream is a status in the middle of the answer set:
//! SQLCODE +100 ends it, a negative SQLCODE is an error. A cell is its null indicator (nullable columns:
//! a negative value means NULL) and the value as `Wire` describes it. Rows can end in the middle in a
//! block; the rest comes with the next block.

use std::borrow::Cow;

use crate::error::{protocol, Error};
use crate::fdoca::{LobKind, Wire, WireCol};
use crate::reader::{Reader, Short};
use crate::sqlca::{self, Sqlca};
use crate::value::{self, Value};

pub(crate) enum Fail {
    /// The buffer ends inside the row.
    Short,
    Bad(Error),
}

impl From<Short> for Fail {
    fn from(_: Short) -> Self {
        Fail::Short
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        Fail::Bad(e)
    }
}

type Cell<T> = Result<T, Fail>;

/// The externalized values (EXTDTA objects) that came with the block, in the order the rows use them.
pub(crate) struct Lobs<'a> {
    pub items: Vec<&'a [u8]>,
    pub next: usize,
}

/// Why `decode_rows` stopped.
pub(crate) enum Stop {
    /// All of the buffer was consumed or ends inside a row.
    NeedMore,
    /// A non-null SQLCA in the row stream.
    Status(Sqlca),
}

pub(crate) struct Decoded {
    /// Bytes of the buffer that belong to complete rows (and the status that ended them).
    pub consumed: usize,
    pub stop: Stop,
}

/// Decodes the complete rows of `buf`, calling `visit` for each.
pub(crate) fn decode_rows<'a, 'l: 'a>(
    cols: &[WireCol],
    buf: &'a [u8],
    le: bool,
    lobs: &mut Lobs<'l>,
    visit: &mut dyn FnMut(&[Value<'_>]),
) -> Result<Decoded, Error> {
    let mut r = Reader::new(buf, le);
    let mut row: Vec<Value<'a>> = Vec::with_capacity(cols.len());
        while !r.is_empty() {
        let start = r.pos;
        let lob_start = lobs.next;
        row.clear();
        match one_row(&mut r, cols, lobs, &mut row) {
            Ok(None) => {
                visit(&row);
            }
            Ok(Some(ca)) => return Ok(Decoded { consumed: r.pos, stop: Stop::Status(ca) }),
            Err(Fail::Short) => {
                lobs.next = lob_start;
                return Ok(Decoded { consumed: start, stop: Stop::NeedMore });
            }
            Err(Fail::Bad(e)) => return Err(e),
        }
    }
    Ok(Decoded { consumed: r.pos, stop: Stop::NeedMore })
}

/// `Ok(None)`: a row was read into `row`. `Ok(Some(ca))`: the row stream carries a status instead.
fn one_row<'a, 'l: 'a>(r: &mut Reader<'a>, cols: &[WireCol], lobs: &mut Lobs<'l>, row: &mut Vec<Value<'a>>) -> Cell<Option<Sqlca>> {
    let mark = r.pos;
    let status = if r.u8()? == 0xFF {
        None
    } else {
        r.pos = mark;
        sqlca::read(r)?
    };
    let data_present = r.u8()? != 0xFF;
    if let Some(ca) = &status {
        if ca.diag_present {
            return Err(Fail::Bad(protocol("a status in the answer set carries diagnostics this client does not read")));
        }
        if !data_present {
            return Ok(status);
        }
    } else if !data_present {
        return Err(Fail::Bad(protocol("a row without data and without status")));
    }
    for col in cols {
        row.push(cell(r, col, lobs)?);
    }
    Ok(None)
}

fn utf8<'a>(b: &'a [u8]) -> Cell<Cow<'a, str>> {
    std::str::from_utf8(b).map(Cow::Borrowed).map_err(|_| Fail::Bad(protocol("character data that is not UTF-8")))
}

fn cell<'a, 'l: 'a>(r: &mut Reader<'a>, col: &WireCol, lobs: &mut Lobs<'l>) -> Cell<Value<'a>> {
    if col.nullable && (r.u8()? as i8) < 0 {
        return Ok(Value::Null);
    }
    Ok(match col.wire {
        Wire::Int2 => Value::SmallInt(r.i16()?),
        Wire::Int4 => Value::Int(r.i32()?),
        Wire::Int8 => Value::BigInt(r.i64()?),
        Wire::Float4 => Value::Real(f32::from_bits(r.i32()? as u32)),
        Wire::Float8 => Value::Double(f64::from_bits(r.i64()? as u64)),
        Wire::Decimal { bytes, scale } => Value::Decimal(value::packed_decimal(r.bytes(bytes as usize)?, scale)?),
        Wire::DecFloat { bytes } => Value::DecFloat(value::decfloat(r.bytes(bytes as usize)?)?),
        Wire::Bool => Value::Bool(r.i16()? != 0),
        Wire::Char { n } => Value::Text(utf8(r.bytes(n as usize)?)?),
        Wire::VarChar => {
            let n = r.len16()?;
            Value::Text(utf8(r.bytes(n)?)?)
        }
        Wire::Graphic { n } => Value::Text(Cow::Owned(value::utf16be(r.bytes(n as usize * 2)?)?)),
        Wire::VarGraphic => {
            let n = r.len16()?;
            Value::Text(Cow::Owned(value::utf16be(r.bytes(n * 2)?)?))
        }
        Wire::Bytes { n } => Value::Bytes(r.bytes(n as usize)?),
        Wire::VarBytes => {
            let n = r.len16()?;
            Value::Bytes(r.bytes(n)?)
        }
        Wire::Date { n } => Value::Date(value::date(r.bytes(n as usize)?)?),
        Wire::Time { n } => Value::Time(value::time(r.bytes(n as usize)?)?),
        Wire::Timestamp { n } => Value::Timestamp(value::timestamp(r.bytes(n as usize)?)?),
        Wire::Lob(kind) => lob(r, kind, col.nullable, lobs)?,
    })
}

/// A large object: mode byte, 8-byte length (high bit: not known yet), then in mode 1 the bytes
/// follow; in mode 2 they come in an EXTDTA object after the rows.
fn lob<'a, 'l: 'a>(r: &mut Reader<'a>, kind: LobKind, nullable: bool, lobs: &mut Lobs<'l>) -> Cell<Value<'a>> {
    let mode = r.u8()?;
    let head = r.bytes(8)?;
    let raw = u64::from_be_bytes(head.try_into().unwrap());
    let unknown = raw >> 63 == 1;
    let len = (raw & !(1 << 63)) as usize;
    let data: &'a [u8] = match mode {
        1 => r.bytes(len)?,
        2 => {
            if !unknown && len == 0 {
                &[]
            } else {
                // not here yet: the server sends the EXTDTAs of a row with the next reply
                let item = lobs.items.get(lobs.next).copied().ok_or(Fail::Short)?;
                lobs.next += 1;
                // a nullable column's object starts with its own null indicator; a NOT NULL one has none
                if nullable {
                    match item.split_first() {
                        Some((&ind, _)) if (ind as i8) < 0 => return Ok(Value::Null),
                        Some((_, rest)) => rest,
                        None => &[],
                    }
                } else {
                    item
                }
            }
        }
        m => return Err(Fail::Bad(protocol(format!("large object in mode {m}, which this client does not read")))),
    };
    Ok(match kind {
        LobKind::Blob => Value::Bytes(data),
        LobKind::Clob | LobKind::Xml => Value::Text(utf8(data)?),
        LobKind::Dbclob => Value::Text(Cow::Owned(value::utf16be(data)?)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(wire: Wire, nullable: bool) -> WireCol {
        WireCol { wire, nullable, length: 0 }
    }

    fn run(cols: &[WireCol], buf: &[u8], lobs: Vec<&[u8]>) -> (Vec<String>, Decoded) {
        let mut out = Vec::new();
        let mut l = Lobs { items: lobs, next: 0 };
        let d = decode_rows(cols, buf, true, &mut l, &mut |row| {
            out.push(row.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|"));
        })
        .unwrap_or_else(|e| panic!("{e}"));
        (out, d)
    }

    // The bytes are rows the live server sent for `select id, c_vchar, c_int`.
    #[test]
    fn rows_with_nulls_and_text() {
        let cols = [col(Wire::Int4, false), col(Wire::VarChar, true), col(Wire::Int4, true)];
        let buf = [
            0xFF, 0x00, 1, 0, 0, 0, 0x00, 0x00, 0x07, b'h', 0xE1, 0xBA, 0xBF, b'l', b'l', b'o', 0x00, 0x40, 0xE2, 0x01, 0x00, // row 1
            0xFF, 0x00, 2, 0, 0, 0, 0xFF, 0xFF, // row 2: both null
        ];
        let (rows, d) = run(&cols, &buf, vec![]);
        assert_eq!(rows, ["1|hếllo|123456", "2|NULL|NULL"]);
        assert_eq!(d.consumed, buf.len());
        assert!(matches!(d.stop, Stop::NeedMore));
    }

    #[test]
    fn a_row_cut_in_the_middle_waits_for_the_rest() {
        let cols = [col(Wire::Int4, false), col(Wire::VarChar, true)];
        let buf = [0xFF, 0x00, 1, 0, 0, 0, 0x00, 0x00, 0x03, b'a', b'b', b'c', 0xFF, 0x00, 2, 0, 0, 0, 0x00, 0x00, 0x05, b'x'];
        let (rows, d) = run(&cols, &buf, vec![]);
        assert_eq!(rows, ["1|abc"]);
        assert_eq!(d.consumed, 12);
        // the remainder joins the next block
        let mut rest = buf[12..].to_vec();
        rest.extend_from_slice(b"yzzz");
        let (rows, d) = run(&cols, &rest, vec![]);
        assert_eq!(rows, ["2|xyzzz"]);
        assert_eq!(d.consumed, rest.len());
        // cut at every byte: never an error, never a wrong row
        for cut in 0..buf.len() {
            let (rows, _) = run(&cols, &buf[..cut], vec![]);
            assert!(rows.len() <= 1, "cut {cut}");
        }
    }

    #[test]
    fn end_of_data_status_in_the_stream() {
        let cols = [col(Wire::Int4, false)];
        let mut buf = vec![0xFF, 0x00, 7, 0, 0, 0];
        // SQLCA: present, SQLCODE 100, SQLSTATE 02000, SQLERRP, no exceptions group; data group null
        buf.push(0x00);
        buf.extend_from_slice(&100i32.to_le_bytes());
        buf.extend_from_slice(b"02000SQLRI01F");
        buf.extend_from_slice(&[0xFF, 0xFF, 0xFF]); // no exceptions group, no diagnostics group, no data
        let (rows, d) = run(&cols, &buf, vec![]);
        assert_eq!(rows, ["7"]);
        match d.stop {
            Stop::Status(ca) => assert_eq!((ca.sqlcode, ca.sqlstate.as_str()), (100, "02000")),
            _ => panic!("no status"),
        }
        assert_eq!(d.consumed, buf.len());
    }

    #[test]
    fn large_objects_inline_and_externalized() {
        let cols = [col(Wire::Lob(LobKind::Blob), true), col(Wire::Lob(LobKind::Clob), true), col(Wire::Lob(LobKind::Xml), true), col(Wire::Lob(LobKind::Dbclob), true), col(Wire::Lob(LobKind::Blob), true)];
        let mut buf = vec![0xFF, 0x00];
        // BLOB mode 1, 2 bytes inline
        buf.extend_from_slice(&[0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 2, 0xCA, 0xFE]);
        // CLOB mode 2, 9 bytes in EXTDTA
        buf.extend_from_slice(&[0x00, 0x02, 0, 0, 0, 0, 0, 0, 0, 9]);
        // XML mode 2, unknown length
        buf.extend_from_slice(&[0x00, 0x02, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        // DBCLOB mode 2, 2 characters
        buf.extend_from_slice(&[0x00, 0x02, 0, 0, 0, 0, 0, 0, 0, 2]);
        // NULL
        buf.push(0xFF);
        let lobs: Vec<&[u8]> = vec![b"\x00clob text", b"\x00<a>1</a>", b"\x00\x00\x68\x1E\xBF"];
        let (rows, d) = run(&cols, &buf, lobs);
        assert_eq!(rows, ["CAFE|clob text|<a>1</a>|hế|NULL"]);
        assert_eq!(d.consumed, buf.len());
    }

    #[test]
    fn an_externalized_nullable_value_with_a_negative_indicator_is_null() {
        let cols = [col(Wire::Lob(LobKind::Clob), true), col(Wire::Lob(LobKind::Blob), true)];
        let mut buf = vec![0xFF, 0x00];
        buf.extend_from_slice(&[0x00, 0x02, 0, 0, 0, 0, 0, 0, 0, 3]);
        buf.extend_from_slice(&[0x00, 0x02, 0, 0, 0, 0, 0, 0, 0, 2]);
        let (rows, d) = run(&cols, &buf, vec![&[0xFF], b"\x00\xCA\xFE"]);
        assert_eq!(rows, ["NULL|CAFE"]);
        assert_eq!(d.consumed, buf.len());
    }

    #[test]
    fn externalized_values_of_not_null_columns_have_no_indicator_byte() {
        let cols = [col(Wire::Lob(LobKind::Clob), false), col(Wire::Lob(LobKind::Blob), false)];
        let mut buf = vec![0xFF, 0x00];
        buf.extend_from_slice(&[0x02, 0, 0, 0, 0, 0, 0, 0, 5]);
        buf.extend_from_slice(&[0x02, 0, 0, 0, 0, 0, 0, 0, 2]);
        let (rows, d) = run(&cols, &buf, vec![b"CREAT", &[0xCA, 0xFE]]);
        assert_eq!(rows, ["CREAT|CAFE"]);
        assert_eq!(d.consumed, buf.len());
    }

    #[test]
    fn graphic_decimal_temporal_and_binary_cells() {
        let cols = [
            col(Wire::Graphic { n: 2 }, true),
            col(Wire::VarGraphic, true),
            col(Wire::Decimal { bytes: 3, scale: 2 }, true),
            col(Wire::Date { n: 10 }, true),
            col(Wire::Timestamp { n: 19 }, true),
            col(Wire::Bool, false),
            col(Wire::VarBytes, true),
            col(Wire::Float8, true),
            col(Wire::Int8, true),
        ];
        let mut buf = vec![0xFF, 0x00];
        buf.extend_from_slice(&[0, 0, 0x78, 0, 0x79]);
        buf.extend_from_slice(&[0, 0, 1, 0x1E, 0xBF]);
        buf.extend_from_slice(&[0, 0x12, 0x34, 0x5C]);
        buf.push(0);
        buf.extend_from_slice(b"2024-02-29");
        buf.push(0);
        buf.extend_from_slice(b"2024-02-29-13.45.59");
        buf.extend_from_slice(&[1, 0]);
        buf.extend_from_slice(&[0, 0, 2, 0xAA, 0xBB]);
        buf.push(0);
        buf.extend_from_slice(&2.5f64.to_le_bytes());
        buf.push(0);
        buf.extend_from_slice(&(-9i64).to_le_bytes());
        let (rows, _) = run(&cols, &buf, vec![]);
        assert_eq!(rows, ["xy|ế|123.45|2024-02-29|2024-02-29 13:45:59|true|AABB|2.5|-9"]);
    }

    #[test]
    fn bad_utf8_is_an_error() {
        let cols = [col(Wire::VarChar, false)];
        let buf = [0xFF, 0x00, 0x00, 0x01, 0xFF];
        let mut l = Lobs { items: vec![], next: 0 };
        assert!(decode_rows(&cols, &buf, true, &mut l, &mut |_| {}).is_err());
    }
}
