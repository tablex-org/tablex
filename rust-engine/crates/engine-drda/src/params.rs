//! Input parameters: the SQLDTA object that carries the values of a statement's parameter markers.
//!
//! The values travel with a late descriptor (FDODSC): one group (SQLDTAGRP) with a 3-byte entry per
//! parameter, the DRDA type and a length override, and a row layout that names the group. The values
//! themselves are the FDODTA: a null indicator byte per parameter (every parameter is sent as the
//! nullable form of its type), then the value in the byte order of the type definition. Large strings
//! and binaries are sent as generalized strings: a mode byte (2) and an 8-byte length in the FDODTA, the
//! bytes in an EXTDTA object of their own that follows the SQLDTA.

use crate::ddm::put_bytes;
use crate::error::{Error, Result};
use crate::value::{self, Decimal};

/// One bound value. Dates, times and timestamps are ISO text (`2024-02-29`, `13:45:59`,
/// `2024-02-29 13:45:59.123456`); the server converts a value to the type of the column or the
/// expression it meets, with the rules of an assignment.
#[derive(Debug, Clone, PartialEq)]
pub enum Param<'a> {
    /// NULL for any type.
    Null,
    Bool(bool),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    Real(f32),
    Double(f64),
    /// DECIMAL with up to 31 digits.
    Decimal(Decimal),
    /// Character data (VARCHAR up to 32672 bytes, CLOB above).
    Text(&'a str),
    /// Binary data (VARBINARY up to 32672 bytes, BLOB above).
    Bytes(&'a [u8]),
    Date(&'a str),
    Time(&'a str),
    Timestamp(&'a str),
}

/// Longest VARCHAR or VARBINARY sent in the row itself; a longer value is a LOB.
const MAX_INLINE: usize = 32672;
/// DECIMAL holds at most 31 digits.
const MAX_DIGITS: usize = 31;

pub(crate) const SQLDTA: u16 = 0x2412;
pub(crate) const EXTDTA: u16 = 0x146C;
const FDODSC: u16 = 0x0010;
const FDODTA: u16 = 0x147A;

// DRDA types: the nullable forms.
const NI4: u8 = 0x03;
const NI2: u8 = 0x05;
const NI8: u8 = 0x17;
const NBF8: u8 = 0x0B;
const NBF4: u8 = 0x0D;
const NFD: u8 = 0x0F;
const ND: u8 = 0x21;
const NT: u8 = 0x23;
const NTS: u8 = 0x25;
const NVCM: u8 = 0x3F;
const NVBIN: u8 = 0xC3;
const NBL: u8 = 0xBF;
const NOB: u8 = 0xC9;
const NOCM: u8 = 0xCF;
/// Length override of a generalized string: bit 15 set, 9 = mode byte and 8-byte length.
const GENERALIZED: u16 = 0x8009;

/// The SQLDTA of a statement execution and the EXTDTA objects that follow it.
#[derive(Debug)]
pub(crate) struct Bound {
    pub sqldta: Vec<u8>,
    pub extdta: Vec<Vec<u8>>,
}

impl Bound {
    /// Adds the SQLDTA and its EXTDTA objects to the chain, after the command they belong to.
    pub(crate) fn push(&self, chain: &mut crate::dss::RequestChain, correlator: u16) {
        chain.push(crate::dss::DssType::Object, correlator, &self.sqldta);
        for ext in &self.extdta {
            chain.push(crate::dss::DssType::Object, correlator, ext);
        }
    }
}

fn bad(index: usize, what: impl std::fmt::Display) -> Error {
    Error::Param(format!("parameter {}: {what}", index + 1))
}

/// Builds the SQLDTA for `params` (not empty).
/// `binary[i]` says the marker `i` is of a binary type (known from the prepared statement): a NULL for it
/// is sent as binary, since a character NULL does not assign to a binary column.
pub(crate) fn bind(params: &[Param<'_>], le: bool, binary: &[bool]) -> Result<Bound> {
    let num = |b: &[u8; 8], n: usize| -> Vec<u8> {
        // `b` holds the little-endian bytes of the number; the first `n` are its width
        if le {
            b[..n].to_vec()
        } else {
            b[..n].iter().rev().copied().collect()
        }
    };
    let mut entries: Vec<(u8, u16)> = Vec::with_capacity(params.len());
    let mut data = vec![0u8]; // the group is present
    let mut extdta = Vec::new();
    for (i, p) in params.iter().enumerate() {
        match p {
            // a character NULL assigns to every type but the binary ones
            Param::Null => {
                entries.push((if binary.get(i).copied().unwrap_or(false) { NVBIN } else { NVCM }, 1));
                data.push(0xFF);
                continue;
            }
            Param::Bool(v) => {
                entries.push((NBL, 2));
                data.push(0);
                data.extend(num(&(*v as u64).to_le_bytes(), 2));
            }
            Param::SmallInt(v) => {
                entries.push((NI2, 2));
                data.push(0);
                data.extend(num(&(*v as i64).to_le_bytes(), 2));
            }
            Param::Int(v) => {
                entries.push((NI4, 4));
                data.push(0);
                data.extend(num(&(*v as i64).to_le_bytes(), 4));
            }
            Param::BigInt(v) => {
                entries.push((NI8, 8));
                data.push(0);
                data.extend(num(&v.to_le_bytes(), 8));
            }
            Param::Real(v) => {
                entries.push((NBF4, 4));
                data.push(0);
                data.extend(num(&(v.to_bits() as u64).to_le_bytes(), 4));
            }
            Param::Double(v) => {
                entries.push((NBF8, 8));
                data.push(0);
                data.extend(num(&v.to_bits().to_le_bytes(), 8));
            }
            Param::Decimal(d) => {
                let digits = d.unscaled.unsigned_abs().to_string().len();
                let precision = digits.max(d.scale as usize).max(1);
                if precision > MAX_DIGITS || d.scale > MAX_DIGITS as u8 {
                    return Err(bad(i, format!("{d} does not fit DECIMAL(31)")));
                }
                entries.push((NFD, (precision as u16) << 8 | d.scale as u16));
                data.push(0);
                data.extend(packed(d.unscaled, precision));
            }
            Param::Text(s) => lob_or_var(&mut entries, &mut data, &mut extdta, NVCM, NOCM, s.as_bytes()),
            Param::Bytes(b) => lob_or_var(&mut entries, &mut data, &mut extdta, NVBIN, NOB, b),
            Param::Date(s) => {
                let d = value::date(s.as_bytes()).map_err(|_| bad(i, format!("{s:?} is not a date (yyyy-mm-dd)")))?;
                entries.push((ND, 10));
                data.push(0);
                data.extend(d.to_string().as_bytes());
            }
            Param::Time(s) => {
                let t = value::time(s.as_bytes()).map_err(|_| bad(i, format!("{s:?} is not a time (hh:mm:ss)")))?;
                entries.push((NT, 8));
                data.push(0);
                data.extend(format!("{:02}.{:02}.{:02}", t.hour, t.minute, t.second).as_bytes());
            }
            Param::Timestamp(s) => {
                let t = value::timestamp(s.as_bytes()).map_err(|_| bad(i, format!("{s:?} is not a timestamp (yyyy-mm-dd hh:mm:ss[.ffffff])")))?;
                let mut text = format!("{}-{:02}.{:02}.{:02}", t.date, t.time.hour, t.time.minute, t.time.second);
                if t.precision > 0 {
                    text.push('.');
                    text.push_str(&format!("{:012}", t.picos)[..t.precision as usize]);
                }
                entries.push((NTS, text.len() as u16));
                data.push(0);
                data.extend(text.as_bytes());
            }
        }
    }
    let mut fdodsc = Vec::with_capacity(entries.len() * 3 + 16);
    for (n, chunk) in entries.chunks(84).enumerate() {
        // a group triplet (with a null indicator for the group), continued by CPT triplets past 84 fields
        fdodsc.push((chunk.len() * 3 + 3) as u8);
        fdodsc.extend_from_slice(if n == 0 { &[0x76, 0xD0] } else { &[0x7F, 0x00] });
        for &(ty, len) in chunk {
            fdodsc.push(ty);
            fdodsc.extend_from_slice(&len.to_be_bytes());
        }
    }
    // the row layout: SQLDTA is one SQLDTAGRP
    fdodsc.extend_from_slice(&[0x06, 0x71, 0xE4, 0xD0, 0x00, 0x01]);
    let mut sqldta = Vec::with_capacity(data.len() + fdodsc.len() + 16);
    crate::ddm::put(&mut sqldta, SQLDTA, |b| {
        put_bytes(b, FDODSC, &fdodsc);
        put_bytes(b, FDODTA, &data);
    });
    let extdta = extdta
        .into_iter()
        .map(|bytes: Vec<u8>| {
            // streamed: length field 0x8004 and no extended length, the data runs to the end of the DSS
            let mut obj = Vec::with_capacity(bytes.len() + 4);
            obj.extend_from_slice(&[0x80, 0x04]);
            obj.extend_from_slice(&EXTDTA.to_be_bytes());
            obj.extend_from_slice(&bytes);
            obj
        })
        .collect();
    Ok(Bound { sqldta, extdta })
}

/// A string or binary value: VARCHAR/VARBINARY in the row up to `MAX_INLINE` bytes, else a LOB whose
/// bytes follow in an EXTDTA (prefixed by the null indicator of the nullable type).
fn lob_or_var(entries: &mut Vec<(u8, u16)>, data: &mut Vec<u8>, extdta: &mut Vec<Vec<u8>>, var: u8, lob: u8, bytes: &[u8]) {
    data.push(0);
    if bytes.len() <= MAX_INLINE {
        entries.push((var, bytes.len().max(1) as u16));
        // the length prefix of the variable-length types is big-endian whatever the byte order
        data.extend((bytes.len() as u16).to_be_bytes());
        data.extend_from_slice(bytes);
    } else {
        entries.push((lob, GENERALIZED));
        data.push(2);
        data.extend((bytes.len() as u64).to_be_bytes());
        let mut ext = Vec::with_capacity(bytes.len() + 1);
        ext.push(0);
        ext.extend_from_slice(bytes);
        extdta.push(ext);
    }
}

/// Packed decimal of `precision` digits: two digits per byte, the last nibble is the sign.
fn packed(unscaled: i128, precision: usize) -> Vec<u8> {
    let bytes = precision / 2 + 1;
    let mut nibbles = vec![0u8; bytes * 2];
    let mut rest = unscaled.unsigned_abs();
    for n in nibbles[..bytes * 2 - 1].iter_mut().rev() {
        *n = (rest % 10) as u8;
        rest /= 10;
    }
    nibbles[bytes * 2 - 1] = if unscaled < 0 { 0x0D } else { 0x0C };
    nibbles.chunks(2).map(|c| c[0] << 4 | c[1]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dsc_and_data(p: &[Param<'_>]) -> (Vec<u8>, Vec<u8>) {
        let b = bind(p, true, &[]).unwrap();
        let (top, _) = crate::ddm::split_object(&b.sqldta).unwrap();
        let kids: Vec<_> = top.children().map(|k| k.unwrap()).collect();
        (kids[0].data.to_vec(), kids[1].data.to_vec())
    }

    #[test]
    fn packed_decimals_are_what_the_reader_reads() {
        for (v, p, s) in [(1234567i128, 7usize, 2u8), (-5, 3, 3), (0, 1, 0), (12345678901234567890123456789012345i128 / 10000, 31, 5), (99, 2, 0), (-99999, 5, 0)] {
            let bytes = packed(v, p);
            assert_eq!(bytes.len(), p / 2 + 1);
            assert_eq!(value::packed_decimal(&bytes, s).unwrap(), Decimal { unscaled: v, scale: s });
        }
        assert_eq!(packed(12345, 5), [0x12, 0x34, 0x5C]);
        assert_eq!(packed(-12, 4), [0x00, 0x01, 0x2D]);
    }

    #[test]
    fn scalars_are_described_and_laid_out_little_endian() {
        let (dsc, data) = dsc_and_data(&[Param::Int(-2), Param::SmallInt(300), Param::BigInt(1 << 40), Param::Double(1.5), Param::Null, Param::Bool(true)]);
        assert_eq!(
            dsc,
            [0x06 * 3 + 3, 0x76, 0xD0, NI4, 0, 4, NI2, 0, 2, NI8, 0, 8, NBF8, 0, 8, NVCM, 0, 1, NBL, 0, 2, 0x06, 0x71, 0xE4, 0xD0, 0, 1]
        );
        let mut want = vec![0u8, 0, 0xFE, 0xFF, 0xFF, 0xFF, 0, 0x2C, 0x01, 0, 0, 0, 0, 0, 0, 1, 0, 0];
        want.push(0);
        want.extend(1.5f64.to_le_bytes());
        want.push(0xFF);
        want.extend([0, 1, 0]);
        assert_eq!(data, want);
    }

    #[test]
    fn text_bytes_decimals_and_times() {
        let (dsc, data) = dsc_and_data(&[
            Param::Text("hế"),
            Param::Bytes(&[1, 2]),
            Param::Decimal(Decimal { unscaled: 12345, scale: 2 }),
            Param::Date("2024-02-29"),
            Param::Time("13:45:59"),
            Param::Timestamp("2024-02-29 13:45:59.123456"),
        ]);
        assert_eq!(&dsc[3..], [NVCM, 0, 4, NVBIN, 0, 2, NFD, 5, 2, ND, 0, 10, NT, 0, 8, NTS, 0, 26, 0x06, 0x71, 0xE4, 0xD0, 0, 1]);
        let mut want = vec![0u8, 0, 0, 4];
        want.extend("hế".as_bytes());
        want.extend([0, 0, 2, 1, 2, 0, 0x12, 0x34, 0x5C, 0]);
        want.extend(b"2024-02-29");
        want.push(0);
        want.extend(b"13.45.59");
        want.push(0);
        want.extend(b"2024-02-29-13.45.59.123456");
        assert_eq!(data, want);
    }

    #[test]
    fn nulls_follow_the_type_of_their_marker() {
        let (dsc, data) = dsc_and_data_for(&[Param::Null, Param::Null], &[false, true]);
        assert_eq!(&dsc[3..3 + 6], [NVCM, 0, 1, NVBIN, 0, 1]);
        assert_eq!(data, [0, 0xFF, 0xFF]);
    }

    fn dsc_and_data_for(p: &[Param<'_>], binary: &[bool]) -> (Vec<u8>, Vec<u8>) {
        let b = bind(p, true, binary).unwrap();
        let (top, _) = crate::ddm::split_object(&b.sqldta).unwrap();
        let kids: Vec<_> = top.children().map(|k| k.unwrap()).collect();
        (kids[0].data.to_vec(), kids[1].data.to_vec())
    }

    #[test]
    fn large_values_go_to_extdta() {
        let big = vec![0xAB; 40_000];
        let b = bind(&[Param::Int(1), Param::Bytes(&big), Param::Text("x")], true, &[]).unwrap();
        assert_eq!(b.extdta.len(), 1);
        let (o, _) = crate::ddm::split_object(&b.extdta[0]).unwrap();
        assert_eq!((o.codepoint, o.data.len(), o.data[0]), (EXTDTA, 40_001, 0));
        let (top, _) = crate::ddm::split_object(&b.sqldta).unwrap();
        let kids: Vec<_> = top.children().map(|k| k.unwrap()).collect();
        // INTEGER, then the BLOB with its generalized string header: mode 2 and the length
        assert_eq!(&kids[0].data[3 + 3..3 + 6], [NOB, 0x80, 0x09]);
        assert_eq!(&kids[1].data[..1 + 5], [0, 0, 1, 0, 0, 0]);
        assert_eq!(&kids[1].data[6..6 + 10], [0, 2, 0, 0, 0, 0, 0, 0, 0x9C, 0x40]);
    }

    #[test]
    fn long_parameter_lists_continue_in_cpt_triplets() {
        let params = vec![Param::Int(1); 100];
        let (dsc, data) = dsc_and_data(&params);
        // 84 entries in the group, 16 in a continuation, then the row layout
        assert_eq!(dsc[0] as usize, 84 * 3 + 3);
        let second = dsc[0] as usize;
        assert_eq!((dsc[second], dsc[second + 1], dsc[second + 2]), (16 * 3 + 3, 0x7F, 0x00));
        assert_eq!(data.len(), 1 + 100 * 5);
    }

    #[test]
    fn wrong_values_are_parameter_errors() {
        assert!(matches!(bind(&[Param::Date("29.02.2024")], true, &[]), Err(Error::Param(m)) if m.starts_with("parameter 1")));
        assert!(matches!(bind(&[Param::Int(1), Param::Timestamp("tomorrow")], true, &[]), Err(Error::Param(m)) if m.starts_with("parameter 2")));
        let wide = Decimal { unscaled: 10i128.pow(31), scale: 0 };
        assert!(bind(&[Param::Decimal(wide)], true, &[]).is_err());
    }
}
