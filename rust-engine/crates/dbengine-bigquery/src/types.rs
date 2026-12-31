//! BigQuery's types: how a column is shown, and how an edited value is written back.
//!
//! | BigQuery                                   | Arrow    | text                                        |
//! |--------------------------------------------|----------|---------------------------------------------|
//! | `BOOL`                                     | Boolean  |                                             |
//! | `INT64`                                    | Int64    |                                             |
//! | `FLOAT64`                                  | Float64  | `NaN` and the infinities are numbers        |
//! | `BYTES`                                    | Binary   | written back as `0x` + hex                  |
//! | `NUMERIC`, `BIGNUMERIC`                    | Utf8     | the server's digits, exact                  |
//! | `TIMESTAMP`                                | Utf8     | UTC, RFC 3339, from the server's microseconds |
//! | `TIMESTAMP(12)`                            | Utf8     | read-only: how the server sends picoseconds is not documented |
//! | `STRING`, `DATE`, `DATETIME`, `TIME`, `INTERVAL`, `GEOGRAPHY`, `JSON`, `RANGE` | Utf8 | the server's text |
//! | `ARRAY`, `STRUCT`                          | Utf8     | JSON; a `STRUCT` cannot be written          |
//!
//! Every value arrives as a string (`{"v": ..}`), a list (`ARRAY`) or a record (`{"f": [..]}`). A column holds exactly
//! what the reply says: a value that is not of its column's type fails the read rather than being shown as something else.

use arrow_array::builder::{BinaryBuilder, BooleanBuilder, Float64Builder, Int64Builder, StringBuilder};
use arrow_array::ArrayRef;
use arrow_schema::DataType;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use chrono::{DateTime, SecondsFormat};
use serde_json::{json, Number, Value};
use std::fmt::Write;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ty {
    Bool,
    Int64,
    Float64,
    Numeric,
    BigNumeric,
    String,
    Bytes,
    Date,
    DateTime,
    Time,
    Timestamp,
    /// `TIMESTAMP(12)`.
    TimestampPicos,
    Interval,
    Geography,
    Json,
    /// Of `DATE`, `DATETIME` or `TIMESTAMP`.
    Range(String),
    Array(Box<Ty>),
    Struct(Vec<(String, Ty)>),
    /// A type this build does not know.
    Other(String),
}

/// What a value of a type is in a statement: its parameter's type, and the call around the placeholder.
pub(crate) struct Param {
    pub kind: Value,
    pub before: &'static str,
    pub after: String,
}

impl Ty {
    /// From a `TableFieldSchema` (a result's column or a table's).
    pub(crate) fn of(field: &Value) -> Ty {
        let one = Ty::element(field);
        match field["mode"].as_str() {
            Some("REPEATED") => Ty::Array(Box::new(one)),
            _ => one,
        }
    }

