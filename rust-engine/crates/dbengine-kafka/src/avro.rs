//! Avro messages as JSON text: a schema of the registry, and one datum read by it.
//!
//! Only what a message browser needs: the binary encoding of one datum, written straight to JSON text with a
//! limit on its size and depth, so a broken message costs no more memory than a good one. The library for it
//! (`apache-avro`) builds a value tree first, loses the scale of a decimal on the way, and moves shared
//! dependencies of the other drivers.
//!
//! A union shows its value alone (not `{"string": "x"}`), logical types show as what they mean (a date, a time, a
//! decimal number as text, which keeps its digits), other bytes as base64.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Write as _;

/// How deep a schema or a message may nest.
const DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Logical {
    None,
    Date,
    /// Digits of a second after the point: 3, 6 or 9.
    Time(u32),
    Timestamp(u32),
    LocalTimestamp(u32),
    Decimal(u32),
    Duration,
}

#[derive(Debug, Clone)]
enum Node {
    Null,
    Boolean,
    Int(Logical),
    Long(Logical),
    Float,
    Double,
    Bytes(Logical),
    String,
    Fixed(usize, Logical),
    Enum(Vec<String>),
    Array(Box<Node>),
    Map(Box<Node>),
    Union(Vec<Node>),
    Record(Vec<(String, Node)>),
    /// A type that has a name, by its place in [`Schema::named`].
    Named(usize),
}

#[derive(Debug)]
pub(crate) struct Schema {
    root: Node,
    named: Vec<Node>,
}

struct Parser {
    named: Vec<Node>,
    names: HashMap<String, usize>,
}

fn text<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

/// The name in full: with its own namespace, the one of the attribute, or the enclosing one.
fn full_name(name: &str, namespace: Option<&str>) -> String {
    match namespace.filter(|namespace| !namespace.is_empty() && !name.contains('.')) {
        Some(namespace) => format!("{namespace}.{name}"),
        None => name.to_owned(),
    }
}

impl Parser {
    fn primitive(name: &str) -> Option<Node> {
        Some(match name {
            "null" => Node::Null,
            "boolean" => Node::Boolean,
            "int" => Node::Int(Logical::None),
            "long" => Node::Long(Logical::None),
            "float" => Node::Float,
            "double" => Node::Double,
            "bytes" => Node::Bytes(Logical::None),
            "string" => Node::String,
            _ => return None,
        })
    }

    fn parse(&mut self, schema: &Value, namespace: Option<&str>, depth: usize) -> Result<Node, String> {
        if depth > DEPTH {
            return Err("the schema nests too deep".into());
        }
        match schema {
            Value::String(name) => match Self::primitive(name) {
                Some(node) => Ok(node),
                None => {
                    // A name without a namespace is one of the enclosing namespace, or of none.
                    let known = self.names.get(&full_name(name, namespace)).or_else(|| self.names.get(name));
                    known.map(|index| Node::Named(*index)).ok_or_else(|| format!("the schema names `{name}`, which it does not define"))
                }
            },
            Value::Array(branches) => {
                branches.iter().map(|branch| self.parse(branch, namespace, depth + 1)).collect::<Result<_, _>>().map(Node::Union)
            }
            Value::Object(object) => self.parse_object(object, namespace, depth),
            _ => Err("the schema holds something that is no type".into()),
        }
    }

