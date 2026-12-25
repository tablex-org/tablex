//! Spanner's types: how a column is shown, and how an edited value is written back.
//!
//! | Spanner                              | Arrow    | text                                       |
//! |--------------------------------------|----------|--------------------------------------------|
//! | `BOOL`                               | Boolean  |                                            |
//! | `INT64`, PostgreSQL `oid`            | Int64    |                                            |
//! | `FLOAT64`, `FLOAT32`                 | Float    | `NaN` and the infinities are numbers       |
//! | `BYTES`, `PROTO`                     | Binary   | written back as `0x` + hex                 |
//! | `NUMERIC` (both dialects)            | Utf8     | the server's digits, exact; `NaN` (PG)     |
//! | `STRING`, `DATE`, `TIMESTAMP`, `JSON`, `UUID`, `INTERVAL`, `ENUM` | Utf8 | the server's text     |
//! | `ARRAY`, `STRUCT`                    | Utf8     | JSON; a `STRUCT` cannot be written         |
//!
//! A column of values is exactly what the reply says: a value that is not of its column's type fails
//! the read rather than being shown as something else.

use crate::dialect::Dialect;
use arrow_array::builder::{BinaryBuilder, BooleanBuilder, Float32Builder, Float64Builder, Int64Builder, StringBuilder};
use arrow_array::ArrayRef;
use arrow_schema::DataType;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::value::RawValue;
use serde_json::{Number, Value};
use std::fmt::Write;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ty {
    Bool,
    Int64,
    Oid,
    Float64,
    Float32,
    Numeric,
    String,
    Bytes,
    Date,
    Timestamp,
    Json,
    Uuid,
    Interval,
    Enum(String),
    Proto(String),
    Array(Box<Ty>),
    Struct(Vec<(String, Ty)>),
    /// A type code this build does not know.
    Other(String),
}

