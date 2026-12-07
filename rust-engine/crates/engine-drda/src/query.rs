//! Queries: the column descriptions (SQLDARD), and the cursor that fetches the answer set in blocks.
//!
//! `Connection::query` prepares the statement and opens the cursor in one flight. The reply carries the
//! SQLDARD (column names and SQL types), the QRYDSC (how the cells are laid out) and, usually, the first
//! block of rows. `Cursor::fetch` then hands the rows of one block at a time to a visitor and asks the
//! server for the next block with CNTQRY until the answer set ends.

use crate::conn::{Connection, Reply, SECTION};
use crate::ddm::{cp, put, put_bytes, Object};
use crate::params::{Bound, Param};
use crate::dss::{DssType, RequestChain};
use crate::error::{protocol, Error, Result};
use crate::fdoca::{self, Wire, WireCol};
use crate::reader::{Reader, Take};
use crate::row::{self, Lobs, Stop};
use crate::sqlca;
use crate::value::Value;

/// Size of the query blocks asked for. The server fills a block with as many rows as fit; a larger
/// block means fewer round trips (the protocol allows up to 10 MB).
pub(crate) const QUERY_BLOCK_SIZE: u32 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlType {
    SmallInt,
    Integer,
    BigInt,
    Real,
    Double,
    Decimal { precision: u8, scale: u8 },
    /// DECFLOAT with 16 or 34 digits.
    DecFloat { digits: u8 },
    Char { length: u32, bit_data: bool },
    VarChar { length: u32, bit_data: bool },
    LongVarChar,
    Graphic { length: u32 },
    VarGraphic { length: u32 },
    LongVarGraphic,
    Binary { length: u32 },
    VarBinary { length: u32 },
    Date,
    Time,
    Timestamp { precision: u8 },
    Boolean,
    Xml,
    Blob { length: u64 },
    Clob { length: u64 },
    Dbclob { length: u64 },
    /// An SQL type code this client has no name for.
    Other(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
}

/// One column of the SQLDARD.
#[derive(Clone)]
pub(crate) struct Described {
    name: String,
    precision: i16,
    scale: i16,
    length: i64,
    pub(crate) sqltype: u16,
    pub(crate) ccsid: u16,
}

/// The SQLDARD: a status, an optional header and the columns. `Ok(None)` is a null SQLCA followed by
/// no descriptor (a statement without result columns).
pub(crate) fn read_sqldard(data: &[u8], le: bool) -> Result<Vec<Described>> {
    let short = |_| protocol("SQLDARD cut short");
    let mut r = Reader::new(data, le);
    if let Some(ca) = sqlca::read(&mut r).map_err(short)? {
        if ca.is_error() {
            return Err(Error::from_sqlca(ca));
        }
    }
    let mut cols = Vec::new();
    if r.is_empty() {
        return Ok(cols);
    }
    parse_sqlda(&mut r, &mut cols).map_err(short)?;
    Ok(cols)
}

fn vcs(r: &mut Reader<'_>) -> Take<String> {
    let n = r.len16()?;
    Ok(String::from_utf8_lossy(r.bytes(n)?).into_owned())
}

/// A pair of strings of which at most one is not empty (the `_m` and `_s` variants).
fn pair(r: &mut Reader<'_>) -> Take<String> {
    let (m, s) = (vcs(r)?, vcs(r)?);
    Ok(if m.is_empty() { s } else { m })
}

fn parse_sqlda(r: &mut Reader<'_>, out: &mut Vec<Described>) -> Take<()> {
    // SQLDHGRP: the header group is null unless an extended descriptor was asked for
    if r.u8()? != 0xFF {
        r.skip(14)?; // seven i2 fields
        vcs(r)?;
        pair(r)?;
        pair(r)?;
    }
    let n = r.i16()?.max(0) as usize;
    for _ in 0..n {
        let precision = r.i16()?;
        let scale = r.i16()?;
        let length = r.i64()?;
        let sqltype = r.i16()? as u16;
        let ccsid = u16::from_be_bytes(r.bytes(2)?.try_into().unwrap());
        r.skip(8)?; // SQLARREXTENT
        let mut name = String::new();
        // SQLDOPTGRP
        if r.u8()? != 0xFF {
            r.skip(2)?; // SQLUNNAMED
            name = pair(r)?;
            pair(r)?; // label
            pair(r)?; // comments
            // SQLUDTGRP
            if r.u8()? != 0xFF {
                r.skip(4)?; // type of UDT
                vcs(r)?;
                pair(r)?; // schema
                pair(r)?; // name
                pair(r)?; // module
            }
            // SQLDXGRP
            if r.u8()? != 0xFF {
                r.skip(12)?;
                vcs(r)?;
                for _ in 0..5 {
                    pair(r)?;
                }
            }
        }
        out.push(Described { name, precision, scale, length, sqltype, ccsid });
    }
    Ok(())
}

/// SQL type of a column from the SQLDARD (type code, even = NOT NULL, odd = nullable) and its layout.
fn sql_type(d: &Described, wire: &WireCol) -> SqlType {
    let (len, bit) = (d.length.max(0) as u64, d.ccsid == 0);
    match (d.sqltype & !1, wire.wire) {
        (_, Wire::Bool) | (2436, _) => SqlType::Boolean,
        (384, _) => SqlType::Date,
        (388, _) => SqlType::Time,
        (392, Wire::Timestamp { n }) => SqlType::Timestamp { precision: n.saturating_sub(20).min(12) as u8 },
        (448, _) => SqlType::VarChar { length: len as u32, bit_data: bit },
        (452, _) => SqlType::Char { length: len as u32, bit_data: bit },
        (456, _) => SqlType::LongVarChar,
        (464, _) => SqlType::VarGraphic { length: len as u32 },
        (468, _) => SqlType::Graphic { length: len as u32 },
        (472, _) => SqlType::LongVarGraphic,
        (480, Wire::Float4) => SqlType::Real,
        (480, _) => SqlType::Double,
        (484, _) => SqlType::Decimal { precision: d.precision as u8, scale: d.scale as u8 },
        (492, _) => SqlType::BigInt,
        (496, _) => SqlType::Integer,
        (500, _) => SqlType::SmallInt,
        (908, _) => SqlType::VarBinary { length: len as u32 },
        (912, _) => SqlType::Binary { length: len as u32 },
        (996, Wire::DecFloat { bytes }) => SqlType::DecFloat { digits: if bytes == 8 { 16 } else { 34 } },
        (988, _) => SqlType::Xml,
        (404, _) => SqlType::Blob { length: len },
        (408, _) => SqlType::Clob { length: len },
        (412, _) => SqlType::Dbclob { length: len },
        _ => SqlType::Other(d.sqltype & !1),
    }
}

/// An open answer set. Borrows the connection: nothing else can run on it until the cursor is finished
/// (read to the end, closed, or dropped, which closes it).
pub struct Cursor<'c> {
    conn: &'c mut Connection,
    columns: Vec<Column>,
    layout: Vec<WireCol>,
    query_id: Vec<u8>,
    /// The reply of the OPNQRY, until its rows are handed out.
    first: Option<Reply>,
    /// The start of a row that ended a block.
    partial: Vec<u8>,
    done: bool,
    rows_affected: Option<u64>,
}

