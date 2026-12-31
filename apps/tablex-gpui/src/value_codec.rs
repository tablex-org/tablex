//! What the bytes of a value say once they are unpacked: gzip and zlib data is decompressed, MessagePack is shown as JSON, and a Protobuf
//! message as its field numbers and values (its names are only in the schema). Display only: the stored value is never changed.
//!
//! One decoder for every kind of connection. The bytes come from a binary cell, or from the text a value that is not UTF-8 is shown as
//! (see [`bytes_of_text`]): Base64 (Kafka, NATS), `BinData` (MongoDB), `0x…` and `\x…` hex, `\xNN` escapes (Redis).

use base64::Engine as _;
use serde::ser::{Serialize, SerializeMap as _, SerializeSeq as _, Serializer};
use std::io::Read as _;

/// Most bytes a value is unpacked to: enough to read, and a small value that unpacks to gigabytes stops here.
const MAX_UNPACKED: usize = 4 * 1024 * 1024;
/// Longest text looked at for bytes written as text: this runs when a cell is selected.
const MAX_TEXT: usize = 2 * 1024 * 1024;
/// Compressed data inside compressed data, at most this deep.
const MAX_LAYERS: usize = 3;
/// Messages inside messages, at most this deep.
const MAX_DEPTH: usize = 32;
/// Fields of a message and the messages in it.
const MAX_FIELDS: usize = 100_000;

/// What bytes were unpacked to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    /// What was found, the outer layer first: `gzip`, `JSON`.
    pub layers: Vec<&'static str>,
    pub text: String,
    /// Only the start of the value: it is larger than what is unpacked, or cut.
    pub truncated: bool,
    /// Nothing in the bytes says what they are (Protobuf has no mark): a view offers this but does not open on it.
    pub guess: bool,
}

impl Decoded {
    /// `gzip · JSON`.
    pub fn label(&self) -> String {
        self.layers.join(" \u{00B7} ")
    }
}

/// `bytes` unpacked, `None` when they are plain text or nothing that is known.
pub fn decode(bytes: &[u8]) -> Option<Decoded> {
    let mut layers = Vec::new();
    let mut truncated = false;
    let mut unpacked: Option<Vec<u8>> = None;
    while layers.len() < MAX_LAYERS {
        let Some((name, inner, cut)) = decompress(unpacked.as_deref().unwrap_or(bytes)) else { break };
        layers.push(name);
        truncated |= cut;
        unpacked = Some(inner);
        if cut {
            break;
        }
    }
    let compressed = unpacked.is_some();
    let bytes = unpacked.as_deref().unwrap_or(bytes);
    let mut guess = false;
    let text = if let Some(text) = readable(bytes, truncated) {
        match crate::json_text::pretty(text.trim()).filter(|_| text.trim_start().starts_with(['{', '['])) {
            Some(json) => {
                layers.push("JSON");
                json
            }
            None if compressed => {
                layers.push("text");
                text.to_owned()
            }
            None => return None,
        }
    } else if let Some(json) = message_pack(bytes) {
        layers.push("MessagePack");
        json
    } else if let Some(fields) = protobuf(bytes) {
        layers.push("Protobuf");
        guess = !compressed;
        fields
    } else if compressed {
        // A dump of a few megabytes helps nobody: the start says what it is.
        const SHOWN: usize = 64 * 1024;
        truncated |= bytes.len() > SHOWN;
        crate::redis::hex_dump(&bytes[..bytes.len().min(SHOWN)])
    } else {
        return None;
    };
    Some(Decoded { layers, text, truncated, guess })
}

