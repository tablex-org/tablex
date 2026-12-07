//! DDM objects: `length(2) codepoint(2) data`, nested for collections. The code points are the ones the
//! DDM reference (Open Group C814) assigns.

use crate::error::{protocol, Result};

/// Code points of the commands, parameters and reply objects this client sends or reads.
#[allow(dead_code)]
pub(crate) mod cp {
    // commands
    pub const EXCSAT: u16 = 0x1041;
    pub const ACCSEC: u16 = 0x106D;
    pub const SECCHK: u16 = 0x106E;
    pub const ACCRDB: u16 = 0x2001;
    pub const CLSQRY: u16 = 0x2005;
    pub const CNTQRY: u16 = 0x2006;
    pub const DSCSQLSTT: u16 = 0x2008;
    pub const EXCSQLIMM: u16 = 0x200A;
    pub const EXCSQLSTT: u16 = 0x200B;
    pub const OPNQRY: u16 = 0x200C;
    pub const PRPSQLSTT: u16 = 0x200D;
    pub const RDBCMM: u16 = 0x200E;
    pub const RDBRLLBCK: u16 = 0x200F;
    // reply data
    pub const EXCSATRD: u16 = 0x1443;
    pub const ACCSECRD: u16 = 0x14AC;
    pub const SQLCARD: u16 = 0x2408;
    pub const SQLDARD: u16 = 0x2411;
    pub const QRYDSC: u16 = 0x241A;
    pub const QRYDTA: u16 = 0x241B;
    pub const SQLSTT: u16 = 0x2414;
    pub const TYPDEFNAM: u16 = 0x002F;
    pub const TYPDEFOVR: u16 = 0x0035;
    // reply messages
    pub const ACCRDBRM: u16 = 0x2201;
    pub const OPNQRYRM: u16 = 0x2205;
    pub const ENDQRYRM: u16 = 0x220B;
    pub const ENDUOWRM: u16 = 0x220C;
    pub const SECCHKRM: u16 = 0x1219;
    pub const RDBNFNRM: u16 = 0x2211;
    pub const SQLERRRM: u16 = 0x2213;
    pub const ABNUOWRM: u16 = 0x220D;
    pub const RDBAFLRM: u16 = 0x221A;
    pub const RDBATHRM: u16 = 0x2203;
    pub const QRYNOPRM: u16 = 0x2202;
    pub const RDBNACRM: u16 = 0x2204;
    // parameters
    pub const SVRCOD: u16 = 0x1149;
    pub const SYNERRCD: u16 = 0x114A;
    pub const PRCCNVCD: u16 = 0x113F;
    pub const CODPNTDR: u16 = 0x0064;
    pub const SRVDGN: u16 = 0x1153;
    pub const EXTNAM: u16 = 0x115E;
    pub const SRVNAM: u16 = 0x116D;
    pub const SRVRLSLV: u16 = 0x115A;
    pub const SRVCLSNM: u16 = 0x1147;
    pub const MGRLVLLS: u16 = 0x1404;
    pub const SECMEC: u16 = 0x11A2;
    pub const SECCHKCD: u16 = 0x11A4;
    pub const USRID: u16 = 0x11A0;
    pub const PASSWORD: u16 = 0x11A1;
    pub const SECTKN: u16 = 0x11DC;
    pub const ENCALG: u16 = 0x1909;
    pub const ENCKEYLEN: u16 = 0x190A;
    pub const RDBNAM: u16 = 0x2110;
    pub const RDBINTTKN: u16 = 0x2103;
    pub const INTRDBRQS: u16 = 0x2003;
    pub const CMDCMPRM: u16 = 0x124B;
    pub const INTTKNRM: u16 = 0x2210;
    pub const RDBACCCL: u16 = 0x210F;
    pub const CRRTKN: u16 = 0x2135;
    pub const PRDID: u16 = 0x112E;
    pub const PRDDTA: u16 = 0x2104;
    pub const CCSIDSBC: u16 = 0x119C;
    pub const CCSIDDBC: u16 = 0x119D;
    pub const CCSIDMBC: u16 = 0x119E;
    pub const PKGNAMCSN: u16 = 0x2113;
    pub const QRYBLKSZ: u16 = 0x2114;
    pub const QRYBLKCTL: u16 = 0x2132;
    pub const MAXBLKEXT: u16 = 0x2141;
    pub const NBRROW: u16 = 0x213A;
    pub const RTNSQLDA: u16 = 0x2116;
    pub const TYPSQLDA: u16 = 0x2146;
    pub const QRYPRCTYP: u16 = 0x2102;
    pub const UOWDSP: u16 = 0x2115;
    pub const SQLCSRHLD: u16 = 0x211F;
    // managers
    pub const AGENT: u16 = 0x1403;
    pub const SQLAM: u16 = 0x2407;
    pub const CMNTCPIP: u16 = 0x1474;
    pub const RDB: u16 = 0x240F;
    pub const SECMGR: u16 = 0x1440;
    pub const SUPERVISOR: u16 = 0x143C;
    pub const CCSIDMGR: u16 = 0x14CC;
    // constants
    pub const FIXROWPRC: u16 = 0x2418;
    pub const LMTBLKPRC: u16 = 0x2417;
    pub const FRCFIXROW: u16 = 0x2410;
}