impl Connection {
    /// Runs a statement that returns rows (SELECT, WITH, VALUES, ...) and opens a cursor on it. A
    /// statement without result columns is executed instead: the cursor then has no columns and
    /// `rows_affected` tells what it changed.
    pub fn query(&mut self, sql: &str) -> Result<Cursor<'_>> {
        self.query_with(sql, &[])
    }

    /// Like [`Connection::query`] for a statement with parameter markers (`?`): `params` are the values
    /// in marker order.
    pub fn query_with(&mut self, sql: &str, params: &[Param<'_>]) -> Result<Cursor<'_>> {
        self.ready()?;
        if params.iter().any(|p| matches!(p, Param::Null)) {
            // a NULL takes its type from the marker it goes to: ask the server first
            return self.prepare(sql)?.into_query(params);
        }
        let bound = bind_all(params, self.le, &[])?;
        let section = SECTION;
        let mut chain = RequestChain::new();
        let corr = self.next_correlator();
        let mut p = Vec::new();
        put(&mut p, cp::PRPSQLSTT, |b| {
            put_bytes(b, cp::PKGNAMCSN, &self.pkgnamcsn(section));
            put_bytes(b, cp::RTNSQLDA, &[0xF1]);
        });
        chain.push(DssType::Request, corr, &p);
        chain.push(DssType::Object, corr, &self.sqlstt(sql));
        self.push_open(&mut chain, section, bound.as_ref());
        self.send(&chain)?;
        let reply = self.read_reply()?;

        let mut described = None;
        // the SQLCARD of the prepare, when the reply has one outside the SQLDARD
        let mut prepare_card = None;
        for obj in reply.objects() {
            let obj = obj.map_err(|e| self.fail(e))?;
            match obj.codepoint {
                cp::SQLDARD => described = Some(read_sqldard(obj.data, self.le)?),
                cp::SQLCARD if prepare_card.is_none() => {
                    let mut r = Reader::new(obj.data, self.le);
                    prepare_card = Some(sqlca::read(&mut r).map_err(|_| protocol("SQLCARD cut short"))?);
                }
                _ => {}
            }
        }
        let described = match (described, prepare_card) {
            (Some(d), _) => d,
            // the prepare failed: its SQLCARD says why
            (None, Some(Some(ca))) if ca.is_error() => return Err(Error::from_sqlca(ca)),
            // the prepare worked and described no columns: not a query (the OPNQRY of the chain failed)
            (None, Some(_)) => Vec::new(),
            (None, None) => {
                self.check(&reply)?;
                return Err(protocol("the server answered the prepare without a description"));
            }
        };
        if described.is_empty() {
            // no result columns: not a query. The OPNQRY of the chain was refused; run the statement.
            return self.execute_prepared(section, bound.as_ref());
        }
        self.open_cursor(reply, described)
    }

    /// OPNQRY for the statement prepared in `section`, with the parameters' SQLDTA behind it.
    pub(crate) fn push_open(&mut self, chain: &mut RequestChain, section: u16, bound: Option<&Bound>) {
        let corr = self.next_correlator();
        let mut p = Vec::new();
        put(&mut p, cp::OPNQRY, |b| {
            put_bytes(b, cp::PKGNAMCSN, &self.pkgnamcsn(section));
            put_bytes(b, cp::QRYBLKSZ, &QUERY_BLOCK_SIZE.to_be_bytes());
            put_bytes(b, cp::MAXBLKEXT, &0u16.to_be_bytes());
            put_bytes(b, QRYCLSIMP, &[0x01]);
        });
        chain.push(DssType::Request, corr, &p);
        if let Some(b) = bound {
            b.push(chain, corr);
        }
    }

    /// Builds the cursor from the reply to an OPNQRY: the query instance, the QRYDSC and the first rows.
    pub(crate) fn open_cursor(&mut self, reply: Reply, described: Vec<Described>) -> Result<Cursor<'_>> {
        let mut desc = Vec::new();
        let mut query_id = Vec::new();
        for obj in reply.objects() {
            let obj = obj.map_err(|e| self.fail(e))?;
            match obj.codepoint {
                cp::OPNQRYRM => {
                    for k in obj.children().flatten() {
                        if k.codepoint == QRYINSID {
                            query_id = k.data.to_vec();
                        }
                    }
                }
                cp::QRYDSC => desc.extend_from_slice(obj.data),
                _ => {}
            }
        }
        // An error in the answer set (the server fetched ahead) arrives after the rows before it: leave it
        // for the fetch when the cursor did open.
        if query_id.is_empty() {
            self.check(&reply)?;
        }
        let layout = fdoca::parse_qrydsc(&desc)?;
        if layout.len() != described.len() {
            return Err(protocol(format!("{} columns described, {} laid out", described.len(), layout.len())));
        }
        let columns = described
            .iter()
            .zip(&layout)
            .map(|(d, w)| Column { name: d.name.clone(), sql_type: sql_type(d, w), nullable: w.nullable })
            .collect();
        Ok(Cursor { conn: self, columns, layout, query_id, first: Some(reply), partial: Vec::new(), done: false, rows_affected: None })
    }

    /// EXCSQLSTT for the statement just prepared in `section`.
    pub(crate) fn execute_prepared(&mut self, section: u16, bound: Option<&Bound>) -> Result<Cursor<'_>> {
        let affected = self.exec_prepared(section, bound)?;
        Ok(self.finished_cursor(affected))
    }

    /// The cursor of a statement that returned no rows.
    pub(crate) fn finished_cursor(&mut self, affected: u64) -> Cursor<'_> {
        Cursor { conn: self, columns: Vec::new(), layout: Vec::new(), query_id: Vec::new(), first: None, partial: Vec::new(), done: true, rows_affected: Some(affected) }
    }

    /// EXCSQLSTT (with the SQLDTA) and the rows it changed.
    pub(crate) fn exec_prepared(&mut self, section: u16, bound: Option<&Bound>) -> Result<u64> {
        let mut chain = RequestChain::new();
        self.push_exec(&mut chain, section, bound);
        self.send(&chain)?;
        let reply = self.read_reply()?;
        let ca = self.check(&reply)?;
        Ok(ca.map(|c| c.sqlerrd[2].max(0) as u64).unwrap_or(0))
    }

    pub(crate) fn push_exec(&mut self, chain: &mut RequestChain, section: u16, bound: Option<&Bound>) {
        let corr = self.next_correlator();
        let mut p = Vec::new();
        put(&mut p, cp::EXCSQLSTT, |b| put_bytes(b, cp::PKGNAMCSN, &self.pkgnamcsn(section)));
        chain.push(DssType::Request, corr, &p);
        if let Some(b) = bound {
            b.push(chain, corr);
        }
    }
}