    fn parse_object(&mut self, object: &serde_json::Map<String, Value>, namespace: Option<&str>, depth: usize) -> Result<Node, String> {
        let kind = object.get("type").ok_or("a type of the schema has no `type`")?;
        let Some(kind) = kind.as_str() else {
            // `{"type": {"type": "array", …}}`
            return self.parse(kind, namespace, depth + 1);
        };
        let logical = text(object, "logicalType").unwrap_or_default();
        let scale = object.get("scale").and_then(Value::as_u64).and_then(|scale| u32::try_from(scale).ok()).unwrap_or(0);
        let part = |key: &str| object.get(key).ok_or_else(|| format!("a type `{kind}` of the schema has no `{key}`"));
        match kind {
            "record" | "error" | "enum" | "fixed" => {
                let name = text(object, "name").ok_or_else(|| format!("a type `{kind}` of the schema has no `name`"))?;
                let full = full_name(name, text(object, "namespace").or(namespace));
                let inner = full.rsplit_once('.').map(|(namespace, _)| namespace.to_owned());
                // Its place is taken before its fields are read: they may name it.
                let index = self.named.len();
                self.named.push(Node::Null);
                self.names.insert(full, index);
                let node = match kind {
                    "enum" => {
                        let symbols = part("symbols")?.as_array().ok_or("the symbols of an enum are no list")?;
                        Node::Enum(symbols.iter().map(|symbol| symbol.as_str().unwrap_or_default().to_owned()).collect())
                    }
                    "fixed" => {
                        let size = part("size")?.as_u64().and_then(|size| usize::try_from(size).ok()).ok_or("the size of a fixed is no number")?;
                        let logical = match logical {
                            "decimal" => Logical::Decimal(scale),
                            "duration" if size == 12 => Logical::Duration,
                            _ => Logical::None,
                        };
                        Node::Fixed(size, logical)
                    }
                    _ => {
                        let fields = part("fields")?.as_array().ok_or("the fields of a record are no list")?;
                        let mut read = Vec::with_capacity(fields.len());
                        for field in fields {
                            let field = field.as_object().ok_or("a field of a record is no object")?;
                            let name = text(field, "name").ok_or("a field of a record has no name")?;
                            let kind = field.get("type").ok_or_else(|| format!("the field `{name}` has no type"))?;
                            read.push((name.to_owned(), self.parse(kind, inner.as_deref(), depth + 1)?));
                        }
                        Node::Record(read)
                    }
                };
                self.named[index] = node;
                Ok(Node::Named(index))
            }
            "array" => Ok(Node::Array(Box::new(self.parse(part("items")?, namespace, depth + 1)?))),
            "map" => Ok(Node::Map(Box::new(self.parse(part("values")?, namespace, depth + 1)?))),
            other => Ok(match (self.parse(&Value::String(other.to_owned()), namespace, depth + 1)?, logical) {
                (Node::Int(_), "date") => Node::Int(Logical::Date),
                (Node::Int(_), "time-millis") => Node::Int(Logical::Time(3)),
                (Node::Long(_), "time-micros") => Node::Long(Logical::Time(6)),
                (Node::Long(_), "timestamp-millis") => Node::Long(Logical::Timestamp(3)),
                (Node::Long(_), "timestamp-micros") => Node::Long(Logical::Timestamp(6)),
                (Node::Long(_), "timestamp-nanos") => Node::Long(Logical::Timestamp(9)),
                (Node::Long(_), "local-timestamp-millis") => Node::Long(Logical::LocalTimestamp(3)),
                (Node::Long(_), "local-timestamp-micros") => Node::Long(Logical::LocalTimestamp(6)),
                (Node::Long(_), "local-timestamp-nanos") => Node::Long(Logical::LocalTimestamp(9)),
                (Node::Bytes(_), "decimal") => Node::Bytes(Logical::Decimal(scale)),
                (node, _) => node,
            }),
        }
    }
}

impl Schema {
    /// The schema of `source`, which may name types of `references` (each one's own references before it).
    pub(crate) fn parse(source: &str, references: &[String]) -> Result<Self, String> {
        let mut parser = Parser { named: Vec::new(), names: HashMap::new() };
        let mut read = |source: &str| {
            // A schema that is one name may be written without quotes.
            let schema = serde_json::from_str(source).unwrap_or_else(|_| Value::String(source.trim().to_owned()));
            parser.parse(&schema, None, 0)
        };
        for reference in references {
            read(reference)?;
        }
        let root = read(source)?;
        Ok(Self { root, named: parser.named })
    }

    /// The datum `bytes` as JSON text, and whether it was cut at `limit` bytes.
    pub(crate) fn json(&self, bytes: &[u8], limit: usize) -> Result<(String, bool), String> {
        let mut reader = Reader { schema: self, bytes, out: String::with_capacity(bytes.len().min(limit) * 2), limit };
        match reader.value(&self.root, 0) {
            Ok(()) if reader.bytes.is_empty() => Ok((reader.out, false)),
            Ok(()) => Err(format!("{} bytes are left after the message", reader.bytes.len())),
            Err(Stop::Full) => {
                let mut end = limit.min(reader.out.len());
                while !reader.out.is_char_boundary(end) {
                    end -= 1;
                }
                reader.out.truncate(end);
                Ok((reader.out, true))
            }
            Err(Stop::Bad(why)) => Err(why.to_owned()),
        }
    }
}