/// The architected name of a reply message, for error text.
pub(crate) fn reply_name(codepoint: u16) -> Option<&'static str> {
    Some(match codepoint {
        0x220D => "ABNUOWRM",
        0x1232 => "AGNPRMRM",
        0x121C => "CMDATHRM",
        0x1254 => "CMDCHKRM",
        0x124B => "CMDCMPRM",
        0x1250 => "CMDNSPRM",
        0x221D => "CMDVLTRM",
        0x220A => "DSCINVRM",
        0x2210 => "INTTKNRM",
        0x220E => "DTAMCHRM",
        0x123C => "INVRQSRM",
        0x1218 => "MGRDEPRM",
        0x1210 => "MGRLVLRM",
        0x1253 => "OBJNSPRM",
        0x2212 => "OPNQFLRM",
        0x2209 => "PKGBPARM",
        0x2206 => "PKGBNARM",
        0x1245 => "PRCCNVRM",
        0x1251 => "PRMNSPRM",
        0x2202 => "QRYNOPRM",
        0x220F => "QRYPOPRM",
        0x2207 => "RDBACCRM",
        0x221A => "RDBAFLRM",
        0x2203 => "RDBATHRM",
        0x2211 => "RDBNFNRM",
        0x2204 => "RDBNACRM",
        0x2218 => "RDBUPDRM",
        0x1233 => "RSCLMTRM",
        0x2213 => "SQLERRRM",
        0x124C => "SYNTAXRM",
        0x125F => "TRGNSPRM",
        0x1252 => "VALNSPRM",
        _ => return None,
    })
}

/// True for the code points of reply messages that report a failure (everything the server may send in a
/// reply that is not the normal answer of the command).
pub(crate) fn is_failure_reply(codepoint: u16) -> bool {
    matches!(
        codepoint,
        0x220D | 0x1232 | 0x121C | 0x1254 | 0x1250 | 0x221D | 0x220A | 0x220E | 0x123C | 0x1218 | 0x1210 | 0x1253 | 0x2212
            | 0x2210 | 0x2209 | 0x2206 | 0x1245 | 0x1251 | 0x2202 | 0x220F | 0x2207 | 0x221A | 0x2203 | 0x2211 | 0x2204
            | 0x1233 | 0x2213 | 0x124C | 0x125F | 0x1252
    )
}

/// Encoding of the character DDM parameters (user id, database name, package names, SQL text).
/// UTF-8 when the server accepted CCSID 1208 for the CCSID manager, else EBCDIC 500.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Text {
    Utf8,
    Ebcdic500,
}

impl Text {
    pub(crate) fn encode(self, s: &str) -> Vec<u8> {
        match self {
            Text::Utf8 => s.as_bytes().to_vec(),
            Text::Ebcdic500 => s.chars().map(|c| if c.is_ascii() { ASCII_TO_EBCDIC[c as usize] } else { 0x6F }).collect(),
        }
    }