impl Ty {
    /// From the `Type` object of the REST API.
    pub(crate) fn parse(ty: &Value) -> Ty {
        let fqn = || ty["protoTypeFqn"].as_str().unwrap_or_default().to_owned();
        // A code newer than the server's JSON mapping is written as its number.
        if let Some(number) = ty["code"].as_u64() {
            return Ty::Other(number.to_string());
        }
        match ty["code"].as_str().unwrap_or_default() {
            "BOOL" => Ty::Bool,
            "INT64" if ty["typeAnnotation"] == "PG_OID" => Ty::Oid,
            "INT64" => Ty::Int64,
            "FLOAT64" => Ty::Float64,
            "FLOAT32" => Ty::Float32,
            "NUMERIC" => Ty::Numeric,
            "STRING" => Ty::String,
            "BYTES" => Ty::Bytes,
            "DATE" => Ty::Date,
            "TIMESTAMP" => Ty::Timestamp,
            "JSON" => Ty::Json,
            "UUID" => Ty::Uuid,
            "INTERVAL" => Ty::Interval,
            "ENUM" => Ty::Enum(fqn()),
            "PROTO" => Ty::Proto(fqn()),
            "ARRAY" => Ty::Array(Box::new(Ty::parse(&ty["arrayElementType"]))),
            "STRUCT" => Ty::Struct(
                ty["structType"]["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|field| (field["name"].as_str().unwrap_or_default().to_owned(), Ty::parse(&field["type"])))
                    .collect(),
            ),
            other => Ty::Other(other.to_owned()),
        }
    }

    /// The type as the database's dialect writes it.
    pub(crate) fn name(&self, dialect: Dialect) -> String {
        let pg = dialect == Dialect::Postgres;
        let pick = |google: &str, postgres: &str| if pg { postgres } else { google }.to_owned();
        match self {
            Ty::Bool => pick("BOOL", "boolean"),
            Ty::Int64 => pick("INT64", "bigint"),
            Ty::Oid => "oid".into(),
            Ty::Float64 => pick("FLOAT64", "double precision"),
            Ty::Float32 => pick("FLOAT32", "real"),
            Ty::Numeric => pick("NUMERIC", "numeric"),
            Ty::String => pick("STRING", "character varying"),
            Ty::Bytes => pick("BYTES", "bytea"),
            Ty::Date => pick("DATE", "date"),
            Ty::Timestamp => pick("TIMESTAMP", "timestamp with time zone"),
            Ty::Json => pick("JSON", "jsonb"),
            Ty::Uuid => pick("UUID", "uuid"),
            Ty::Interval => pick("INTERVAL", "interval"),
            Ty::Enum(fqn) => format!("ENUM<{fqn}>"),
            Ty::Proto(fqn) => format!("PROTO<{fqn}>"),
            Ty::Array(element) if pg => format!("{}[]", element.name(dialect)),
            Ty::Array(element) => format!("ARRAY<{}>", element.name(dialect)),
            Ty::Struct(fields) => {
                let fields: Vec<String> =
                    fields.iter().map(|(name, ty)| format!("{name} {}", ty.name(dialect)).trim_start().to_owned()).collect();
                format!("STRUCT<{}>", fields.join(", "))
            }
            Ty::Other(code) => code.clone(),
        }
    }

    /// The page column's type: its name, and whether the app must leave it alone.
    pub(crate) fn label(&self, dialect: Dialect) -> String {
        match self.writable() {
            true => self.name(dialect),
            false => format!("{} (read-only)", self.name(dialect)),
        }
    }

    /// Whether what is shown can be written back.
    pub(crate) fn writable(&self) -> bool {
        match self {
            Ty::Struct(_) | Ty::Other(_) => false,
            Ty::Array(element) => element.writable() && !matches!(**element, Ty::Array(_)),
            _ => true,
        }
    }

    pub(crate) fn arrow(&self) -> DataType {
        match self {
            Ty::Bool => DataType::Boolean,
            Ty::Int64 | Ty::Oid => DataType::Int64,
            Ty::Float64 => DataType::Float64,
            Ty::Float32 => DataType::Float32,
            Ty::Bytes | Ty::Proto(_) => DataType::Binary,
            _ => DataType::Utf8,
        }
    }

    /// The query parameter for `input`, a value of this column as the host writes it (never null).
    pub(crate) fn encode(&self, input: &Value) -> Result<Value, String> {
        let text = match input {
            Value::String(text) => text.as_str(),
            Value::Bool(value) if *self == Ty::Bool => return Ok(Value::Bool(*value)),
            other => return self.encode_text(&other.to_string()),
        };
        self.encode_text(text)
    }

    fn encode_text(&self, text: &str) -> Result<Value, String> {
        let refused = |what: &str| Err(format!("`{}` is not {what}", text.chars().take(80).collect::<String>()));
        let trimmed = text.trim();
        match self {
            Ty::Bool => match trimmed.to_ascii_lowercase().as_str() {
                "true" | "t" | "1" => Ok(Value::Bool(true)),
                "false" | "f" | "0" => Ok(Value::Bool(false)),
                _ => refused("true or false"),
            },
            Ty::Int64 | Ty::Oid => match trimmed.parse::<i64>() {
                Ok(value) => Ok(Value::String(value.to_string())),
                Err(_) => refused("a whole number of 64 bits"),
            },
            Ty::Float64 | Ty::Float32 => match float(trimmed) {
                Some(value) if value.is_nan() => Ok("NaN".into()),
                Some(value) if value.is_infinite() => Ok(if value > 0.0 { "Infinity" } else { "-Infinity" }.into()),
                Some(value) if *self == Ty::Float32 && (value as f32).is_infinite() => refused("in the range of a 32-bit float"),
                Some(value) => Number::from_f64(value).map(Value::Number).ok_or_else(|| "not a number".to_owned()),
                None => refused("a number"),
            },
            Ty::Numeric if is_decimal(trimmed) || trimmed == "NaN" => Ok(trimmed.into()),
            Ty::Numeric => refused("a decimal number"),
            Ty::String | Ty::Json => Ok(text.into()),
            Ty::Date | Ty::Timestamp | Ty::Uuid | Ty::Interval | Ty::Enum(_) => Ok(trimmed.into()),
            Ty::Bytes | Ty::Proto(_) => match hex_bytes(text) {
                Some(bytes) => Ok(STANDARD.encode(bytes).into()),
                None => refused("`0x` followed by an even number of hex digits"),
            },
            Ty::Array(element) => {
                let items: Vec<&RawValue> = serde_json::from_str(text).map_err(|_| "not a JSON array".to_owned())?;
                items
                    .into_iter()
                    .map(|item| match item.get() {
                        "null" => Ok(Value::Null),
                        quoted if quoted.starts_with('"') => {
                            let inner: String = serde_json::from_str(quoted).map_err(|error| error.to_string())?;
                            element.encode_text(&inner)
                        }
                        // The digits as written: a number does not pass through a float.
                        raw => element.encode_text(raw),
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map(Value::Array)
            }
            Ty::Struct(_) | Ty::Other(_) => Err("a value of this type cannot be written".into()),
        }
    }

    /// The JSON text of a value nested in an `ARRAY` or `STRUCT`, appended to `out`.
    fn render(&self, value: &Value, out: &mut String) -> Result<(), String> {
        let quoted = |out: &mut String, text: &str| {
            let _ = write!(out, "{}", Value::from(text));
        };
        match (self, value) {
            (_, Value::Null) => out.push_str("null"),
            (Ty::Array(element), Value::Array(items)) => {
                out.push('[');
                for (at, item) in items.iter().enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    element.render(item, out)?;
                }
                out.push(']');
            }
            (Ty::Struct(fields), Value::Array(items)) if items.len() == fields.len() => {
                // An object while the names can say which is which, else the values in order.
                let named = fields.iter().enumerate().all(|(at, (name, _))| {
                    !name.is_empty() && fields[..at].iter().all(|(other, _)| other != name)
                });
                out.push(if named { '{' } else { '[' });
                for (at, ((name, ty), item)) in fields.iter().zip(items).enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    if named {
                        quoted(out, name);
                        out.push(':');
                    }
                    ty.render(item, out)?;
                }
                out.push(if named { '}' } else { ']' });
            }
            (Ty::Bool, Value::Bool(value)) => {
                let _ = write!(out, "{value}");
            }
            (Ty::Int64 | Ty::Oid, Value::String(text)) if text.parse::<i64>().is_ok() => out.push_str(text),
            (Ty::Numeric, Value::String(text)) if serde_json::from_str::<Number>(text).is_ok() => out.push_str(text),
            (Ty::Float64, Value::Number(number)) => {
                let _ = write!(out, "{number}");
            }
            // Sent as the double it widens to: shown with the digits of its own width, as a column is.
            (Ty::Float32, Value::Number(number)) => {
                let narrow = number.as_f64().ok_or_else(|| mismatch(self))? as f32;
                out.push_str(&serde_json::to_string(&narrow).map_err(|_| mismatch(self))?);
            }
            (Ty::Bytes | Ty::Proto(_), Value::String(text)) => {
                let bytes = STANDARD.decode(text).map_err(|_| "bytes that are not base64")?;
                out.push_str("\"0x");
                for byte in bytes {
                    let _ = write!(out, "{byte:02x}");
                }
                out.push('"');
            }
            (Ty::Array(_) | Ty::Struct(_) | Ty::Bool | Ty::Int64 | Ty::Oid, _) => return Err(mismatch(self)),
            (Ty::Other(_), other) => {
                let _ = write!(out, "{other}");
            }
            (_, Value::String(text)) => quoted(out, text),
            _ => return Err(mismatch(self)),
        }
        Ok(())
    }
}

fn mismatch(ty: &Ty) -> String {
    format!("the server sent a value that is not a {}", ty.name(Dialect::Google))
}

/// A float as text: a number, `NaN`, or an infinity in any of its usual spellings.
fn float(text: &str) -> Option<f64> {
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if unsigned.eq_ignore_ascii_case("inf") || unsigned.eq_ignore_ascii_case("infinity") {
        return Some(if negative { f64::NEG_INFINITY } else { f64::INFINITY });
    }
    if unsigned.eq_ignore_ascii_case("nan") {
        return Some(f64::NAN);
    }
    // `parse` would also round a number too large for a float to infinity.
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

/// `[+-]digits[.digits][e[+-]digits]`.
fn is_decimal(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent.strip_prefix(['+', '-']).unwrap_or(exponent))),
        None => (unsigned, None),
    };
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    !(whole.is_empty() && fraction.is_empty())
        && digits(whole)
        && digits(fraction)
        && exponent.is_none_or(|exponent| !exponent.is_empty() && digits(exponent))
}

