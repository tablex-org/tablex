//! Downloading the value of a Redis key as JSON or CSV. The value comes page by page (the driver's `redis.key` rows) and
//! is written as it arrives, so a key of a million elements is never held whole.
//!
//! What each type becomes (a row is the cells of one element, as the key tab shows them):
//!
//! | type   | rows                     | JSON                                   | CSV columns       |
//! |--------|--------------------------|----------------------------------------|-------------------|
//! | string | `value`                  | the text (JSON text is written as JSON) | `value`           |
//! | hash   | `field`, `value`         | `{"field": "value", ...}`               | `field,value`     |
//! | list   | `index`, `value`         | `["value", ...]` in order               | `index,value`     |
//! | set    | `member`                 | `["member", ...]`                       | `member`          |
//! | zset   | `member`, `score`        | `[{"member": .., "score": 1.5}, ...]`   | `member,score`    |
//! | stream | `id`, `fields` (JSON)    | `[{"id": .., "fields": {..}}, ...]`     | `id,fields`       |

use crate::redis::KeyType;
use serde_json::Value;
use std::io::{self, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Csv,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Csv => "csv",
        }
    }
}

/// The columns of a key's rows, as the driver names them.
pub fn columns(key_type: KeyType) -> &'static [&'static str] {
    match key_type {
        KeyType::String => &["value"],
        KeyType::Hash => &["field", "value"],
        KeyType::List => &["index", "value"],
        KeyType::Set => &["member"],
        KeyType::ZSet => &["member", "score"],
        KeyType::Stream => &["id", "fields"],
    }
}

fn json_text(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

/// A score as a JSON number when it is one (`inf` and `nan` stay text).
fn score(text: &str) -> String {
    text.parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
        .map_or_else(|| json_text(text), |number| number.to_string())
}

/// A string value as JSON: JSON text (an object or an array) as it is, anything else as a JSON string.
fn string_value(text: &str) -> String {
    let trimmed = text.trim();
    let container = trimmed.starts_with(['{', '[']) && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok();
    if container {
        crate::json_text::pretty(trimmed).unwrap_or_else(|| trimmed.to_owned())
    } else {
        json_text(text)
    }
}

/// The text of a stream entry's fields as a JSON object (they are written as the driver sent them, which is one).
fn stream_fields(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(_)) => text.to_owned(),
        _ => json_text(text),
    }
}

/// Writes the rows of one key.
pub struct KeyDownload<W: Write> {
    writer: W,
    key_type: KeyType,
    format: Format,
    rows: usize,
}

impl<W: Write> KeyDownload<W> {
    /// Starts the file: the opening bracket of a JSON document, the header row of a CSV one.
    pub fn new(mut writer: W, key_type: KeyType, format: Format) -> io::Result<Self> {
        match format {
            Format::Json => match key_type {
                KeyType::String => {}
                KeyType::Hash => writer.write_all(b"{")?,
                _ => writer.write_all(b"[")?,
            },
            Format::Csv => {
                let header: Vec<String> = columns(key_type).iter().map(|name| engine_export::csv_cell(name)).collect();
                writeln!(writer, "{}", header.join(","))?;
            }
        }
        Ok(Self { writer, key_type, format, rows: 0 })
    }

    /// One element. A row with fewer cells than the type has leaves the rest empty.
    pub fn push(&mut self, row: &[String]) -> io::Result<()> {
        let cell = |index: usize| row.get(index).map_or("", String::as_str);
        match self.format {
            Format::Csv => {
                let cells: Vec<String> = (0..columns(self.key_type).len()).map(|index| engine_export::csv_cell(cell(index))).collect();
                writeln!(self.writer, "{}", cells.join(","))?;
            }
            Format::Json => {
                let separator = if self.rows == 0 { "\n  " } else { ",\n  " };
                match self.key_type {
                    KeyType::String => self.writer.write_all(string_value(cell(0)).as_bytes())?,
                    KeyType::Hash => write!(self.writer, "{separator}{}: {}", json_text(cell(0)), json_text(cell(1)))?,
                    KeyType::List => write!(self.writer, "{separator}{}", json_text(cell(1)))?,
                    KeyType::Set => write!(self.writer, "{separator}{}", json_text(cell(0)))?,
                    KeyType::ZSet => write!(self.writer, "{separator}{{\"member\": {}, \"score\": {}}}", json_text(cell(0)), score(cell(1)))?,
                    KeyType::Stream => write!(self.writer, "{separator}{{\"id\": {}, \"fields\": {}}}", json_text(cell(0)), stream_fields(cell(1)))?,
                }
            }
        }
        self.rows += 1;
        Ok(())
    }