    pub(crate) fn decode(self, b: &[u8]) -> String {
        match self {
            Text::Utf8 => String::from_utf8_lossy(b).into_owned(),
            Text::Ebcdic500 => b.iter().map(|&x| EBCDIC_TO_ASCII[x as usize] as char).collect(),
        }
    }
}

/// EBCDIC 500 for the 7-bit ASCII range; control characters map to 0x3F (SUB).
const ASCII_TO_EBCDIC: [u8; 128] = {
    let mut t = [0x3Fu8; 128];
    let printable: [(u8, u8); 95] = [
        (b' ', 0x40), (b'!', 0x4F), (b'"', 0x7F), (b'#', 0x7B), (b'$', 0x5B), (b'%', 0x6C), (b'&', 0x50), (b'\'', 0x7D),
        (b'(', 0x4D), (b')', 0x5D), (b'*', 0x5C), (b'+', 0x4E), (b',', 0x6B), (b'-', 0x60), (b'.', 0x4B), (b'/', 0x61),
        (b'0', 0xF0), (b'1', 0xF1), (b'2', 0xF2), (b'3', 0xF3), (b'4', 0xF4), (b'5', 0xF5), (b'6', 0xF6), (b'7', 0xF7),
        (b'8', 0xF8), (b'9', 0xF9), (b':', 0x7A), (b';', 0x5E), (b'<', 0x4C), (b'=', 0x7E), (b'>', 0x6E), (b'?', 0x6F),
        (b'@', 0x7C), (b'A', 0xC1), (b'B', 0xC2), (b'C', 0xC3), (b'D', 0xC4), (b'E', 0xC5), (b'F', 0xC6), (b'G', 0xC7),
        (b'H', 0xC8), (b'I', 0xC9), (b'J', 0xD1), (b'K', 0xD2), (b'L', 0xD3), (b'M', 0xD4), (b'N', 0xD5), (b'O', 0xD6),
        (b'P', 0xD7), (b'Q', 0xD8), (b'R', 0xD9), (b'S', 0xE2), (b'T', 0xE3), (b'U', 0xE4), (b'V', 0xE5), (b'W', 0xE6),
        (b'X', 0xE7), (b'Y', 0xE8), (b'Z', 0xE9), (b'[', 0x4A), (b'\\', 0xE0), (b']', 0x5A), (b'^', 0x5F), (b'_', 0x6D),
        (b'`', 0x79), (b'a', 0x81), (b'b', 0x82), (b'c', 0x83), (b'd', 0x84), (b'e', 0x85), (b'f', 0x86), (b'g', 0x87),
        (b'h', 0x88), (b'i', 0x89), (b'j', 0x91), (b'k', 0x92), (b'l', 0x93), (b'm', 0x94), (b'n', 0x95), (b'o', 0x96),
        (b'p', 0x97), (b'q', 0x98), (b'r', 0x99), (b's', 0xA2), (b't', 0xA3), (b'u', 0xA4), (b'v', 0xA5), (b'w', 0xA6),
        (b'x', 0xA7), (b'y', 0xA8), (b'z', 0xA9), (b'{', 0xC0), (b'|', 0xBB), (b'}', 0xD0), (b'~', 0xA1),
    ];
    let mut i = 0;
    while i < printable.len() {
        t[printable[i].0 as usize] = printable[i].1;
        i += 1;
    }
    t
};

const EBCDIC_TO_ASCII: [u8; 256] = {
    let mut t = [b'?'; 256];
    let mut a = 0;
    while a < 128 {
        let e = ASCII_TO_EBCDIC[a];
        if e != 0x3F {
            t[e as usize] = a as u8;
        }
        a += 1;
    }
    t
};

/// Appends one DDM object: `length codepoint` plus the data `fill` writes. A body that does not fit the
/// 2-byte length gets the extended length form: length field 0x8008 (bit 15 set, 8 bytes of header), then
/// the data length in 4 bytes. (The server rejects the 2-byte extended length the architecture allows.)
pub(crate) fn put(buf: &mut Vec<u8>, codepoint: u16, fill: impl FnOnce(&mut Vec<u8>)) {
    let start = buf.len();
    buf.extend_from_slice(&[0, 0]);
    buf.extend_from_slice(&codepoint.to_be_bytes());
    fill(buf);
    let body = buf.len() - start - 4;
    if body + 4 <= 0x7FFF {
        buf[start..start + 2].copy_from_slice(&((body + 4) as u16).to_be_bytes());
    } else {
        buf[start..start + 2].copy_from_slice(&(0x8000u16 | 8).to_be_bytes());
        let at = start + 4;
        buf.splice(at..at, (body as u32).to_be_bytes());
    }
}