/// The bytes of `0x` + hex.
fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    let hex = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    if hex.len() % 2 != 0 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..hex.len()).step_by(2).map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok()).collect()
}

/// One column being filled.
pub(crate) enum Column {
    Bool(BooleanBuilder),
    Int(Int64Builder),
    Double(Float64Builder),
    Float(Float32Builder),
    Text(StringBuilder),
    Binary(BinaryBuilder),
}

impl Column {
    pub(crate) fn new(ty: &Ty) -> Self {
        match ty.arrow() {
            DataType::Boolean => Self::Bool(BooleanBuilder::new()),
            DataType::Int64 => Self::Int(Int64Builder::new()),
            DataType::Float64 => Self::Double(Float64Builder::new()),
            DataType::Float32 => Self::Float(Float32Builder::new()),
            DataType::Binary => Self::Binary(BinaryBuilder::new()),
            _ => Self::Text(StringBuilder::new()),
        }
    }

    /// Appends `value` of type `ty` and returns about how many bytes it takes.
    pub(crate) fn append(&mut self, ty: &Ty, value: &Value) -> Result<usize, String> {
        if value.is_null() {
            match self {
                Self::Bool(b) => b.append_null(),
                Self::Int(b) => b.append_null(),
                Self::Double(b) => b.append_null(),
                Self::Float(b) => b.append_null(),
                Self::Text(b) => b.append_null(),
                Self::Binary(b) => b.append_null(),
            }
            return Ok(1);
        }
        let number = || match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => float(text).filter(|value| !value.is_finite()),
            _ => None,
        };
        match self {
            Self::Bool(b) => b.append_value(value.as_bool().ok_or_else(|| mismatch(ty))?),
            Self::Int(b) => b.append_value(value.as_str().and_then(|text| text.parse().ok()).ok_or_else(|| mismatch(ty))?),
            Self::Double(b) => b.append_value(number().ok_or_else(|| mismatch(ty))?),
            Self::Float(b) => b.append_value(number().ok_or_else(|| mismatch(ty))? as f32),
            Self::Binary(b) => {
                let bytes = value.as_str().and_then(|text| STANDARD.decode(text).ok()).ok_or_else(|| mismatch(ty))?;
                b.append_value(&bytes);
                return Ok(bytes.len());
            }
            Self::Text(b) => {
                if matches!(ty, Ty::Array(_) | Ty::Struct(_) | Ty::Other(_)) {
                    let mut text = String::new();
                    match (ty, value) {
                        (Ty::Other(_), Value::String(value)) => text.push_str(value),
                        _ => ty.render(value, &mut text)?,
                    }
                    b.append_value(&text);
                    return Ok(text.len());
                }
                let text = value.as_str().ok_or_else(|| mismatch(ty))?;
                b.append_value(text);
                return Ok(text.len());
            }
        }
        Ok(8)
    }

    pub(crate) fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Bool(b) => Arc::new(b.finish()),
            Self::Int(b) => Arc::new(b.finish()),
            Self::Double(b) => Arc::new(b.finish()),
            Self::Float(b) => Arc::new(b.finish()),
            Self::Text(b) => Arc::new(b.finish()),
            Self::Binary(b) => Arc::new(b.finish()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::default_cell_text;
    use serde_json::json;

    fn cell(ty: &Value, value: Value) -> (String, bool) {
        let ty = Ty::parse(ty);
        let mut column = Column::new(&ty);
        column.append(&ty, &value).unwrap_or_else(|error| panic!("{ty:?} {value}: {error}"));
        let array = column.finish();
        (default_cell_text(&array, 0), arrow_array::Array::is_null(&array, 0))
    }

    fn code(code: &str) -> Value {
        json!({ "code": code })
    }

    #[test]
    fn values_are_shown_exactly() {
        for (ty, value, text) in [
            (code("BOOL"), json!(true), "true"),
            (code("INT64"), json!("9223372036854775807"), "9223372036854775807"),
            (code("INT64"), json!("-9223372036854775808"), "-9223372036854775808"),
            (code("FLOAT64"), json!(0.1), "0.1"),
            (code("FLOAT64"), json!("NaN"), "NaN"),
            (code("FLOAT64"), json!("-Infinity"), "-inf"),
            (code("FLOAT32"), json!(0.1), "0.1"),
            (code("FLOAT32"), json!("Infinity"), "inf"),
            (code("NUMERIC"), json!("99999999999999999999999999999.999999999"), "99999999999999999999999999999.999999999"),
            (json!({"code": "NUMERIC", "typeAnnotation": "PG_NUMERIC"}), json!("NaN"), "NaN"),
            (code("STRING"), json!("NULL"), "NULL"),
            (code("TIMESTAMP"), json!("0001-01-01T00:00:00.123456789Z"), "0001-01-01T00:00:00.123456789Z"),
            (code("BYTES"), json!("AP8="), "X'00FF'"),
            (code("JSON"), json!("{\"a\":1}"), "{\"a\":1}"),
            (json!({"code": "ENUM", "protoTypeFqn": "a.B"}), json!("2"), "2"),
        ] {
            assert_eq!(cell(&ty, value), (text.to_owned(), false), "{ty}");
        }
        for name in ["BOOL", "INT64", "FLOAT64", "STRING", "BYTES", "ARRAY"] {
            assert_eq!(cell(&code(name), Value::Null), ("NULL".to_owned(), true), "{name}");
        }
    }

    #[test]
    fn nested_values_are_json() {
        let structure = json!({"code": "ARRAY", "arrayElementType": {"code": "STRUCT", "structType": {"fields": [
            {"name": "a", "type": {"code": "INT64"}}, {"name": "b", "type": {"code": "BYTES"}}]}}});
        assert_eq!(cell(&structure, json!([["9007199254740993", "AP8="], null])).0, r#"[{"a":9007199254740993,"b":"0x00ff"},null]"#);
        let twice = json!({"code": "STRUCT", "structType": {"fields": [{"name": "", "type": {"code": "STRING"}}, {"name": "", "type": {"code": "FLOAT64"}}]}});
        assert_eq!(cell(&twice, json!(["x\"y", "NaN"])).0, r#"["x\"y","NaN"]"#);
        let numbers = json!({"code": "ARRAY", "arrayElementType": {"code": "NUMERIC"}});
        assert_eq!(cell(&numbers, json!(["1.000000000000000000001", null])).0, "[1.000000000000000000001,null]");
    }

    #[test]
    fn a_value_of_another_type_fails_the_read() {
        for (ty, value) in [(code("INT64"), json!("x")), (code("BOOL"), json!("true")), (code("FLOAT64"), json!("1.5")), (code("STRING"), json!(1))] {
            let ty = Ty::parse(&ty);
            assert!(Column::new(&ty).append(&ty, &value).is_err(), "{ty:?} {value}");
        }
    }

    #[test]
    fn what_is_typed_becomes_the_parameter_of_its_type() {
        let encode = |ty: &Value, value: Value| Ty::parse(ty).encode(&value);
        assert_eq!(encode(&code("INT64"), json!(5)), Ok(json!("5")));
        assert_eq!(encode(&code("INT64"), json!(" 9223372036854775807 ")), Ok(json!("9223372036854775807")));
        assert_eq!(encode(&code("BOOL"), json!("T")), Ok(json!(true)));
        assert_eq!(encode(&code("BOOL"), json!(false)), Ok(json!(false)));
        assert_eq!(encode(&code("FLOAT64"), json!("-inf")), Ok(json!("-Infinity")));
        assert_eq!(encode(&code("FLOAT64"), json!("nan")), Ok(json!("NaN")));
        assert_eq!(encode(&code("FLOAT64"), json!("1e3")), Ok(json!(1000.0)));
        assert_eq!(encode(&code("NUMERIC"), json!("-0.000000001")), Ok(json!("-0.000000001")));
        assert_eq!(encode(&code("STRING"), json!(" x ")), Ok(json!(" x ")));
        assert_eq!(encode(&code("STRING"), json!(7)), Ok(json!("7")));
        assert_eq!(encode(&code("BYTES"), json!("0x00fF")), Ok(json!("AP8=")));
        assert_eq!(encode(&code("BYTES"), json!("0x")), Ok(json!("")));
        let array = json!({"code": "ARRAY", "arrayElementType": {"code": "NUMERIC"}});
        assert_eq!(encode(&array, json!("[1.000000000000000000001, null, \"NaN\"]")), Ok(json!(["1.000000000000000000001", null, "NaN"])));
        for (ty, value) in [
            (code("INT64"), json!("9223372036854775808")),
            (code("INT64"), json!("1.5")),
            (code("BOOL"), json!("yes")),
            (code("FLOAT64"), json!("1e999")),
            (code("FLOAT32"), json!("1e39")),
            (code("NUMERIC"), json!("1,5")),
            (code("BYTES"), json!("abc")),
            (code("BYTES"), json!("0x1")),
            (array, json!("{}")),
            (json!({"code": "STRUCT"}), json!("[]")),
        ] {
            assert!(encode(&ty, value.clone()).is_err(), "{ty} {value}");
        }
    }

    #[test]
    fn types_are_named_as_the_dialect_writes_them() {
        let array = Ty::parse(&json!({"code": "ARRAY", "arrayElementType": {"code": "STRING"}}));
        assert_eq!(array.label(Dialect::Google), "ARRAY<STRING>");
        assert_eq!(array.label(Dialect::Postgres), "character varying[]");
        assert_eq!(Ty::parse(&json!({"code": "STRUCT"})).label(Dialect::Google), "STRUCT<> (read-only)");
        assert_eq!(Ty::parse(&code("TOKENLIST")).label(Dialect::Google), "TOKENLIST (read-only)");
        assert_eq!(Ty::parse(&json!({"code": "INT64", "typeAnnotation": "PG_OID"})).label(Dialect::Postgres), "oid");
    }

    #[test]
    fn nested_floats_show_the_digits_of_their_width() {
        let array = |code: &str| json!({"code": "ARRAY", "arrayElementType": {"code": code}});
        // As the server sends a 32-bit float: the double it widens to.
        assert_eq!(cell(&array("FLOAT32"), json!([f64::from(0.1_f32), f64::from(f32::MAX), "NaN", null])).0, r#"[0.1,3.4028235e+38,"NaN",null]"#);
        assert_eq!(cell(&array("FLOAT64"), json!([907.3038322028689])).0, "[907.3038322028689]");
        let structure = json!({"code": "STRUCT", "structType": {"fields": [{"name": "a", "type": {"code": "FLOAT32"}}]}});
        assert_eq!(cell(&structure, json!([f64::from(0.1_f32)])).0, r#"{"a":0.1}"#);
    }
}