    /// Closes the document and flushes it; the number of elements written.
    pub fn finish(mut self) -> io::Result<usize> {
        if self.format == Format::Json {
            match self.key_type {
                KeyType::String => {
                    if self.rows == 0 {
                        self.writer.write_all(b"null")?;
                    }
                    self.writer.write_all(b"\n")?;
                }
                KeyType::Hash => self.writer.write_all(if self.rows == 0 { b"}\n" } else { b"\n}\n" })?,
                _ => self.writer.write_all(if self.rows == 0 { b"]\n" } else { b"\n]\n" })?,
            }
        }
        self.writer.flush()?;
        Ok(self.rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(key_type: KeyType, format: Format, rows: &[&[&str]]) -> String {
        let mut out = Vec::new();
        let mut download = KeyDownload::new(&mut out, key_type, format).unwrap();
        for row in rows {
            download.push(&row.iter().map(|cell| (*cell).to_owned()).collect::<Vec<_>>()).unwrap();
        }
        assert_eq!(download.finish().unwrap(), rows.len());
        String::from_utf8(out).unwrap()
    }

    fn json(key_type: KeyType, rows: &[&[&str]]) -> Value {
        serde_json::from_str(&write(key_type, Format::Json, rows)).unwrap_or_else(|error| panic!("{error}: {}", write(key_type, Format::Json, rows)))
    }

    #[test]
    fn every_type_is_valid_json_of_the_shape_in_the_table() {
        use serde_json::json;
        assert_eq!(json(KeyType::Hash, &[&["name", "Ada"], &["q\"uote", "line\nbreak"]]), json!({"name": "Ada", "q\"uote": "line\nbreak"}));
        assert_eq!(json(KeyType::List, &[&["0", "b"], &["1", "a"]]), json!(["b", "a"]));
        assert_eq!(json(KeyType::Set, &[&["x"], &["y"]]), json!(["x", "y"]));
        assert_eq!(json(KeyType::ZSet, &[&["a", "1.5"], &["b", "2"], &["c", "inf"]]), json!([{"member": "a", "score": 1.5}, {"member": "b", "score": 2.0}, {"member": "c", "score": "inf"}]));
        assert_eq!(
            json(KeyType::Stream, &[&["1-0", r#"{"event":"login","n":"1"}"#], &["2-0", "not json"]]),
            json!([{"id": "1-0", "fields": {"event": "login", "n": "1"}}, {"id": "2-0", "fields": "not json"}])
        );
        // A string: JSON text stays JSON, any other text is a string.
        assert_eq!(json(KeyType::String, &[&[r#"{"a":[1,2]}"#]]), json!({"a": [1, 2]}));
        assert_eq!(json(KeyType::String, &[&["plain \"text\""]]), json!("plain \"text\""));
        assert_eq!(json(KeyType::String, &[&["12"]]), json!("12"), "a number-looking string stays a string");
    }

    #[test]
    fn an_empty_key_is_an_empty_document() {
        use serde_json::json;
        assert_eq!(json(KeyType::Hash, &[]), json!({}));
        assert_eq!(json(KeyType::List, &[]), json!([]));
        assert_eq!(json(KeyType::String, &[]), Value::Null);
    }

    #[test]
    fn csv_has_the_columns_of_the_type_and_quotes_what_it_must() {
        assert_eq!(write(KeyType::Hash, Format::Csv, &[&["a,b", "say \"hi\""], &["n", "two\nlines"]]), "field,value\n\"a,b\",\"say \"\"hi\"\"\"\nn,\"two\nlines\"\n");
        assert_eq!(write(KeyType::ZSet, Format::Csv, &[&["m", "1.5"]]), "member,score\nm,1.5\n");
        assert_eq!(write(KeyType::List, Format::Csv, &[&["0", "x"]]), "index,value\n0,x\n");
        assert_eq!(write(KeyType::Set, Format::Csv, &[]), "member\n");
        assert_eq!(write(KeyType::Stream, Format::Csv, &[&["1-0", r#"{"a":"b"}"#]]), "id,fields\n1-0,\"{\"\"a\"\":\"\"b\"\"}\"\n");
        assert_eq!(write(KeyType::String, Format::Csv, &[&["v"]]), "value\nv\n");
    }

    #[test]
    fn a_short_row_leaves_the_rest_empty_and_extensions_are_the_formats() {
        assert_eq!(write(KeyType::Hash, Format::Csv, &[&["only"]]), "field,value\nonly,\n");
        assert_eq!((Format::Json.extension(), Format::Csv.extension()), ("json", "csv"));
        assert_eq!(columns(KeyType::Stream), ["id", "fields"]);
    }
}