    fn element(field: &Value) -> Ty {
        let picos = field["timestampPrecision"].as_str() == Some("12") || field["timestampPrecision"] == 12;
        match field["type"].as_str().unwrap_or_default() {
            "TIMESTAMP" if picos => Ty::TimestampPicos,
            "TIMESTAMP_PICOS" => Ty::TimestampPicos,
            "BOOLEAN" | "BOOL" => Ty::Bool,
            "INTEGER" | "INT64" => Ty::Int64,
            "FLOAT" | "FLOAT64" => Ty::Float64,
            "NUMERIC" => Ty::Numeric,
            "BIGNUMERIC" => Ty::BigNumeric,
            "STRING" => Ty::String,
            "BYTES" => Ty::Bytes,
            "DATE" => Ty::Date,
            "DATETIME" => Ty::DateTime,
            "TIME" => Ty::Time,
            "TIMESTAMP" => Ty::Timestamp,
            "INTERVAL" => Ty::Interval,
            "GEOGRAPHY" => Ty::Geography,
            "JSON" => Ty::Json,
            "RANGE" => Ty::Range(field["rangeElementType"]["type"].as_str().unwrap_or_default().to_owned()),
            "RECORD" | "STRUCT" => Ty::Struct(
                field["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|field| (field["name"].as_str().unwrap_or_default().to_owned(), Ty::of(field)))
                    .collect(),
            ),
            other => Ty::Other(other.to_owned()),
        }
    }

    /// The type as GoogleSQL writes it.
    pub(crate) fn name(&self) -> String {
        match self {
            Ty::Bool => "BOOL".into(),
            Ty::Int64 => "INT64".into(),
            Ty::Float64 => "FLOAT64".into(),
            Ty::Numeric => "NUMERIC".into(),
            Ty::BigNumeric => "BIGNUMERIC".into(),
            Ty::String => "STRING".into(),
            Ty::Bytes => "BYTES".into(),
            Ty::Date => "DATE".into(),
            Ty::DateTime => "DATETIME".into(),
            Ty::Time => "TIME".into(),
            Ty::Timestamp => "TIMESTAMP".into(),
            Ty::TimestampPicos => "TIMESTAMP(12)".into(),
            Ty::Interval => "INTERVAL".into(),
            Ty::Geography => "GEOGRAPHY".into(),
            Ty::Json => "JSON".into(),
            Ty::Range(element) if element.is_empty() => "RANGE".into(),
            Ty::Range(element) => format!("RANGE<{element}>"),
            Ty::Array(element) => format!("ARRAY<{}>", element.name()),
            Ty::Struct(fields) => {
                let fields: Vec<String> = fields.iter().map(|(name, ty)| format!("{name} {}", ty.name()).trim_start().to_owned()).collect();
                format!("STRUCT<{}>", fields.join(", "))
            }
            Ty::Other(code) => code.clone(),
        }
    }

    /// The page column's type: its name, and whether the app must leave it alone.
    pub(crate) fn label(&self) -> String {
        match self.param() {
            Some(_) => self.name(),
            // Said where the value is read: nothing tells whether the server cuts the last six digits.
            None if *self == Ty::TimestampPicos => format!("{}, may be cut to microseconds (read-only)", self.name()),
            None => format!("{} (read-only)", self.name()),
        }
    }

    pub(crate) fn arrow(&self) -> DataType {
        match self {
            Ty::Bool => DataType::Boolean,
            Ty::Int64 => DataType::Int64,
            Ty::Float64 => DataType::Float64,
            Ty::Bytes => DataType::Binary,
            _ => DataType::Utf8,
        }
    }

    /// How a value of this type is written; `None` when what is shown cannot be written back.
    pub(crate) fn param(&self) -> Option<Param> {
        let as_is = |kind: String| Some(Param { kind: json!({ "type": kind }), before: "", after: String::new() });
        // Text the statement turns into the value: the types a parameter cannot be told apart by.
        let converted = |before: &'static str, after: String| Some(Param { kind: json!({ "type": "STRING" }), before, after });
        match self {
            Ty::Struct(_) | Ty::Other(_) | Ty::TimestampPicos => None,
            Ty::Range(element) if element.is_empty() => None,
            Ty::Json => converted("PARSE_JSON(", ")".into()),
            Ty::Geography => converted("ST_GEOGFROMTEXT(", ")".into()),
            Ty::Interval => converted("CAST(", " AS INTERVAL)".into()),
            Ty::Range(element) => converted("CAST(", format!(" AS RANGE<{element}>)")),
            Ty::Array(element) => {
                let element = element.param().filter(|param| param.before.is_empty() && param.kind.get("arrayType").is_none())?;
                Some(Param { kind: json!({ "type": "ARRAY", "arrayType": element.kind }), before: "", after: String::new() })
            }
            scalar => as_is(scalar.name()),
        }
    }

    /// The `QueryParameterValue` for `input`, a value of this column as the host writes it (never null).
    pub(crate) fn encode(&self, input: &Value) -> Result<Value, String> {
        let text = match input {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        match self {
            Ty::Array(element) => {
                let items: Vec<Box<serde_json::value::RawValue>> = serde_json::from_str(&text).map_err(|_| "not a JSON array".to_owned())?;
                let values = items
                    .iter()
                    .map(|item| match item.get() {
                        "null" => Err("BigQuery stores no NULL inside an array".to_owned()),
                        quoted if quoted.starts_with('"') => {
                            let inner: String = serde_json::from_str(quoted).map_err(|error| error.to_string())?;
                            element.scalar(&inner)
                        }
                        // The digits as written: a number does not pass through a float.
                        raw => element.scalar(raw),
                    })
                    .map(|value| value.map(|value| json!({ "value": value })))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(json!({ "arrayValues": values }))
            }
            _ => Ok(json!({ "value": self.scalar(&text)? })),
        }
    }

    fn scalar(&self, text: &str) -> Result<String, String> {
        let refused = |what: &str| Err(format!("`{}` is not {what}", text.chars().take(80).collect::<String>()));
        let trimmed = text.trim();
        match self {
            Ty::Bool => match trimmed.to_ascii_lowercase().as_str() {
                "true" | "t" | "1" => Ok("true".into()),
                "false" | "f" | "0" => Ok("false".into()),
                _ => refused("true or false"),
            },
            Ty::Int64 => match trimmed.parse::<i64>() {
                Ok(value) => Ok(value.to_string()),
                Err(_) => refused("a whole number of 64 bits"),
            },
            Ty::Float64 => match float(trimmed) {
                Some(value) if value.is_nan() => Ok("NaN".into()),
                Some(value) if value.is_infinite() => Ok(if value > 0.0 { "Infinity" } else { "-Infinity" }.into()),
                Some(value) => Ok(Number::from_f64(value).ok_or("not a number")?.to_string()),
                None => refused("a number"),
            },
            Ty::Numeric | Ty::BigNumeric if is_decimal(trimmed) => Ok(trimmed.into()),
            Ty::Numeric | Ty::BigNumeric => refused("a decimal number"),
            Ty::String | Ty::Json => Ok(text.into()),
            Ty::Date | Ty::DateTime | Ty::Time | Ty::Timestamp | Ty::Interval | Ty::Geography | Ty::Range(_) => Ok(trimmed.into()),
            Ty::Bytes => match hex_bytes(text) {
                Some(bytes) => Ok(STANDARD.encode(bytes)),
                None => refused("`0x` followed by an even number of hex digits"),
            },
            Ty::Array(_) | Ty::Struct(_) | Ty::Other(_) | Ty::TimestampPicos => Err("a value of this type cannot be written".into()),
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
                    element.render(&item["v"], out)?;
                }
                out.push(']');
            }
            (Ty::Struct(fields), Value::Object(record)) => {
                let items = record.get("f").and_then(Value::as_array).filter(|items| items.len() == fields.len());
                let items = items.ok_or_else(|| mismatch(self))?;
                // An object while the names can say which is which, else the values in order.
                let named = fields
                    .iter()
                    .enumerate()
                    .all(|(at, (name, _))| !name.is_empty() && fields[..at].iter().all(|(other, _)| other != name));
                out.push(if named { '{' } else { '[' });
                for (at, ((name, ty), item)) in fields.iter().zip(items).enumerate() {
                    if at > 0 {
                        out.push(',');
                    }
                    if named {
                        quoted(out, name);
                        out.push(':');
                    }
                    ty.render(&item["v"], out)?;
                }
                out.push(if named { '}' } else { ']' });
            }
            (Ty::Bool, Value::String(text)) if text == "true" || text == "false" => out.push_str(text),
            (Ty::Int64, Value::String(text)) if text.parse::<i64>().is_ok() => out.push_str(text),
            (Ty::Float64, Value::String(text)) => match float(text) {
                Some(number) if number.is_finite() => out.push_str(text),
                Some(_) => quoted(out, text),
                None => return Err(mismatch(self)),
            },
            (Ty::Numeric | Ty::BigNumeric, Value::String(text)) if serde_json::from_str::<Number>(text).is_ok() => out.push_str(text),
            (Ty::Bytes, Value::String(text)) => {
                let bytes = STANDARD.decode(text).map_err(|_| "bytes that are not base64")?;
                out.push_str("\"0x");
                for byte in bytes {
                    let _ = write!(out, "{byte:02x}");
                }
                out.push('"');
            }
            (Ty::Timestamp, Value::String(text)) => quoted(out, &timestamp(text).ok_or_else(|| mismatch(self))?),
            (Ty::TimestampPicos, Value::String(text)) => quoted(out, &timestamp(text).unwrap_or_else(|| text.clone())),
            (Ty::Range(element), Value::String(text)) => quoted(out, &range(element, text)),
            (Ty::Array(_) | Ty::Struct(_) | Ty::Bool | Ty::Int64 | Ty::Numeric | Ty::BigNumeric, _) => return Err(mismatch(self)),
            (Ty::Other(_), Value::String(text)) => quoted(out, text),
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
    format!("the server sent a value that is not a {}", ty.name())
}

/// Microseconds since 1970 (`formatOptions.useInt64Timestamp`) as RFC 3339 in UTC.
fn timestamp(micros: &str) -> Option<String> {
    let instant = DateTime::from_timestamp_micros(micros.parse().ok()?)?;
    Some(instant.to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

/// `[start, end)` of a `RANGE<element>`: a `TIMESTAMP` bound may come as microseconds (`useInt64Timestamp`) or as text.
fn range(element: &str, text: &str) -> String {
    let bounds = text.strip_prefix('[').and_then(|text| text.strip_suffix(')')).and_then(|text| text.split_once(", "));
    match bounds {
        Some((start, end)) if element == "TIMESTAMP" => {
            let bound = |text: &str| timestamp(text).unwrap_or_else(|| text.to_owned());
            format!("[{}, {})", bound(start), bound(end))
        }
        _ => text.to_owned(),
    }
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
    Text(StringBuilder),
    Binary(BinaryBuilder),
}

impl Column {
    pub(crate) fn new(ty: &Ty) -> Self {
        match ty.arrow() {
            DataType::Boolean => Self::Bool(BooleanBuilder::new()),
            DataType::Int64 => Self::Int(Int64Builder::new()),
            DataType::Float64 => Self::Double(Float64Builder::new()),
            DataType::Binary => Self::Binary(BinaryBuilder::new()),
            _ => Self::Text(StringBuilder::new()),
        }
    }

    /// Appends `value` (a cell's `v`) of type `ty` and returns about how many bytes it takes.
    pub(crate) fn append(&mut self, ty: &Ty, value: &Value) -> Result<usize, String> {
        if value.is_null() {
            match self {
                Self::Bool(b) => b.append_null(),
                Self::Int(b) => b.append_null(),
                Self::Double(b) => b.append_null(),
                Self::Text(b) => b.append_null(),
                Self::Binary(b) => b.append_null(),
            }
            return Ok(1);
        }
        let text = value.as_str();
        match self {
            Self::Bool(b) => b.append_value(match text {
                Some("true") => true,
                Some("false") => false,
                _ => return Err(mismatch(ty)),
            }),
            Self::Int(b) => b.append_value(text.and_then(|text| text.parse().ok()).ok_or_else(|| mismatch(ty))?),
            Self::Double(b) => b.append_value(text.and_then(float).ok_or_else(|| mismatch(ty))?),
            Self::Binary(b) => {
                let bytes = text.and_then(|text| STANDARD.decode(text).ok()).ok_or_else(|| mismatch(ty))?;
                b.append_value(&bytes);
                return Ok(bytes.len());
            }
            Self::Text(b) => {
                let shown = match (ty, text) {
                    (Ty::Array(_) | Ty::Struct(_), _) | (Ty::Other(_), None) => {
                        let mut out = String::new();
                        ty.render(value, &mut out)?;
                        b.append_value(&out);
                        return Ok(out.len());
                    }
                    (Ty::Timestamp, Some(micros)) => {
                        let out = timestamp(micros).ok_or_else(|| mismatch(ty))?;
                        b.append_value(&out);
                        return Ok(out.len());
                    }
                    (Ty::TimestampPicos, Some(text)) => {
                        let out = timestamp(text).unwrap_or_else(|| text.to_owned());
                        b.append_value(&out);
                        return Ok(out.len());
                    }
                    (Ty::Range(element), Some(text)) => {
                        let out = range(element, text);
                        b.append_value(&out);
                        return Ok(out.len());
                    }
                    (_, Some(text)) => text,
                    (_, None) => return Err(mismatch(ty)),
                };
                b.append_value(shown);
                return Ok(shown.len());
            }
        }
        Ok(8)
    }

    pub(crate) fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Bool(b) => Arc::new(b.finish()),
            Self::Int(b) => Arc::new(b.finish()),
            Self::Double(b) => Arc::new(b.finish()),
            Self::Text(b) => Arc::new(b.finish()),
            Self::Binary(b) => Arc::new(b.finish()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::default_cell_text;

    fn cell(ty: &Value, value: Value) -> (String, bool) {
        let ty = Ty::of(ty);
        let mut column = Column::new(&ty);
        column.append(&ty, &value).unwrap_or_else(|error| panic!("{ty:?} {value}: {error}"));
        let array = column.finish();
        (default_cell_text(&array, 0), arrow_array::Array::is_null(&array, 0))
    }

    fn kind(kind: &str) -> Value {
        json!({ "type": kind })
    }

    #[test]
    fn values_of_every_type_are_shown_exactly() {
        for (ty, value, text) in [
            ("BOOLEAN", "true", "true"),
            ("BOOL", "false", "false"),
            ("INTEGER", "9223372036854775807", "9223372036854775807"),
            ("INT64", "-9223372036854775808", "-9223372036854775808"),
            ("FLOAT", "0.1", "0.1"),
            ("FLOAT64", "907.3038322028689", "907.3038322028689"),
            ("FLOAT64", "NaN", "NaN"),
            ("FLOAT64", "Infinity", "inf"),
            ("FLOAT64", "-Infinity", "-inf"),
            ("NUMERIC", "99999999999999999999999999999.999999999", "99999999999999999999999999999.999999999"),
            ("BIGNUMERIC", "578960446186580977117854925043439539266.34992332820282019728792003956564819967", "578960446186580977117854925043439539266.34992332820282019728792003956564819967"),
            ("STRING", "NULL", "NULL"),
            ("BYTES", "AP8=", "X'00FF'"),
            ("DATE", "0001-01-01", "0001-01-01"),
            ("DATETIME", "2024-01-02T03:04:05.123456", "2024-01-02T03:04:05.123456"),
            ("TIME", "03:04:05.5", "03:04:05.5"),
            ("TIMESTAMP", "1704164645123456", "2024-01-02T03:04:05.123456Z"),
            ("TIMESTAMP", "-62135596800000000", "0001-01-01T00:00:00Z"),
            ("TIMESTAMP", "253402300799999999", "9999-12-31T23:59:59.999999Z"),
            ("INTERVAL", "1-2 3 4:5:6.789", "1-2 3 4:5:6.789"),
            ("GEOGRAPHY", "POINT(1 2)", "POINT(1 2)"),
            ("JSON", "{\"a\":1}", "{\"a\":1}"),
        ] {
            assert_eq!(cell(&kind(ty), json!(value)), (text.to_owned(), false), "{ty}");
        }
        let range = json!({"type": "RANGE", "rangeElementType": {"type": "DATE"}});
        assert_eq!(cell(&range, json!("[2024-01-01, UNBOUNDED)")).0, "[2024-01-01, UNBOUNDED)");
        for name in ["BOOL", "INT64", "FLOAT64", "STRING", "BYTES", "RECORD"] {
            assert_eq!(cell(&kind(name), Value::Null), ("NULL".to_owned(), true), "{name}");
        }
    }

    #[test]
    fn nested_values_are_json() {
        let structure = json!({"type": "RECORD", "mode": "REPEATED", "fields": [
            {"name": "a", "type": "INTEGER"}, {"name": "b", "type": "BYTES"}, {"name": "at", "type": "TIMESTAMP"},
            {"name": "f", "type": "FLOAT", "mode": "REPEATED"}]});
        let value = json!([{"v": {"f": [{"v": "9007199254740993"}, {"v": "AP8="}, {"v": "0"}, {"v": [{"v": "1.5"}, {"v": "NaN"}]}]}}, {"v": null}]);
        assert_eq!(
            cell(&structure, value).0,
            r#"[{"a":9007199254740993,"b":"0x00ff","at":"1970-01-01T00:00:00Z","f":[1.5,"NaN"]},null]"#
        );
        let numbers = json!({"type": "BIGNUMERIC", "mode": "REPEATED"});
        assert_eq!(cell(&numbers, json!([{"v": "1.000000000000000000000000000001"}])).0, "[1.000000000000000000000000000001]");
        assert_eq!(cell(&numbers, json!([])).0, "[]");
    }

    #[test]
    fn a_value_of_another_type_fails_the_read() {
        for (ty, value) in [
            ("INT64", json!("x")),
            ("BOOL", json!("yes")),
            ("STRING", json!(1)),
            ("TIMESTAMP", json!("2024-01-02 03:04:05+00")),
            ("RECORD", json!({"f": [{"v": "1"}]})),
        ] {
            let ty = Ty::of(&kind(ty));
            assert!(Column::new(&ty).append(&ty, &value).is_err(), "{ty:?} {value}");
        }
    }

    #[test]
    fn types_are_named_and_say_what_cannot_be_edited() {
        let structure = Ty::of(&json!({"type": "RECORD", "fields": [
            {"name": "a", "type": "INTEGER"}, {"name": "b", "type": "STRING", "mode": "REPEATED"}]}));
        assert_eq!(structure.name(), "STRUCT<a INT64, b ARRAY<STRING>>");
        assert_eq!(structure.label(), "STRUCT<a INT64, b ARRAY<STRING>> (read-only)");
        assert_eq!(Ty::of(&json!({"type": "RANGE", "rangeElementType": {"type": "DATE"}})).label(), "RANGE<DATE>");
        assert_eq!(Ty::of(&json!({"type": "INTEGER", "mode": "REPEATED"})).label(), "ARRAY<INT64>");
        assert_eq!(Ty::of(&json!({"type": "JSON", "mode": "REPEATED"})).label(), "ARRAY<JSON> (read-only)");
        assert_eq!(Ty::of(&kind("FOREIGN")).label(), "FOREIGN (read-only)");
    }

    #[test]
    fn timestamps_in_ranges_and_of_twelve_digits_lose_nothing() {
        let range = json!({"type": "RANGE", "rangeElementType": {"type": "TIMESTAMP"}});
        assert_eq!(cell(&range, json!("[1704164645123456, UNBOUNDED)")).0, "[2024-01-02T03:04:05.123456Z, UNBOUNDED)");
        assert_eq!(cell(&range, json!("[2024-01-02 03:04:05+00, 2024-02-02 00:00:00+00)")).0, "[2024-01-02 03:04:05+00, 2024-02-02 00:00:00+00)");
        let mut nested = range.clone();
        nested["mode"] = "REPEATED".into();
        assert_eq!(cell(&nested, json!([{"v": "[UNBOUNDED, 0)"}])).0, r#"["[UNBOUNDED, 1970-01-01T00:00:00Z)"]"#);
        let picos = json!({"type": "TIMESTAMP", "timestampPrecision": "12"});
        assert_eq!(cell(&picos, json!("2024-01-02T03:04:05.123456789012Z")).0, "2024-01-02T03:04:05.123456789012Z");
        assert_eq!(cell(&picos, json!("1704164645123456")).0, "2024-01-02T03:04:05.123456Z");
        let ty = Ty::of(&picos);
        assert_eq!(ty.name(), "TIMESTAMP(12)");
        // The app leaves a column whose label ends so alone.
        assert_eq!(ty.label(), "TIMESTAMP(12), may be cut to microseconds (read-only)");
        assert!(ty.encode(&json!("2024-01-02T03:04:05Z")).is_err());
    }

    #[test]
    fn what_is_typed_becomes_the_parameter_of_its_type() {
        let encode = |ty: &str, value: Value| Ty::of(&kind(ty)).encode(&value);
        assert_eq!(encode("INT64", json!(5)), Ok(json!({"value": "5"})));
        assert_eq!(encode("INT64", json!(" 9223372036854775807 ")), Ok(json!({"value": "9223372036854775807"})));
        assert_eq!(encode("BOOL", json!("T")), Ok(json!({"value": "true"})));
        assert_eq!(encode("BOOL", json!(false)), Ok(json!({"value": "false"})));
        assert_eq!(encode("FLOAT64", json!("-inf")), Ok(json!({"value": "-Infinity"})));
        assert_eq!(encode("FLOAT64", json!("907.3038322028689")), Ok(json!({"value": "907.3038322028689"})));
        assert_eq!(encode("NUMERIC", json!("-0.000000001")), Ok(json!({"value": "-0.000000001"})));
        assert_eq!(encode("STRING", json!(" x ")), Ok(json!({"value": " x "})));
        assert_eq!(encode("STRING", json!([1, 2])), Ok(json!({"value": "[1,2]"})));
        assert_eq!(encode("BYTES", json!("0x00fF")), Ok(json!({"value": "AP8="})));
        let array = Ty::of(&json!({"type": "NUMERIC", "mode": "REPEATED"}));
        assert_eq!(
            array.encode(&json!("[1.000000000000000000001, \"2\"]")),
            Ok(json!({"arrayValues": [{"value": "1.000000000000000000001"}, {"value": "2"}]}))
        );
        assert!(array.encode(&json!("[1, null]")).is_err() && array.encode(&json!("{}")).is_err());
        for (ty, value) in [("INT64", "9223372036854775808"), ("INT64", "1.5"), ("BOOL", "yes"), ("FLOAT64", "1e999"), ("NUMERIC", "1,5"), ("BYTES", "0x1")] {
            assert!(encode(ty, json!(value)).is_err(), "{ty} {value}");
        }
        let param = |ty: &Value| Ty::of(ty).param().map(|param| format!("{}?{} {}", param.before, param.after, param.kind["type"].as_str().unwrap()));
        assert_eq!(param(&kind("JSON")).as_deref(), Some("PARSE_JSON(?) STRING"));
        assert_eq!(param(&json!({"type": "RANGE", "rangeElementType": {"type": "DATE"}})).as_deref(), Some("CAST(? AS RANGE<DATE>) STRING"));
        assert_eq!(param(&kind("INT64")).as_deref(), Some("? INT64"));
    }
}