/// The SQLDTA of `params`; `None` for a statement without parameters.
pub(crate) fn bind_all(params: &[Param<'_>], le: bool, binary: &[bool]) -> Result<Option<Bound>> {
    if params.is_empty() {
        Ok(None)
    } else {
        crate::params::bind(params, le, binary).map(Some)
    }
}

/// Query instance identifier: the server's handle for the open cursor, echoed in CNTQRY and CLSQRY.
const QRYINSID: u16 = 0x215B;
/// Return of EXTDTA option: 2 = all the externalized values of the rows sent, in this reply.
const RTNEXTDTA: u16 = 0x2148;
const RTNEXTALL: u8 = 2;
/// Query close implicit: 1 = the server closes the cursor when the answer set ends.
const QRYCLSIMP: u16 = 0x215D;

impl<'c> Cursor<'c> {
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// For a statement that returned no rows (see `Connection::query`): the rows it changed.
    pub fn rows_affected(&self) -> Option<u64> {
        self.rows_affected
    }

    /// True once the server has sent the end of the answer set (or the cursor was closed).
    pub fn is_finished(&self) -> bool {
        self.done
    }

    /// Reads the next block of the answer set and calls `visit` once for each row in it. The values
    /// borrow from the block and are valid during the call. Returns `true` while more may follow: loop
    /// until it returns `false`. A block can hold no complete row (a very wide row spans blocks).
    pub fn fetch(&mut self, mut visit: impl FnMut(&[Value<'_>])) -> Result<bool> {
        if self.done {
            return Ok(false);
        }
        let (reply, is_first) = match self.first.take() {
            Some(r) => (r, true),
            None => (self.continue_query()?, false),
        };
        let result = self.read_block(&reply, is_first, &mut visit);
        if result.is_err() {
            // The server ended the query with its error, or the data was unreadable: nothing to close.
            self.done = true;
        }
        result?;
        Ok(!self.done)
    }

    /// Fetches everything left and calls `visit` for every row.
    pub fn for_each(&mut self, mut visit: impl FnMut(&[Value<'_>])) -> Result<()> {
        while self.fetch(&mut visit)? {}
        Ok(())
    }

    /// Stops the answer set early: the server frees the cursor.
    pub fn close(mut self) -> Result<()> {
        self.close_inner()
    }

    fn close_inner(&mut self) -> Result<()> {
        if self.done {
            return Ok(());
        }
        self.done = true;
        let corr = self.conn.next_correlator();
        let mut chain = RequestChain::new();
        let mut p = Vec::new();
        put(&mut p, cp::CLSQRY, |b| {
            put_bytes(b, cp::PKGNAMCSN, &self.conn.pkgnamcsn(1));
            put_bytes(b, QRYINSID, &self.query_id);
        });
        chain.push(DssType::Request, corr, &p);
        self.conn.send(&chain)?;
        let reply = self.conn.read_reply()?;
        match self.conn.check(&reply) {
            Ok(_) => Ok(()),
            // the server had closed it already (end of data in the same moment)
            Err(Error::Reply(r)) if r.codepoint == cp::QRYNOPRM => Ok(()),
            // SQL0501N: the cursor is not open (an interrupt or an error ended it before this close)
            Err(Error::Sql(e)) if e.sqlstate == "24501" => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn continue_query(&mut self) -> Result<Reply> {
        let corr = self.conn.next_correlator();
        let mut chain = RequestChain::new();
        let mut p = Vec::new();
        put(&mut p, cp::CNTQRY, |b| {
            put_bytes(b, cp::PKGNAMCSN, &self.conn.pkgnamcsn(1));
            put_bytes(b, cp::QRYBLKSZ, &QUERY_BLOCK_SIZE.to_be_bytes());
            put_bytes(b, cp::MAXBLKEXT, &0u16.to_be_bytes());
            put_bytes(b, QRYINSID, &self.query_id);
            put_bytes(b, RTNEXTDTA, &[RTNEXTALL]);
        });
        chain.push(DssType::Request, corr, &p);
        self.conn.send(&chain)?;
        self.conn.read_reply()
    }

    /// Decodes the rows of one reply: the QRYDTA objects (joined with the start of a row left over from
    /// the last block), with the EXTDTA objects that carry large values.
    fn read_block(&mut self, reply: &Reply, is_first: bool, visit: &mut dyn FnMut(&[Value<'_>])) -> Result<()> {
        let mut lobs = Lobs { items: Vec::new(), next: 0 };
        let mut ended = false;
        let mut data_seen = false;
        for obj in reply.objects() {
            let obj = obj?;
            match obj.codepoint {
                EXTDTA => {
                    lobs.items.push(obj.data);
                    data_seen = true;
                }
                cp::QRYDTA => data_seen = true,
                cp::ENDQRYRM => ended = true,
                _ => {}
            }
        }
        // Rows can continue across QRYDTA objects: join what a row left over with the next data.
        let mut status = None;
        let mut fed = false;
        for obj in reply.objects() {
            let obj: Object<'_> = obj?;
            if obj.codepoint == cp::QRYDTA && status.is_none() {
                fed = true;
                status = self.feed(obj.data, &mut lobs, visit)?;
            }
        }
        // a reply with only EXTDTA objects completes the rows a block left waiting for their large values
        if !fed && status.is_none() && !self.partial.is_empty() {
            status = self.feed(&[], &mut lobs, visit)?;
        }
        if let Some(ca) = status {
            self.done = true;
            if ca.is_error() {
                return Err(Error::from_sqlca(ca));
            }
        }
        // ENDQRYRM and its SQLCARD, or a failure reply: the query is over.
        if ended {
            self.done = true;
        }
        // the reply to OPNQRY may carry no rows yet; a reply to CNTQRY always makes progress
        if !self.done && !data_seen && !is_first {
            return Err(self.conn.fail(protocol("the server answered CNTQRY without data")));
        }
        match self.conn.check(reply) {
            Ok(_) => {}
            Err(e) => {
                self.done = true;
                return Err(e);
            }
        }
        Ok(())
    }
}

impl Cursor<'_> {
    /// Decodes the rows in `data` after the start of a row the last block left over; keeps the start of a
    /// row that ends this one. Returns the status that ended the answer set, if the rows carried one.
    fn feed(&mut self, data: &[u8], lobs: &mut Lobs<'_>, visit: &mut dyn FnMut(&[Value<'_>])) -> Result<Option<sqlca::Sqlca>> {
        let le = self.conn.le;
        let joined;
        let buf = if self.partial.is_empty() {
            data
        } else {
            let mut v = std::mem::take(&mut self.partial);
            v.extend_from_slice(data);
            joined = v;
            &joined[..]
        };
        let d = row::decode_rows(&self.layout, buf, le, lobs, visit)?;
        Ok(match d.stop {
            Stop::Status(ca) => Some(ca),
            Stop::NeedMore => {
                self.partial.extend_from_slice(&buf[d.consumed..]);
                None
            }
        })
    }
}

/// EXTDTA: externalized data (a large object value).
const EXTDTA: u16 = 0x146C;

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        let _ = self.close_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One SQLDAGRP as the server sends it: `ID INTEGER NOT NULL`, then a distinct type column.
    fn column(prec: i16, scale: i16, length: i64, sqltype: u16, ccsid: u16, name: &str, udt: bool) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&prec.to_le_bytes());
        b.extend_from_slice(&scale.to_le_bytes());
        b.extend_from_slice(&length.to_le_bytes());
        b.extend_from_slice(&sqltype.to_le_bytes());
        b.extend_from_slice(&ccsid.to_be_bytes());
        b.extend_from_slice(&[0; 8]); // SQLARREXTENT
        b.extend_from_slice(&[0, 0, 0]); // SQLDOPTGRP present, SQLUNNAMED 0
        b.extend_from_slice(&(name.len() as u16).to_be_bytes());
        b.extend_from_slice(name.as_bytes());
        b.extend_from_slice(&[0; 10]); // name_s, label m/s, comments m/s
        if udt {
            b.push(0);
            b.extend_from_slice(&1i32.to_le_bytes());
            b.extend_from_slice(&[0, 0]); // RDB
            b.extend_from_slice(&[0, 8]);
            b.extend_from_slice(b"DB2INST1");
            b.extend_from_slice(&[0, 0, 0, 6]);
            b.extend_from_slice(b"MYTYPE");
            b.extend_from_slice(&[0; 6]); // name_s, module m/s
        } else {
            b.push(0xFF);
        }
        b.push(0xFF); // SQLDXGRP
        b
    }

    #[test]
    fn sqldard_with_names_and_a_distinct_type() {
        let mut d = vec![0xFF]; // null SQLCA
        d.push(0xFF); // no header group
        d.extend_from_slice(&3i16.to_le_bytes());
        d.extend(column(0, 0, 4, 496, 0, "ID", false));
        d.extend(column(0, 0, 10, 449, 1208, "A", true));
        d.extend(column(10, 2, 6, 485, 0, "Mixed Case", false));
        let cols = read_sqldard(&d, true).unwrap();
        let names: Vec<_> = cols.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["ID", "A", "Mixed Case"]);
        assert_eq!((cols[1].sqltype, cols[1].ccsid, cols[1].length), (449, 1208, 10));
        assert_eq!((cols[2].precision, cols[2].scale), (10, 2));
        // the layout a statement without columns has: a SQLCARD and nothing else
        assert!(read_sqldard(&[0xFF], true).unwrap().is_empty());
        // cut anywhere: an error, never a panic
        for cut in 1..d.len() {
            assert!(read_sqldard(&d[..cut], true).is_err() || cut == 1, "cut {cut}");
        }
    }

    #[test]
    fn sql_types_from_codes_and_layouts() {
        let d = |sqltype, precision, scale, length, ccsid| Described { name: String::new(), precision, scale, length, sqltype, ccsid };
        let w = |wire| WireCol { wire, nullable: true, length: 0 };
        assert_eq!(sql_type(&d(485, 10, 2, 6, 0), &w(Wire::Decimal { bytes: 6, scale: 2 })), SqlType::Decimal { precision: 10, scale: 2 });
        assert_eq!(sql_type(&d(481, 0, 0, 4, 0), &w(Wire::Float4)), SqlType::Real);
        assert_eq!(sql_type(&d(481, 0, 0, 8, 0), &w(Wire::Float8)), SqlType::Double);
        assert_eq!(sql_type(&d(997, 0, 0, 16, 0), &w(Wire::DecFloat { bytes: 16 })), SqlType::DecFloat { digits: 34 });
        assert_eq!(sql_type(&d(393, 0, 0, 32, 1208), &w(Wire::Timestamp { n: 32 })), SqlType::Timestamp { precision: 12 });
        assert_eq!(sql_type(&d(393, 0, 0, 19, 1208), &w(Wire::Timestamp { n: 19 })), SqlType::Timestamp { precision: 0 });
        assert_eq!(sql_type(&d(501, 0, 0, 2, 0), &w(Wire::Bool)), SqlType::Boolean);
        assert_eq!(sql_type(&d(2437, 0, 0, 2, 0), &w(Wire::Bool)), SqlType::Boolean);
        assert_eq!(sql_type(&d(453, 0, 0, 4, 0), &w(Wire::Bytes { n: 4 })), SqlType::Char { length: 4, bit_data: true });
        assert_eq!(sql_type(&d(989, 0, 0, 0, 1208), &w(Wire::Lob(fdoca::LobKind::Xml))), SqlType::Xml);
        assert_eq!(sql_type(&d(2448, 0, 0, 0, 0), &w(Wire::VarChar)), SqlType::Other(2448));
    }
}