/// The bytes a value shown as text stands for, `None` for text that is only text.
pub fn bytes_of_text(value: &str) -> Option<Vec<u8>> {
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_TEXT {
        return None;
    }
    if let Some(inside) = value.strip_prefix("BinData(").and_then(|rest| rest.strip_suffix(')')) {
        let (_, text) = inside.split_once(',')?;
        return base64::engine::general_purpose::STANDARD.decode(text.trim().trim_matches(['\'', '"'])).ok();
    }
    if value.starts_with('{') && value.contains("\"$binary\"") {
        let value: serde_json::Value = serde_json::from_str(value).ok()?;
        return base64::engine::general_purpose::STANDARD.decode(value.get("$binary")?.get("base64")?.as_str()?).ok();
    }
    if let Some(digits) = value.strip_prefix("0x").or_else(|| value.strip_prefix("0X")).or_else(|| value.strip_prefix("\\x")) {
        let hex = digits.as_bytes();
        if !hex.is_empty() && hex.len().is_multiple_of(2) && hex.iter().all(u8::is_ascii_hexdigit) {
            return hex.chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()).collect();
        }
    }
    if value.contains("\\x") {
        return unescape(value);
    }
    crate::value_view::decode_base64(value)
}

/// [`decode`] of the bytes `value` stands for.
pub fn decode_text(value: &str) -> Option<Decoded> {
    decode(&bytes_of_text(value)?)
}

/// The bytes of [`crate::redis::display_key`]'s text of bytes that are not UTF-8: printable ASCII as it is, `\\`, and `\xNN`.
fn unescape(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        match (byte, bytes.get(at + 1)) {
            (b'\\', Some(b'\\')) => {
                out.push(b'\\');
                at += 2;
            }
            (b'\\', Some(b'x')) => {
                out.push(u8::from_str_radix(value.get(at + 2..at + 4)?, 16).ok()?);
                at += 4;
            }
            (0x20..=0x7e, _) if byte != b'\\' => {
                out.push(byte);
                at += 1;
            }
            _ => return None,
        }
    }
    Some(out)
}

/// `bytes` as text a person can read: UTF-8 with no control characters but line breaks and tabs. A cut value may end inside a character.
fn readable(bytes: &[u8], cut: bool) -> Option<&str> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if cut && error.error_len().is_none() => std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    (!text.is_empty() && !text.chars().any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))).then_some(text)
}

/// The name of the compression, what it unpacks to, and whether that is only its start.
fn decompress(bytes: &[u8]) -> Option<(&'static str, Vec<u8>, bool)> {
    let limit = MAX_UNPACKED as u64 + 1;
    let mut out = Vec::new();
    let (name, end) = match bytes {
        [0x1f, 0x8b, 8, ..] => ("gzip", flate2::read::MultiGzDecoder::new(bytes).take(limit).read_to_end(&mut out)),
        // The two bytes of a zlib header are a multiple of 31, which few other values are.
        [0x78, flags, ..] if (0x7800 + u16::from(*flags)).is_multiple_of(31) => {
            ("zlib", flate2::read::ZlibDecoder::new(bytes).take(limit).read_to_end(&mut out))
        }
        _ => return None,
    };
    let cut = match end {
        Ok(_) => out.len() > MAX_UNPACKED,
        // The value itself is cut (a long Redis string is read in part): its start still reads.
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => true,
        Err(_) => return None,
    };
    out.truncate(MAX_UNPACKED);
    Some((name, out, cut))
}

// ---- MessagePack -------------------------------------------------------------

/// MessagePack as JSON. Only a map or an array that takes every byte: a single number or string says nothing about the bytes.
fn message_pack(bytes: &[u8]) -> Option<String> {
    if !matches!(bytes.first()?, 0x80..=0x9f | 0xdc..=0xdf) || bytes.len() < 2 {
        return None;
    }
    let mut rest = bytes;
    let value = rmpv::decode::read_value_ref_with_max_depth(&mut rest, MAX_DEPTH * 2).ok()?;
    rest.is_empty().then(|| serde_json::to_string_pretty(&Json(&value)).ok())?
}

/// A MessagePack value written as JSON in the order it was stored. What JSON has no form for is text: bytes are `0x…`, a timestamp is
/// ISO 8601, another extension names its type.
struct Json<'a>(&'a rmpv::ValueRef<'a>);

impl Json<'_> {
    /// The text of a map key: JSON keys are strings.
    fn key(&self) -> String {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::String(text)) => text,
            Ok(other) => other.to_string(),
            Err(_) => String::new(),
        }
    }
}

