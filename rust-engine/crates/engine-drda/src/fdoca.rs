//! The late descriptor of an answer set (QRYDSC): FD:OCA triplets. The one group triplet (GDA, local
//! identifier 0xD0) lists the columns; each entry is a DRDA type (the local identifier of the type's
//! environment descriptor: odd values are the nullable forms) and a length override.

use crate::error::{protocol, Result};

/// How a column's cells are laid out in the query data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    /// Packed decimal; `bytes` is the stored size.
    Decimal { bytes: u8, scale: u8 },
    /// IEEE decimal floating point, 8 or 16 bytes.
    DecFloat { bytes: u8 },
    /// 2-byte flag, 0 is false.
    Bool,
    /// Fixed-length character data, `n` bytes.
    Char { n: u32 },
    /// Variable-length character data: 2-byte length (bytes) and the bytes.
    VarChar,
    /// GRAPHIC(n): n UTF-16 characters.
    Graphic { n: u32 },
    /// VARGRAPHIC: 2-byte length in characters, then UTF-16.
    VarGraphic,
    Bytes { n: u32 },
    VarBytes,
    Date { n: u32 },
    Time { n: u32 },
    Timestamp { n: u32 },
    Lob(LobKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LobKind {
    Blob,
    Clob,
    Dbclob,
    Xml,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WireCol {
    pub wire: Wire,
    pub nullable: bool,
    /// The length override of the entry (DECIMAL: precision and scale, 2 bytes).
    pub length: u16,
}

/// Parses the concatenated QRYDSC objects into column layouts.
pub(crate) fn parse_qrydsc(desc: &[u8]) -> Result<Vec<WireCol>> {
    let mut cols = Vec::new();
    let mut pos = 0;
    let mut in_columns = false;
    while pos < desc.len() {
        let len = desc[pos] as usize;
        if len < 3 || pos + len > desc.len() {
            return Err(protocol(format!("FD:OCA triplet of {len} bytes at {pos} of {}", desc.len())));
        }
        let (ty, id) = (desc[pos + 1], desc[pos + 2]);
        match ty {
            // GDA / N-GDA: a group of columns, or another group we do not read
            0x75 | 0x76 => {
                in_columns = id == 0xD0;
                if in_columns {
                    entries(&desc[pos + 3..pos + len], &mut cols)?;
                }
            }
            // CPT: continues the preceding triplet
            0x7F => {
                if in_columns {
                    entries(&desc[pos + 3..pos + len], &mut cols)?;
                }
            }
            _ => in_columns = false,
        }
        pos += len;
    }
    if cols.is_empty() {
        return Err(protocol("QRYDSC describes no columns"));
    }
    Ok(cols)
}

fn entries(data: &[u8], cols: &mut Vec<WireCol>) -> Result<()> {
    if !data.len().is_multiple_of(3) {
        return Err(protocol("column entries of a QRYDSC group are not 3 bytes each"));
    }
    for e in data.chunks(3) {
        cols.push(column(e[0], u16::from_be_bytes([e[1], e[2]]))?);
    }
    Ok(())
}

fn column(lid: u8, len: u16) -> Result<WireCol> {
    let nullable = lid & 1 == 1;
    let n = len as u32;
    let wire = match lid & 0xFE {
        0x02 => Wire::Int4,
        0x04 => Wire::Int2,
        0x16 => Wire::Int8,
        0x0C => Wire::Float4,
        0x0A => Wire::Float8,
        0x0E => Wire::Decimal { bytes: ((len >> 8) / 2 + 1) as u8, scale: (len & 0xFF) as u8 },
        0xBA => Wire::DecFloat { bytes: len as u8 },
        0xBE => Wire::Bool,
        0x20 => Wire::Date { n },
        0x22 => Wire::Time { n },
        0x24 => Wire::Timestamp { n },
        0x26 | 0xC0 => Wire::Bytes { n },
        0x28 | 0x2A | 0xC2 => Wire::VarBytes,
        0x30 | 0x3C => Wire::Char { n },
        0x32 | 0x34 | 0x3E | 0x40 => Wire::VarChar,
        0x36 => Wire::Graphic { n },
        0x38 | 0x3A => Wire::VarGraphic,
        0xC4 | 0xC6 => Wire::Lob(LobKind::Xml),
        0xC8 => Wire::Lob(LobKind::Blob),
        0xCA | 0xCE => Wire::Lob(LobKind::Clob),
        0xCC => Wire::Lob(LobKind::Dbclob),
        other => return Err(protocol(format!("the server sends a column of DRDA type x{other:02X}, which this client does not read"))),
    };
    Ok(WireCol { wire, nullable, length: len })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_seen_on_the_wire() {
        // id INT NOT NULL, c_small SMALLINT, c_dec DECIMAL(10,2), c_vchar VARCHAR(100), c_blob BLOB; then the row layout
        let desc = [
            0x15, 0x76, 0xD0, 0x02, 0x00, 0x04, 0x05, 0x00, 0x02, 0x0F, 0x0A, 0x02, 0x3F, 0x00, 0x64, 0xC9, 0x80, 0x09, 0xBB, 0x00, 0x10,
            0x09, 0x71, 0xE0, 0x54, 0x00, 0x01, 0xD0, 0x00, 0x01,
        ];
        let cols = parse_qrydsc(&desc).unwrap();
        assert_eq!(cols.len(), 6);
        assert_eq!((cols[0].wire, cols[0].nullable), (Wire::Int4, false));
        assert_eq!((cols[1].wire, cols[1].nullable), (Wire::Int2, true));
        assert_eq!(cols[2].wire, Wire::Decimal { bytes: 6, scale: 2 });
        assert_eq!(cols[3].wire, Wire::VarChar);
        assert_eq!(cols[4].wire, Wire::Lob(LobKind::Blob));
        assert_eq!(cols[5].wire, Wire::DecFloat { bytes: 16 });
    }

    #[test]
    fn long_descriptors_continue_in_cpt_triplets() {
        let mut desc = vec![0x06, 0x76, 0xD0, 0x02, 0x00, 0x04];
        desc.extend_from_slice(&[0x06, 0x7F, 0x00, 0x05, 0x00, 0x02]);
        let cols = parse_qrydsc(&desc).unwrap();
        assert_eq!(cols.len(), 2);
    }

    #[test]
    fn broken_descriptors_are_errors() {
        assert!(parse_qrydsc(&[0x06, 0x76, 0xD0, 0x02, 0x00]).is_err());
        assert!(parse_qrydsc(&[0x07, 0x76, 0xD0, 0x02, 0x00, 0x04, 0x00]).is_err());
        assert!(parse_qrydsc(&[0x06, 0x76, 0xD0, 0x7E, 0x00, 0x04]).is_err());
        assert!(parse_qrydsc(&[0x09, 0x71, 0xE0, 0x54, 0x00, 0x01, 0xD0, 0x00, 0x01]).is_err());
    }
}
