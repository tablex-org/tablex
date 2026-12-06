//! The SQL communications area (SQLCARD): status of a statement, with Db2's error tokens.
//!
//! Layout on the wire (SQLAM 7 and later), each group preceded by a null-indicator byte (0xFF = null):
//! ```text
//! SQLCAGRP    SQLCODE i4 | SQLSTATE 5 | SQLERRP 8 | SQLCAXGRP | SQLDIAGGRP
//! SQLCAXGRP   SQLERRD1..6 i4 | SQLWARN0..A 11 | SQLRDBNAME (len16 + bytes) | SQLERRMC (len16 + bytes)
//!             | SQLERRMT (len16 + bytes)
//! ```
//! A null SQLCAGRP means SQLCODE 0, SQLSTATE 00000. Character data in it is in the data CCSID, UTF-8.

use crate::error::SqlError;
use crate::reader::{Reader, Take};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Sqlca {
    pub sqlcode: i32,
    pub sqlstate: String,
    pub sqlerrp: String,
    pub sqlerrd: [i32; 6],
    pub sqlwarn: String,
    pub rdbname: String,
    /// SQLERRMC: the message tokens, separated by 0xFF.
    pub sqlerrmc: Vec<u8>,
    /// The extended diagnostics group was present (its content is not decoded).
    pub diag_present: bool,
}

impl Sqlca {
    pub(crate) fn is_error(&self) -> bool {
        self.sqlcode < 0
    }

    pub(crate) fn into_error(self) -> SqlError {
        let tokens = if self.sqlerrmc.is_empty() {
            Vec::new()
        } else {
            let raw = self.sqlerrmc.strip_suffix(&[0xFF]).unwrap_or(&self.sqlerrmc);
            raw.split(|&b| b == 0xFF).map(|t| String::from_utf8_lossy(t).into_owned()).collect()
        };
        SqlError { sqlcode: self.sqlcode, sqlstate: self.sqlstate, tokens, sqlerrp: self.sqlerrp, sqlerrd: self.sqlerrd, sqlwarn: self.sqlwarn }
    }
}

/// Reads one SQLCAGRP (with its null indicator). `None` is the null SQLCA: everything is fine.
pub(crate) fn read(r: &mut Reader<'_>) -> Take<Option<Sqlca>> {
    if r.u8()? == 0xFF {
        return Ok(None);
    }
    let mut ca = Sqlca { sqlcode: r.i32()?, ..Default::default() };
    ca.sqlstate = String::from_utf8_lossy(r.bytes(5)?).into_owned();
    ca.sqlerrp = String::from_utf8_lossy(r.bytes(8)?).trim_end().to_owned();
    if r.u8()? != 0xFF {
        for d in &mut ca.sqlerrd {
            *d = r.i32()?;
        }
        ca.sqlwarn = String::from_utf8_lossy(r.bytes(11)?).into_owned();
        let n = r.len16()?;
        ca.rdbname = String::from_utf8_lossy(r.bytes(n)?).trim_end().to_owned();
        let n = r.len16()?;
        ca.sqlerrmc = r.bytes(n)?.to_vec();
        let n = r.len16()?;
        r.skip(n)?; // SQLERRMT: the same message in single-byte characters, empty in practice
    }
    ca.diag_present = r.u8()? != 0xFF;
    Ok(Some(ca))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le_card(code: i32, state: &str, tokens: &[u8], diag: u8) -> Vec<u8> {
        let mut b = vec![0u8];
        b.extend_from_slice(&code.to_le_bytes());
        b.extend_from_slice(state.as_bytes());
        b.extend_from_slice(b"SQLNQ0A ");
        b.push(0);
        for d in [0i32, 0, 0, 0, 0, 0] {
            b.extend_from_slice(&d.to_le_bytes());
        }
        b.extend_from_slice(&[b' '; 11]);
        b.extend_from_slice(&[0, 6]);
        b.extend_from_slice(b"TESTDB");
        b.extend_from_slice(&(tokens.len() as u16).to_be_bytes());
        b.extend_from_slice(tokens);
        b.extend_from_slice(&[0, 0, diag]);
        b
    }

    #[test]
    fn error_card_little_endian() {
        let bytes = le_card(-204, "42704", b"DB2INST1.NOPE\xFF", 0xFF);
        let mut r = Reader::new(&bytes, true);
        let ca = read(&mut r).unwrap().unwrap();
        assert!(r.is_empty());
        assert_eq!((ca.sqlcode, ca.sqlstate.as_str(), ca.sqlerrp.as_str()), (-204, "42704", "SQLNQ0A"));
        assert_eq!(ca.rdbname, "TESTDB");
        let e = ca.into_error();
        assert_eq!(e.to_string(), "SQL0204N SQLSTATE=42704: DB2INST1.NOPE");
    }

    #[test]
    fn null_card_is_success() {
        let mut r = Reader::new(&[0xFF, 1], false);
        assert_eq!(read(&mut r), Ok(None));
        assert_eq!(r.remaining(), 1);
    }

    #[test]
    fn truncated_card_is_short() {
        let bytes = le_card(100, "02000", b"", 0xFF);
        let mut r = Reader::new(&bytes[..20], true);
        assert!(read(&mut r).is_err());
    }

    #[test]
    fn warning_message_id() {
        let e = SqlError { sqlcode: 100, sqlstate: "02000".into(), ..Default::default() };
        assert_eq!(e.to_string(), "SQL0100W SQLSTATE=02000");
    }
}