impl Serialize for Json<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use rmpv::ValueRef;
        match self.0 {
            ValueRef::Nil => serializer.serialize_unit(),
            ValueRef::Boolean(value) => serializer.serialize_bool(*value),
            ValueRef::Integer(value) => match (value.as_u64(), value.as_i64()) {
                (Some(value), _) => serializer.serialize_u64(value),
                (None, Some(value)) => serializer.serialize_i64(value),
                (None, None) => serializer.serialize_unit(),
            },
            ValueRef::F32(value) if !value.is_finite() => serializer.collect_str(value),
            ValueRef::F64(value) if !value.is_finite() => serializer.collect_str(value),
            ValueRef::F32(value) => serializer.serialize_f32(*value),
            ValueRef::F64(value) => serializer.serialize_f64(*value),
            ValueRef::String(value) => match value.as_str() {
                Some(text) => serializer.serialize_str(text),
                None => serializer.serialize_str(&crate::binary_value::to_hex_literal(value.as_bytes())),
            },
            ValueRef::Binary(bytes) => serializer.serialize_str(&crate::binary_value::to_hex_literal(bytes)),
            ValueRef::Array(items) => {
                let mut out = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    out.serialize_element(&Json(item))?;
                }
                out.end()
            }
            ValueRef::Map(entries) => {
                let mut out = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    out.serialize_entry(&Json(key).key(), &Json(value))?;
                }
                out.end()
            }
            ValueRef::Ext(kind, bytes) => match (*kind == -1).then(|| timestamp(bytes)).flatten() {
                Some(at) => serializer.collect_str(&at),
                None => serializer.serialize_str(&format!("ext({kind}) {}", crate::binary_value::to_hex_literal(bytes))),
            },
        }
    }
}

/// The timestamp extension: seconds in 4 bytes, nanoseconds (30 bits) and seconds (34) in 8, or nanoseconds in 4 and seconds in 8.
fn timestamp(bytes: &[u8]) -> Option<jiff::Timestamp> {
    let (seconds, nanos) = match bytes.len() {
        4 => (i64::from(u32::from_be_bytes(bytes.try_into().ok()?)), 0),
        8 => {
            let both = u64::from_be_bytes(bytes.try_into().ok()?);
            ((both & 0x3_ffff_ffff) as i64, (both >> 34) as u32)
        }
        12 => (i64::from_be_bytes(bytes[4..].try_into().ok()?), u32::from_be_bytes(bytes[..4].try_into().ok()?)),
        _ => return None,
    };
    jiff::Timestamp::new(seconds, i32::try_from(nanos).ok()?).ok()
}

// ---- Protobuf ----------------------------------------------------------------