/// A zig-zag varint, taken from the front of `bytes`.
pub(crate) fn varint(bytes: &mut &[u8]) -> Option<i64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let (byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && *byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value >> 1) as i64 ^ -((value & 1) as i64));
        }
    }
    None
}

enum Stop {
    /// The text reached its limit.
    Full,
    Bad(&'static str),
}

const SHORT: Stop = Stop::Bad("the message ends before its schema does");

struct Reader<'a> {
    schema: &'a Schema,
    bytes: &'a [u8],
    out: String,
    limit: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], Stop> {
        let (taken, rest) = self.bytes.split_at_checked(count).ok_or(SHORT)?;
        self.bytes = rest;
        Ok(taken)
    }

    fn long(&mut self) -> Result<i64, Stop> {
        varint(&mut self.bytes).ok_or(Stop::Bad("a number of the message is cut off or too long"))
    }

    fn sized(&mut self) -> Result<&'a [u8], Stop> {
        let size = usize::try_from(self.long()?).map_err(|_| Stop::Bad("a length of the message is negative"))?;
        self.take(size)
    }

    fn text(&mut self) -> Result<&'a str, Stop> {
        std::str::from_utf8(self.sized()?).map_err(|_| Stop::Bad("a text of the message is not UTF-8"))
    }

    fn quote(&mut self, text: &str) {
        self.out.push_str(&serde_json::to_string(text).unwrap_or_default());
    }

    fn float(&mut self, value: f64, shown: impl std::fmt::Display) {
        if value.is_finite() {
            let _ = write!(self.out, "{shown}");
        } else {
            let _ = write!(self.out, "\"{shown}\"");
        }
    }

    fn number(&mut self, value: i64, logical: Logical) {
        let shown = match logical {
            Logical::Date => date(value),
            Logical::Time(digits) => time(value, digits),
            Logical::Timestamp(digits) => timestamp(value, digits) + "Z",
            Logical::LocalTimestamp(digits) => timestamp(value, digits),
            _ => {
                let _ = write!(self.out, "{value}");
                return;
            }
        };
        let _ = write!(self.out, "\"{shown}\"");
    }

    fn raw(&mut self, bytes: &[u8], logical: Logical) {
        match logical {
            Logical::Decimal(scale) => {
                let _ = write!(self.out, "\"{}\"", decimal(bytes, scale));
            }
            Logical::Duration => {
                let part = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
                let _ = write!(self.out, "{{\"months\":{},\"days\":{},\"millis\":{}}}", part(0), part(4), part(8));
            }
            _ => {
                self.out.push('"');
                // No more of it than the text may still hold.
                let room = self.limit.saturating_sub(self.out.len()) / 4 * 3 + 3;
                B64.encode_string(&bytes[..bytes.len().min(room)], &mut self.out);
                self.out.push('"');
            }
        }
    }

    /// The blocks of an array or a map: a count of items (negative: its size in bytes follows), until one of zero.
    fn blocks(&mut self, mut item: impl FnMut(&mut Self) -> Result<(), Stop>) -> Result<(), Stop> {
        let mut first = true;
        loop {
            let count = self.long()?;
            if count == 0 {
                return Ok(());
            }
            if count < 0 {
                self.long()?;
            }
            for _ in 0..count.unsigned_abs() {
                if !std::mem::take(&mut first) {
                    self.out.push(',');
                }
                item(self)?;
            }
        }
    }

    fn value(&mut self, node: &'a Node, depth: usize) -> Result<(), Stop> {
        if self.out.len() > self.limit {
            return Err(Stop::Full);
        }
        if depth > DEPTH {
            return Err(Stop::Bad("the message nests too deep"));
        }
        let schema = self.schema;
        match node {
            Node::Null => self.out.push_str("null"),
            Node::Boolean => match self.take(1)?[0] {
                0 => self.out.push_str("false"),
                1 => self.out.push_str("true"),
                _ => return Err(Stop::Bad("a boolean of the message is neither true nor false")),
            },
            Node::Int(logical) | Node::Long(logical) => {
                let value = self.long()?;
                self.number(value, *logical);
            }
            Node::Float => {
                let bytes = self.take(4)?;
                let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                self.float(f64::from(value), value);
            }
            Node::Double => {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(self.take(8)?);
                let value = f64::from_le_bytes(bytes);
                self.float(value, value);
            }
            Node::Bytes(logical) => {
                let bytes = self.sized()?;
                self.raw(bytes, *logical);
            }
            Node::Fixed(size, logical) => {
                let bytes = self.take(*size)?;
                self.raw(bytes, *logical);
            }
            Node::String => {
                let text = self.text()?;
                self.quote(text);
            }
            Node::Enum(symbols) => {
                let index = self.long()?;
                let symbol = usize::try_from(index).ok().and_then(|index| symbols.get(index));
                self.quote(symbol.ok_or(Stop::Bad("an enum of the message has a symbol its schema does not"))?);
            }
            Node::Array(items) => {
                self.out.push('[');
                self.blocks(|reader| reader.value(items, depth + 1))?;
                self.out.push(']');
            }
            Node::Map(values) => {
                self.out.push('{');
                self.blocks(|reader| {
                    let key = reader.text()?;
                    reader.quote(key);
                    reader.out.push(':');
                    reader.value(values, depth + 1)
                })?;
                self.out.push('}');
            }
            Node::Union(branches) => {
                let index = self.long()?;
                let branch = usize::try_from(index).ok().and_then(|index| branches.get(index));
                self.value(branch.ok_or(Stop::Bad("a union of the message has a branch its schema does not"))?, depth + 1)?;
            }
            Node::Record(fields) => {
                self.out.push('{');
                for (index, (name, node)) in fields.iter().enumerate() {
                    if index > 0 {
                        self.out.push(',');
                    }
                    self.quote(name);
                    self.out.push(':');
                    self.value(node, depth + 1)?;
                }
                self.out.push('}');
            }
            Node::Named(index) => self.value(&schema.named[*index], depth)?,
        }
        Ok(())
    }
}