pub(crate) fn put_bytes(buf: &mut Vec<u8>, codepoint: u16, data: &[u8]) {
    put(buf, codepoint, |b| b.extend_from_slice(data));
}

pub(crate) fn put_u16(buf: &mut Vec<u8>, codepoint: u16, value: u16) {
    put_bytes(buf, codepoint, &value.to_be_bytes());
}

/// A name padded with blanks to at least `min` bytes (RDBNAM and the package name parts are 18 bytes).
pub(crate) fn padded(text: Text, s: &str, min: usize) -> Vec<u8> {
    let mut v = text.encode(s);
    let blank = text.encode(" ")[0];
    while v.len() < min {
        v.push(blank);
    }
    v
}

/// One parsed object: its code point and data (children of a collection are read with `objects`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Object<'a> {
    pub codepoint: u16,
    pub data: &'a [u8],
}

impl<'a> Object<'a> {
    pub(crate) fn u16(&self) -> Result<u16> {
        match self.data {
            [a, b] => Ok(u16::from_be_bytes([*a, *b])),
            [a] => Ok(*a as u16),
            _ => Err(protocol(format!("object x{:04X} is {} bytes, expected 2", self.codepoint, self.data.len()))),
        }
    }

    pub(crate) fn children(&self) -> Objects<'a> {
        objects(self.data)
    }
}

/// Reads the objects of a buffer one after the other.
pub(crate) struct Objects<'a> {
    rest: &'a [u8],
}

pub(crate) fn objects(buf: &[u8]) -> Objects<'_> {
    Objects { rest: buf }
}

impl<'a> Iterator for Objects<'a> {
    type Item = Result<Object<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        Some(match split_object(self.rest) {
            Ok((obj, rest)) => {
                self.rest = rest;
                Ok(obj)
            }
            Err(e) => {
                self.rest = &[];
                Err(e)
            }
        })
    }
}