/// A field of a message, as far as the bytes tell without the schema.
enum Field<'a> {
    Varint(u64),
    Fixed64([u8; 8]),
    Fixed32([u8; 4]),
    Text(&'a str),
    Message(Vec<(u32, Field<'a>)>),
    Bytes(&'a [u8]),
}

/// A Protobuf message as `field: value` lines, nested messages in braces.
fn protobuf(bytes: &[u8]) -> Option<String> {
    // Two bytes are a message too (`08 01`), and so are most other pairs of bytes.
    if bytes.len() < 4 {
        return None;
    }
    let mut left = MAX_FIELDS;
    let fields = message(bytes, 0, &mut left)?;
    let mut out = String::new();
    write_fields(&fields, 0, &mut out);
    Some(out)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for index in 0..10 {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f).checked_shl(index * 7)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// The fields of a message that takes every one of `bytes`.
fn message<'a>(mut bytes: &'a [u8], depth: usize, left: &mut usize) -> Option<Vec<(u32, Field<'a>)>> {
    let mut fields = Vec::new();
    while !bytes.is_empty() {
        *left = left.checked_sub(1)?;
        let tag = varint(&mut bytes)?;
        let number = u32::try_from(tag >> 3).ok().filter(|number| (1..=0x1fff_ffff).contains(number))?;
        let field = match tag & 7 {
            0 => Field::Varint(varint(&mut bytes)?),
            1 => {
                let (value, rest) = bytes.split_first_chunk::<8>()?;
                bytes = rest;
                Field::Fixed64(*value)
            }
            2 => {
                let length = usize::try_from(varint(&mut bytes)?).ok()?;
                let (value, rest) = bytes.split_at_checked(length)?;
                bytes = rest;
                if value.is_empty() {
                    Field::Text("")
                } else if let Some(text) = readable(value, false) {
                    Field::Text(text)
                } else {
                    // What was counted in bytes that turn out to be no message is given back.
                    let before = *left;
                    match (depth < MAX_DEPTH).then(|| message(value, depth + 1, left)).flatten() {
                        Some(fields) => Field::Message(fields),
                        None => {
                            *left = before;
                            Field::Bytes(value)
                        }
                    }
                }
            }
            5 => {
                let (value, rest) = bytes.split_first_chunk::<4>()?;
                bytes = rest;
                Field::Fixed32(*value)
            }
            // Groups (3 and 4) went out of use with proto2: in a guess they are noise.
            _ => return None,
        };
        fields.push((number, field));
    }
    Some(fields)
}

fn write_fields(fields: &[(u32, Field<'_>)], depth: usize, out: &mut String) {
    use std::fmt::Write as _;
    for (number, field) in fields {
        out.extend(std::iter::repeat_n("  ", depth));
        let _ = match field {
            // The same bytes are a negative number of an int field.
            Field::Varint(value) if *value > i64::MAX as u64 => writeln!(out, "{number}: {value} ({})", *value as i64),
            Field::Varint(value) => writeln!(out, "{number}: {value}"),
            Field::Fixed64(value) => writeln!(out, "{number}: 0x{:016x} ({})", u64::from_le_bytes(*value), f64::from_le_bytes(*value)),
            Field::Fixed32(value) => writeln!(out, "{number}: 0x{:08x} ({})", u32::from_le_bytes(*value), f32::from_le_bytes(*value)),
            Field::Text(text) => writeln!(out, "{number}: {}", serde_json::to_string(text).unwrap_or_default()),
            Field::Bytes(bytes) => writeln!(out, "{number}: {}", crate::binary_value::to_hex_literal(bytes)),
            Field::Message(inner) => {
                let _ = writeln!(out, "{number} {{");
                write_fields(inner, depth + 1, out);
                out.extend(std::iter::repeat_n("  ", depth));
                writeln!(out, "}}")
            }
        };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write as _;

    pub(crate) fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    /// `{"id": 7, "name": "Ada", "tags": ["a", true, null]}`.
    pub(crate) const PACKED: &[u8] = b"\x83\xa2id\x07\xa4name\xa3Ada\xa4tags\x93\xa1a\xc3\xc0";
    /// Field 1 = 150, field 2 = "testing", field 3 = { 1: 5 }.
    pub(crate) const MESSAGE: &[u8] = b"\x08\x96\x01\x12\x07testing\x1a\x02\x08\x05";

    #[test]
    fn compressed_data_is_unpacked_and_what_is_in_it_is_read() {
        let made = decode(&gzip(br#"{"b":1.50,"a":[1]}"#)).unwrap();
        assert_eq!((made.label().as_str(), made.truncated, made.guess), ("gzip \u{00B7} JSON", false, false));
        assert!(made.text.contains("1.50") && made.text.find("\"b\"") < made.text.find("\"a\""), "{}", made.text);
        assert_eq!(decode(&gzip(b"plain")).unwrap().layers, ["gzip", "text"]);
        assert_eq!(decode(&gzip(&gzip(PACKED))).unwrap().layers, ["gzip", "gzip", "MessagePack"]);
        // Compressed Protobuf is still named, and bytes nobody knows are a dump.
        assert_eq!(decode(&gzip(MESSAGE)).unwrap().layers, ["gzip", "Protobuf"]);
        let dump = decode(&gzip(&[0, 1, 2, 255])).unwrap();
        assert_eq!(dump.layers, ["gzip"]);
        assert!(dump.text.contains("00 01 02 ff"));
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(b"[1,2]").unwrap();
        assert_eq!(decode(&zlib.finish().unwrap()).unwrap().layers, ["zlib", "JSON"]);
    }

    #[test]
    fn a_value_that_unpacks_to_far_more_stops_and_a_cut_one_shows_its_start() {
        let bomb = decode(&gzip(&vec![b'a'; MAX_UNPACKED * 4])).unwrap();
        assert!(bomb.truncated && bomb.text.len() == MAX_UNPACKED);
        let text: String = (0..20_000).map(|n| format!("line {n} \u{e9}\n")).collect();
        let whole = gzip(text.as_bytes());
        let cut = decode(&whole[..whole.len() / 2]).unwrap();
        assert!(cut.truncated && text.starts_with(&cut.text) && !cut.text.is_empty());
    }

    #[test]
    fn message_pack_is_json_in_its_own_order() {
        let made = decode(PACKED).unwrap();
        assert_eq!((made.layers.as_slice(), made.guess), (["MessagePack"].as_slice(), false));
        assert_eq!(made.text.split_whitespace().collect::<String>(), r#"{"id":7,"name":"Ada","tags":["a",true,null]}"#);
        // A number as a key, bytes, a timestamp, and the largest integer.
        let made = decode(b"\x84\x01\xc4\x02\x00\xff\xa1t\xd6\xff\x65\x53\xf1\x00\xa1n\xcf\xff\xff\xff\xff\xff\xff\xff\xff\xa1f\xca\x7f\xc0\x00\x00").unwrap();
        for part in [r#""1": "0x00ff""#, r#""t": "2023-11-14T22:13:20Z""#, r#""n": 18446744073709551615"#, r#""f": "NaN""#] {
            assert!(made.text.contains(part), "{part} in {}", made.text);
        }
        // Bytes left over, a length that is not there, and arrays in arrays without end are no MessagePack.
        assert_eq!(message_pack(b"\x91\x01\x02"), None);
        assert_eq!(message_pack(b"\xdd\xff\xff\xff\xff\x01"), None);
        assert_eq!(message_pack(&[0x91; 5000]), None);
    }

    #[test]
    fn protobuf_shows_field_numbers_and_says_it_is_a_guess() {
        let made = decode(MESSAGE).unwrap();
        assert!(made.guess);
        assert_eq!(made.text, "1: 150\n2: \"testing\"\n3 {\n  1: 5\n}\n");
        let made = decode(b"\x08\xff\xff\xff\xff\xff\xff\xff\xff\xff\x01\x15\x00\x00\x80\x3f\x19\x00\x00\x00\x00\x00\x00\x00\x40\x22\x01\xff").unwrap();
        assert_eq!(made.text, "1: 18446744073709551615 (-1)\n2: 0x3f800000 (1)\n3: 0x4000000000000000 (2)\n4: 0xff\n");
        assert_eq!(decode(b"\x08\x96\x01\x12\x20short"), None);
        assert_eq!(decode(b"\x00\x01\x02\x03\x04"), None, "field 0 does not exist");
    }

    #[test]
    fn bytes_are_read_from_each_text_a_value_is_shown_as() {
        let base64 = base64::engine::general_purpose::STANDARD.encode(PACKED);
        let hex = crate::binary_value::to_hex_literal(PACKED);
        for text in [
            base64.clone(),
            format!("BinData(0, '{base64}')"),
            format!(r#"{{"$binary": {{"base64": "{base64}", "subType": "00"}}}}"#),
            hex.clone(),
            hex.replacen("0x", "\\x", 1),
            crate::redis::display_key(PACKED),
        ] {
            assert_eq!(bytes_of_text(&text).as_deref(), Some(PACKED), "{text}");
            assert_eq!(decode_text(&text).unwrap().layers, ["MessagePack"]);
        }
        let odd = [b'\\', b'x', 0xff, 0, b' ', b'\\'];
        assert_eq!(bytes_of_text(&format!("a{}b", crate::redis::display_key(&odd))).as_deref(), Some([b"a".as_slice(), &odd, b"b"].concat().as_slice()));
        // Words, numbers and paths stand for themselves.
        for text in ["", "customer", "username", "12345678", "C:\\xampp\\htdocs", "hello world", "{\"a\": 1}", "BinData(0, <100 bytes>)"] {
            assert_eq!(decode_text(text), None, "{text}");
        }
    }
}