/// `YYYY-MM-DD` of a day counted from 1970-01-01 (proleptic Gregorian).
fn date(days: i64) -> String {
    // Days from 0000-03-01, in eras of 400 years. An Avro date is an `int`, a timestamp's day is smaller still.
    let days = days.saturating_add(719_468);
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// `HH:MM:SS.fff` of a time of day in units of 10^-`digits` seconds.
fn time(value: i64, digits: u32) -> String {
    let unit = 10i64.pow(digits);
    let seconds = value.div_euclid(unit);
    let width = digits as usize;
    format!("{:02}:{:02}:{:02}.{:0width$}", seconds / 3600, seconds / 60 % 60, seconds % 60, value.rem_euclid(unit))
}

fn timestamp(value: i64, digits: u32) -> String {
    let day = 86_400 * 10i64.pow(digits);
    format!("{}T{}", date(value.div_euclid(day)), time(value.rem_euclid(day), digits))
}

/// The number of a big-endian two's complement integer with `scale` digits after the point.
fn decimal(bytes: &[u8], scale: u32) -> String {
    let negative = bytes.first().is_some_and(|byte| byte & 0x80 != 0);
    // Its magnitude in base 10^9, the lowest digits first.
    let mut digits: Vec<u32> = Vec::new();
    let mut push = |byte: u8| {
        let mut carry = u64::from(byte);
        for digit in &mut digits {
            let value = u64::from(*digit) * 256 + carry;
            *digit = (value % 1_000_000_000) as u32;
            carry = value / 1_000_000_000;
        }
        if carry > 0 {
            digits.push(carry as u32);
        }
    };
    if negative {
        // -x is !x + 1: the carry of the 1 runs from the end over the bytes that are zero.
        let zeros = bytes.iter().rev().take_while(|byte| **byte == 0).count();
        let last = bytes.len() - zeros - 1;
        for (index, byte) in bytes.iter().enumerate() {
            push(match index.cmp(&last) {
                std::cmp::Ordering::Less => !byte,
                std::cmp::Ordering::Equal => (!byte).wrapping_add(1),
                std::cmp::Ordering::Greater => 0,
            });
        }
    } else {
        bytes.iter().for_each(|byte| push(*byte));
    }
    let mut text = digits.last().map_or_else(|| "0".to_owned(), u32::to_string);
    for digit in digits.iter().rev().skip(1) {
        let _ = write!(text, "{digit:09}");
    }
    let scale = scale.min(10_000) as usize;
    if scale > 0 {
        if text.len() <= scale {
            text.insert_str(0, &"0".repeat(scale + 1 - text.len()));
        }
        text.insert(text.len() - scale, '.');
    }
    if negative {
        text.insert(0, '-');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn long(value: i64) -> Vec<u8> {
        let mut rest = ((value << 1) ^ (value >> 63)) as u64;
        let mut out = Vec::new();
        while rest >= 0x80 {
            out.push(rest as u8 | 0x80);
            rest >>= 7;
        }
        out.push(rest as u8);
        out
    }

    fn string(text: &str) -> Vec<u8> {
        [long(text.len() as i64), text.as_bytes().to_vec()].concat()
    }

    fn read(schema: &str, bytes: &[u8]) -> Result<String, String> {
        Schema::parse(schema, &[])?.json(bytes, 1 << 20).map(|(text, cut)| {
            assert!(!cut);
            text
        })
    }

    #[test]
    fn a_record_shows_every_type_as_what_it_means() {
        let schema = r#"{"type":"record","name":"Order","namespace":"shop","fields":[
            {"name":"id","type":"long"},{"name":"ok","type":"boolean"},{"name":"note","type":["null","string"]},
            {"name":"none","type":["null","string"]},{"name":"price","type":{"type":"bytes","logicalType":"decimal","precision":9,"scale":2}},
            {"name":"day","type":{"type":"int","logicalType":"date"}},{"name":"at","type":{"type":"long","logicalType":"timestamp-millis"}},
            {"name":"clock","type":{"type":"long","logicalType":"time-micros"}},{"name":"local","type":{"type":"long","logicalType":"local-timestamp-micros"}},
            {"name":"state","type":{"type":"enum","name":"State","symbols":["NEW","PAID"]}},{"name":"was","type":"State"},
            {"name":"tags","type":{"type":"array","items":"string"}},{"name":"sizes","type":{"type":"map","values":"int"}},
            {"name":"ratio","type":"double"},{"name":"part","type":"float"},{"name":"nan","type":"double"},
            {"name":"raw","type":"bytes"},{"name":"code","type":{"type":"fixed","name":"Code","size":2}},
            {"name":"span","type":{"type":"fixed","name":"Span","size":12,"logicalType":"duration"}}]}"#;
        let bytes = [
            long(-7),
            vec![1],
            long(1),
            string("a \"b\"\né"),
            long(0),
            long(2),
            vec![0xff, 0x38], // -200
            long(20_000),
            long(-1),
            long(3_723_000_004),
            long(1_700_000_000_123_456),
            long(1),
            long(0),
            long(2),
            string("x"),
            string("y"),
            long(-1),
            long(2),
            string("z"),
            long(0),
            long(1),
            string("m"),
            long(300),
            long(0),
            2.5f64.to_le_bytes().to_vec(),
            0.1f32.to_le_bytes().to_vec(),
            f64::NAN.to_le_bytes().to_vec(),
            long(2),
            vec![0xff, 0xfe],
            vec![1, 2],
            [1u32, 2, 3].iter().flat_map(|part| part.to_le_bytes()).collect(),
        ]
        .concat();
        let text = read(schema, &bytes).unwrap();
        assert_eq!(
            text,
            "{\"id\":-7,\"ok\":true,\"note\":\"a \\\"b\\\"\\né\",\"none\":null,\"price\":\"-2.00\",\"day\":\"2024-10-04\",\
             \"at\":\"1969-12-31T23:59:59.999Z\",\"clock\":\"01:02:03.000004\",\"local\":\"2023-11-14T22:13:20.123456\",\
             \"state\":\"PAID\",\"was\":\"NEW\",\"tags\":[\"x\",\"y\",\"z\"],\"sizes\":{\"m\":300},\"ratio\":2.5,\"part\":0.1,\"nan\":\"NaN\",\
             \"raw\":\"//4=\",\"code\":\"AQI=\",\"span\":{\"months\":1,\"days\":2,\"millis\":3}}"
        );
        assert!(serde_json::from_str::<Value>(&text).is_ok());
    }

    #[test]
    fn names_are_found_in_their_namespace_in_a_reference_and_in_themselves() {
        let address = r#"{"type":"record","name":"Address","namespace":"geo","fields":[{"name":"city","type":"string"}]}"#;
        let person = r#"{"type":"record","name":"shop.Person","fields":[{"name":"home","type":"geo.Address"},
            {"name":"friend","type":["null","Person"]}]}"#;
        let schema = Schema::parse(person, &[address.to_owned()]).unwrap();
        let bytes = [string("Hue"), long(1), string("Hoi An"), long(0)].concat();
        assert_eq!(schema.json(&bytes, 1000).unwrap().0, r#"{"home":{"city":"Hue"},"friend":{"home":{"city":"Hoi An"},"friend":null}}"#);
        assert!(Schema::parse(person, &[]).unwrap_err().contains("geo.Address"));
        // A primitive schema, quoted or not.
        assert_eq!(read("\"string\"", &string("k")).unwrap(), "\"k\"");
        assert_eq!(read("long", &long(5)).unwrap(), "5");
    }

    #[test]
    fn a_broken_message_is_an_error_and_an_endless_one_is_cut() {
        assert!(read("\"string\"", &long(50)).unwrap_err().contains("ends before"));
        assert!(read("\"string\"", &long(-1)).unwrap_err().contains("negative"));
        assert!(read("\"int\"", &[2, 9]).unwrap_err().contains("1 bytes are left"));
        assert!(read("\"long\"", &[0xff; 12]).unwrap_err().contains("too long"));
        assert!(read(r#"["null","int"]"#, &long(4)).unwrap_err().contains("branch"));
        assert!(read(r#"{"type":"enum","name":"E","symbols":["A"]}"#, &long(1)).unwrap_err().contains("symbol"));
        // A trillion nulls take no byte of the message: the text's limit ends them.
        let nulls = Schema::parse(r#"{"type":"array","items":"null"}"#, &[]).unwrap();
        let (text, cut) = nulls.json(&long(1_000_000_000_000), 1000).unwrap();
        assert!(cut && text.len() == 1000 && text.starts_with("[null,null"));
        // A record that is only itself never ends.
        let endless = Schema::parse(r#"{"type":"record","name":"R","fields":[{"name":"r","type":"R"}]}"#, &[]).unwrap();
        assert!(endless.json(&[], 1 << 20).unwrap_err().contains("too deep"));
    }

    #[test]
    fn decimals_of_any_size_keep_their_digits() {
        assert_eq!(decimal(&[], 0), "0");
        assert_eq!(decimal(&[0], 3), "0.000");
        assert_eq!(decimal(&[5], 3), "0.005");
        assert_eq!(decimal(&[0x80], 0), "-128");
        assert_eq!(decimal(&[0xff], 1), "-0.1");
        assert_eq!(decimal(&[0xff, 0x00], 0), "-256");
        for value in [i128::MAX, i128::MIN, 123_456_789_012_345_678_901_234_567_890, -1_000_000_000_000_000_000_000] {
            assert_eq!(decimal(&value.to_be_bytes(), 0), value.to_string());
        }
        // 2^136, past any integer type.
        let mut large = vec![0u8; 18];
        large[0] = 1;
        assert_eq!(decimal(&large, 0), "87112285931760246646623899502532662132736");
    }

    #[test]
    fn dates_go_both_ways_from_1970() {
        for (days, shown) in [(0, "1970-01-01"), (-1, "1969-12-31"), (11_016, "2000-02-29"), (-719_162, "0001-01-01"), (2_932_896, "9999-12-31")] {
            assert_eq!(date(days), shown);
        }
        assert!(date(i64::MAX).len() > 10 && date(i64::MIN).len() > 10);
        assert!(timestamp(i64::MIN, 3).contains('T'));
    }
}