/// Splits the first object off `buf`.
pub(crate) fn split_object(buf: &[u8]) -> Result<(Object<'_>, &[u8])> {
    if buf.len() < 4 {
        return Err(protocol(format!("DDM object header cut short ({} bytes)", buf.len())));
    }
    let ll = u16::from_be_bytes([buf[0], buf[1]]);
    let codepoint = u16::from_be_bytes([buf[2], buf[3]]);
    let (start, len) = if ll & 0x8000 != 0 {
        // The length field counts only the header and the extended length field that follows it.
        let ext = (ll & 0x7FFF) as usize;
        if ext == 4 {
            // no length follows: the data runs to the end of the DSS (EXTDTA objects)
            return Ok((Object { codepoint, data: &buf[4..] }, &[]));
        }
        if !(6..=12).contains(&ext) || !ext.is_multiple_of(2) || buf.len() < ext {
            return Err(protocol(format!("bad extended DDM length x{ll:04X} for x{codepoint:04X}")));
        }
        let len = buf[4..ext].iter().fold(0usize, |acc, &b| acc << 8 | b as usize);
        (ext, len)
    } else {
        if ll < 4 {
            return Err(protocol(format!("DDM object x{codepoint:04X} has length {ll}")));
        }
        (4, ll as usize - 4)
    };
    // `len` may be a hostile 8-byte value: compare against what is left, never add to `start`
    let left = buf.len() - start;
    if len > left {
        return Err(protocol(format!("DDM object x{codepoint:04X} needs {len} bytes, {left} left")));
    }
    let end = start + len;
    Ok((Object { codepoint, data: &buf[start..end] }, &buf[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_extended_length_beyond_the_buffer_is_an_error_not_a_panic() {
        // ext = 12: an 8-byte length of u64::MAX would overflow `start + len`
        let mut buf = vec![0x80, 12, 0x14, 0x5F];
        buf.extend_from_slice(&u64::MAX.to_be_bytes());
        buf.extend_from_slice(b"xy");
        assert!(split_object(&buf).is_err());
        let mut buf = vec![0x80, 12, 0x14, 0x5F];
        buf.extend_from_slice(&(usize::MAX as u64 - 6).to_be_bytes());
        assert!(split_object(&buf).is_err());
        // a length that fits still works
        let mut buf = vec![0x80, 6, 0x14, 0x5F, 0, 2];
        buf.extend_from_slice(b"xy");
        let (o, rest) = split_object(&buf).unwrap();
        assert_eq!((o.data, rest.len()), (&b"xy"[..], 0));
    }

    #[test]
    fn nested_objects_roundtrip() {
        let mut buf = Vec::new();
        put(&mut buf, cp::EXCSAT, |b| {
            put_bytes(b, cp::EXTNAM, b"abc");
            put_u16(b, cp::CCSIDSBC, 1208);
        });
        assert_eq!(buf, [0, 17, 0x10, 0x41, 0, 7, 0x11, 0x5E, b'a', b'b', b'c', 0, 6, 0x11, 0x9C, 0x04, 0xB8]);
        let (top, rest) = split_object(&buf).unwrap();
        assert!(rest.is_empty());
        assert_eq!(top.codepoint, cp::EXCSAT);
        let kids: Vec<_> = top.children().collect::<Result<_>>().unwrap();
        assert_eq!(kids.len(), 2);
        assert_eq!((kids[0].codepoint, kids[0].data), (cp::EXTNAM, &b"abc"[..]));
        assert_eq!(kids[1].u16().unwrap(), 1208);
    }

    #[test]
    fn extended_length_has_four_bytes() {
        for size in [40_000usize, 70_000] {
            let data = vec![0xAB; size];
            let mut buf = Vec::new();
            put_bytes(&mut buf, cp::SQLSTT, &data);
            assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), 0x8000 | 8);
            assert_eq!(buf.len(), 8 + size);
            assert_eq!(u32::from_be_bytes(buf[4..8].try_into().unwrap()) as usize, size);
            let (o, rest) = split_object(&buf).unwrap();
            assert!(rest.is_empty());
            assert_eq!((o.codepoint, o.data.len()), (cp::SQLSTT, size));
        }
        // the largest object that still has the 2-byte length
        let mut buf = Vec::new();
        put_bytes(&mut buf, cp::SQLSTT, &vec![0; 0x7FFF - 4]);
        assert_eq!(&buf[..2], &[0x7F, 0xFF]);
    }

    #[test]
    fn object_without_length_runs_to_the_end() {
        let (o, rest) = split_object(&[0x80, 0x04, 0x14, 0x6C, 0, 1, 2, 3]).unwrap();
        assert_eq!((o.codepoint, o.data), (0x146C, &[0u8, 1, 2, 3][..]));
        assert!(rest.is_empty());
    }

    #[test]
    fn truncated_objects_are_errors() {
        assert!(split_object(&[0, 9, 0x10, 0x41, 1]).is_err());
        assert!(split_object(&[0, 2, 0x10, 0x41]).is_err());
        assert!(split_object(&[0, 4]).is_err());
        assert!(objects(&[0, 5, 0x10, 0x41, 1, 0, 3]).any(|o| o.is_err()));
    }

    #[test]
    fn ebcdic_roundtrip_of_ascii() {
        let s = "TESTDB db2inst1 a_b-c.d@e#f$ [x]{y}|~^!";
        let e = Text::Ebcdic500.encode(s);
        assert_eq!(&e[..6], &[0xE3, 0xC5, 0xE2, 0xE3, 0xC4, 0xC2]);
        assert_eq!(Text::Ebcdic500.decode(&e), s);
    }

    #[test]
    fn names_are_padded() {
        assert_eq!(padded(Text::Utf8, "NULLID", 18), b"NULLID            ");
        assert_eq!(padded(Text::Utf8, "A_LONG_COLLECTION_NAME_X", 18).len(), 24);
    }
}
