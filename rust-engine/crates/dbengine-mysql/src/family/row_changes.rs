//! Query kind `sql_row_changes`: the row changes of one table read back from the server's binary log, each with the
//! statement that undoes it. Nothing is written: the statements are text for the user to look at and run.
//!
//! Payload: `table`, and `since` / `until` (Unix seconds) or `last` (seconds before the server's now), all optional. `QueryRequest.database` is the table's database and
//! `limit` the most changes returned; the newest are kept, oldest first, and the page is `truncated` when older ones were
//! left out.
//!
//! | column        | value                                                                                       |
//! |---------------|---------------------------------------------------------------------------------------------|
//! | `time`        | Unix seconds                                                                                |
//! | `kind`        | `insert`, `update`, `delete`, `truncate`, `ddl`, `statement` (logged without its rows)      |
//! | `transaction` | `file:position` where its transaction starts                                                |
//! | `before`      | JSON object of the row before (update, delete)                                              |
//! | `after`       | JSON object of the row after (insert, update)                                               |
//! | `changed`     | JSON array of the columns an update changed                                                 |
//! | `statement`   | the SQL text, when the log holds it                                                         |
//! | `undo`        | the statement that undoes the change                                                        |
//! | `blocked`     | why there is no `undo`: see [`Blocked`]                                                     |
//!
//! The log is read as `mysqlbinlog --read-from-remote-server` does it: over a connection of its own, with server id 0, which no
//! replica can have, so a real replica is never disconnected. It needs `REPLICATION SLAVE` and `REPLICATION CLIENT`.
//!
//! The log holds values without column names, so they are paired with the table as it is now. A change made before the
//! table's columns were altered is therefore never given an `undo`.
//!
//! An `undo` touches one row: it names the primary key, and what the change stored, so a row somebody changed since is left
//! alone (no row matches). Without a primary key it names every column.

use super::conn::{cancelled, describe_error, Area, CONNECT_TIMEOUT};
use super::sql::{push_ident, push_qualified};
use super::MyConnection;
use arrow::datatypes::{DataType, Field, Schema};
use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use futures_core::Stream;
use mysql_async::binlog::events::{Event, EventData, RowsEventData, TableMapEvent};
use mysql_async::binlog::jsonb::{JsonContainer, JsonDom, JsonNumber, JsonScalar};
use mysql_async::binlog::row::BinlogRow;
use mysql_async::binlog::value::BinlogValue;
use mysql_async::consts::ColumnType;
use mysql_async::prelude::Queryable;
use mysql_async::{BinlogStream, BinlogStreamRequest, Conn, Value};
use serde_json::Value as Json;
use std::collections::VecDeque;
use std::fmt::Write;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

pub(super) const KIND: &str = "sql_row_changes";
const DEFAULT_CHANGES: u64 = 1_000;
const MAX_CHANGES: u64 = 10_000;
/// The most text the kept changes hold together; older ones make room.
const MAX_WEIGHT: usize = 64 * 1024 * 1024;
/// The longest value shown whole (the `undo` always holds the whole value).
const MAX_SHOWN: usize = 2_000;
/// The longest value a statement compares with: a longer one is left out of the `WHERE`.
const MAX_COMPARED: usize = 1_024;
/// How often a silent log is left to look for a cancel, and how long it may stay silent.
const CANCEL_POLL: Duration = Duration::from_millis(200);
const SILENCE: Duration = Duration::from_secs(60);
/// MariaDB's compressed row events (`log_bin_compress`), which the client does not decode.
const COMPRESSED_ROWS: std::ops::RangeInclusive<u8> = 166..=171;

/// Why a change has no `undo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Blocked {
    /// The table's columns were altered after the change.
    Altered,
    /// The log holds the statement, not the rows (`binlog_format` is not `ROW`).
    Statement,
    /// The log does not hold every value (`binlog_row_image` is not `FULL`).
    Image,
    /// A value of a type that cannot be written back exactly.
    Type,
    /// No primary key, and the columns do not tell the row apart.
    Key,
    /// `TRUNCATE` and `DROP`: the rows they removed are not in the log.
    Removed,
    /// A compressed row event.
    Compressed,
    /// An `ALTER` and the like: not a change of rows.
    Ddl,
}

impl Blocked {
    fn as_str(self) -> &'static str {
        match self {
            Self::Altered => "altered",
            Self::Statement => "statement",
            Self::Image => "image",
            Self::Type => "type",
            Self::Key => "key",
            Self::Removed => "removed",
            Self::Compressed => "compressed",
            Self::Ddl => "ddl",
        }
    }
}

/// A column of the table as it is now.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct TableColumn {
    pub name: String,
    /// `DATA_TYPE`, lowercase.
    pub data_type: String,
    pub unsigned: bool,
    pub charset: Option<String>,
    pub primary: bool,
    /// A generated column: read, never written.
    pub generated: bool,
    pub auto_increment: bool,
    /// `BINARY(n)`: the log drops the trailing zero bytes.
    pub width: usize,
    /// The labels of an ENUM or SET.
    pub labels: Vec<String>,
}

/// The labels of `enum('a','b''c')`.
fn labels(column_type: &str) -> Vec<String> {
    let Some(inner) = column_type.find('(').and_then(|open| column_type.get(open + 1..column_type.rfind(')')?)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\'' {
            continue;
        }
        let mut label = String::new();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() != Some(&'\'') {
                    break;
                }
                chars.next();
            }
            label.push(ch);
        }
        out.push(label);
    }
    out
}

/// How far a `WHERE` can rely on a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compare {
    Exact,
    /// Only when nothing else tells the row apart: a time the session's zone may read twice.
    Weak,
    Never,
}

/// One value of a row: as shown, and as SQL when it can be written back exactly.
#[derive(Debug, Clone, PartialEq)]
struct Cell {
    shown: Json,
    sql: Option<String>,
    compare: Compare,
    /// Text, as the bytes it is stored as: what tells `a` from `A` in a table without a key.
    bytes: Option<Vec<u8>>,
}

impl Cell {
    fn new(shown: impl Into<Json>, sql: impl Into<String>) -> Self {
        Self { shown: shown.into(), sql: Some(sql.into()), compare: Compare::Exact, bytes: None }
    }

    fn unknown(shown: impl Into<Json>) -> Self {
        Self { shown: shown.into(), sql: None, compare: Compare::Never, bytes: None }
    }

    fn compare(mut self, compare: Compare) -> Self {
        self.compare = compare;
        self
    }

    fn is_null(&self) -> bool {
        self.shown.is_null() && self.sql.as_deref() == Some("NULL")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
        let _ = write!(out, "{byte:02X}");
        out
    })
}

fn shortened(text: &str) -> String {
    match text.char_indices().nth(MAX_SHOWN) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// `text` as a literal that reads the same whether backslashes escape or not: text with one, or with a control
/// character, is written as its bytes.
fn text_literal(text: &str) -> String {
    if text.chars().any(|ch| ch == '\\' || (ch.is_control() && !matches!(ch, '\n' | '\t'))) {
        format!("_utf8mb4 x'{}'", hex(text.as_bytes()))
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

/// MySQL's `latin1`: Windows-1252, its five unassigned bytes as they are.
fn latin1(bytes: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜',
        '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
    ];
    bytes.iter().map(|&byte| if (0x80..0xA0).contains(&byte) { HIGH[usize::from(byte - 0x80)] } else { char::from(byte) }).collect()
}

/// Text stored in `charset`.
fn text_cell(bytes: Vec<u8>, charset: Option<&str>) -> Cell {
    let charset = charset.unwrap_or("utf8mb4");
    let wide = charset.starts_with("ucs2") || charset.starts_with("utf16") || charset.starts_with("utf32");
    let unicode = matches!(charset, "utf8" | "utf8mb3" | "utf8mb4" | "ascii") || (!wide && bytes.is_ascii());
    let text = unicode.then(|| std::str::from_utf8(&bytes).ok()).flatten();
    let compare = if bytes.len() > MAX_COMPARED { Compare::Never } else { Compare::Exact };
    let mut cell = match text {
        Some(text) => Cell::new(shortened(text), text_literal(text)),
        None => {
            let shown = if charset == "latin1" { shortened(&latin1(&bytes)) } else { format!("0x{}", shortened(&hex(&bytes))) };
            Cell::new(shown, format!("_{charset} x'{}'", hex(&bytes)))
        }
    }
    .compare(compare);
    cell.bytes = Some(bytes);
    cell
}

fn bytes_cell(bytes: &[u8]) -> Cell {
    let compare = if bytes.len() > MAX_COMPARED { Compare::Never } else { Compare::Exact };
    Cell::new(shortened(&format!("0x{}", hex(bytes))), format!("x'{}'", hex(bytes))).compare(compare)
}

/// Whether a JSON document prints as text that reads back as the same document: a DECIMAL or a date inside one becomes a
/// string.
fn plain_json(dom: &JsonDom) -> bool {
    match dom {
        JsonDom::Container(JsonContainer::Array(items)) => items.iter().all(plain_json),
        JsonDom::Container(JsonContainer::Object(fields)) => fields.values().all(plain_json),
        JsonDom::Scalar(JsonScalar::DateTime(_) | JsonScalar::Opaque(_) | JsonScalar::Number(JsonNumber::Decimal(_))) => false,
        JsonDom::Scalar(_) => true,
    }
}

/// `seconds` since 1970 as a UTC date and time.
fn utc(seconds: i64) -> String {
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{:02} {:02}:{:02}:{:02}",
        doy - (153 * mp + 2) / 5 + 1,
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// A TIMESTAMP, logged as `seconds[.fraction]` since 1970. `FROM_UNIXTIME` gives the instant whatever the session's zone.
fn timestamp_cell(text: &str) -> Cell {
    let (seconds, fraction) = text.split_once('.').map_or((text, ""), |(seconds, fraction)| (seconds, fraction.trim_end_matches('0')));
    let Ok(at) = seconds.parse::<i64>() else {
        return Cell::unknown(text);
    };
    // An unsigned number to the server; the client reads what is past January 2038 as negative.
    let at = if at < 0 { at + (1 << 32) } else { at };
    if at == 0 && fraction.is_empty() {
        return Cell::new("0000-00-00 00:00:00", "'0000-00-00 00:00:00'");
    }
    let dot = if fraction.is_empty() { "" } else { "." };
    Cell::new(format!("{}{dot}{fraction} UTC", utc(at)), format!("FROM_UNIXTIME({at}{dot}{fraction})")).compare(Compare::Weak)
}

fn fraction(micros: u32) -> String {
    if micros == 0 {
        String::new()
    } else {
        format!(".{micros:06}").trim_end_matches('0').to_owned()
    }
}

/// An integer as the column reads it: without the sign in the log's table map (MariaDB), an unsigned value arrives
/// negative.
fn integer(value: i64, bits: u32, unsigned: bool) -> String {
    if unsigned && value < 0 {
        let mask = if bits == 64 { u64::MAX } else { (1 << bits) - 1 };
        ((value as u64) & mask).to_string()
    } else if !unsigned && bits == 24 && value >= 1 << 23 {
        // The client does not extend the sign of a MEDIUMINT.
        (value - (1 << 24)).to_string()
    } else {
        value.to_string()
    }
}

/// A TIME as text. The client decodes a negative `TIME(1)` or `TIME(2)` with a fraction as `value + 10000 * 2^32` (an
/// unsigned underflow), which its microseconds give away: they are past a million.
fn time_text(negative: bool, hours: u32, minutes: u8, seconds: u8, micros: u32) -> String {
    let (mut negative, mut hours, mut minutes, mut seconds, mut micros) = (negative, hours, u32::from(minutes), u32::from(seconds), micros);
    if micros > 999_999 {
        let packed = (i64::from(hours << 12 | minutes << 6 | seconds) << 24) + i64::from(micros) - (10_000_i64 << 32);
        let size = packed.unsigned_abs();
        negative = packed < 0;
        micros = (size & 0xFF_FFFF) as u32;
        let whole = (size >> 24) as u32;
        (hours, minutes, seconds) = (whole >> 12, whole >> 6 & 63, whole & 63);
    }
    format!("{}{hours:02}:{minutes:02}:{seconds:02}{}", if negative { "-" } else { "" }, fraction(micros))
}

fn number(text: String) -> Cell {
    #[allow(clippy::cmp_owned)] // the text it prints, not a JSON string of that text
    let shown = serde_json::from_str::<Json>(&text).ok().filter(|value| value.to_string() == text).unwrap_or_else(|| Json::String(text.clone()));
    Cell::new(shown, text)
}

/// A logged value as `column` holds it.
fn cell(value: BinlogValue<'static>, raw: Option<ColumnType>, column: &TableColumn) -> Cell {
    use ColumnType::*;
    let value = match value {
        BinlogValue::Value(value) => value,
        BinlogValue::Jsonb(value) => {
            let Ok(dom) = value.parse() else {
                return Cell::unknown("?");
            };
            let plain = plain_json(&dom);
            let text = Json::from(dom).to_string();
            let shown = shortened(&text);
            return if plain { Cell::new(shown, text_literal(&text)).compare(Compare::Never) } else { Cell::unknown(shown) };
        }
        BinlogValue::JsonDiff(_) => return Cell::unknown("?"),
    };
    let kind = column.data_type.as_str();
    match value {
        Value::NULL => Cell::new(Json::Null, "NULL"),
        Value::Int(value) if kind == "timestamp" => timestamp_cell(&value.to_string()),
        Value::Int(value) if kind == "enum" => match usize::try_from(value).ok().and_then(|at| column.labels.get(at.checked_sub(1)?)) {
            Some(label) => Cell::new(label.clone(), text_literal(label)),
            None => Cell::unknown(value.to_string()),
        },
        Value::Int(value) => {
            let bits = match raw {
                Some(MYSQL_TYPE_TINY) => 8,
                Some(MYSQL_TYPE_SHORT) => 16,
                Some(MYSQL_TYPE_INT24) => 24,
                Some(MYSQL_TYPE_LONG) => 32,
                _ => 64,
            };
            number(integer(value, bits, column.unsigned))
        }
        Value::UInt(value) => number(value.to_string()),
        // The shortest text that reads back as the same number; a FLOAT is never compared (the server compares it as a double).
        Value::Float(value) if value.is_finite() => number(format!("{value:?}")).compare(Compare::Never),
        Value::Double(value) if value.is_finite() => number(format!("{value:?}")),
        Value::Float(_) | Value::Double(_) => Cell::unknown("?"),
        Value::Date(year, month, day, hour, minute, second, micros) => {
            let mut text = format!("{year:04}-{month:02}-{day:02}");
            if kind != "date" {
                let _ = write!(text, " {hour:02}:{minute:02}:{second:02}{}", fraction(micros));
            }
            let sql = format!("'{text}'");
            Cell::new(text, sql)
        }
        Value::Time(negative, days, hours, minutes, seconds, micros) => {
            let text = time_text(negative, days * 24 + u32::from(hours), minutes, seconds, micros);
            let sql = format!("'{text}'");
            Cell::new(text, sql)
        }
        Value::Bytes(mut bytes) => match kind {
            "timestamp" => timestamp_cell(&String::from_utf8_lossy(&bytes)),
            // Year 0 is logged as 0, which the client reads as 1900 (no YEAR holds it).
            "year" => match String::from_utf8_lossy(&bytes).as_ref() {
                "1900" => Cell::new("0000", "0"),
                year => number(year.to_owned()),
            },
            "decimal" => match String::from_utf8(bytes) {
                Ok(text) => {
                    let mut cell = number(text.clone());
                    cell.shown = Json::String(text);
                    cell
                }
                Err(_) => Cell::unknown("?"),
            },
            "bit" if bytes.len() <= 8 => number(bytes.iter().fold(0_u64, |value, byte| value << 8 | u64::from(*byte)).to_string()),
            "set" if bytes.len() <= 8 => {
                let bits = bytes.iter().rev().fold(0_u64, |value, byte| value << 8 | u64::from(*byte));
                if column.labels.len() < 64 && bits >> column.labels.len() != 0 {
                    return Cell::unknown(bits.to_string());
                }
                let chosen: Vec<&str> =
                    column.labels.iter().enumerate().filter(|(at, _)| bits >> at & 1 == 1).map(|(_, label)| label.as_str()).collect();
                let text = chosen.join(",");
                let sql = text_literal(&text);
                Cell::new(text, sql)
            }
            "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" => text_cell(bytes, column.charset.as_deref()),
            "binary" => {
                bytes.resize(bytes.len().max(column.width), 0);
                bytes_cell(&bytes)
            }
            "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => bytes_cell(&bytes),
            // The stored form (SRID and WKB), which the server takes back as it is.
            "geometry" | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring" | "multipolygon" | "geometrycollection"
            | "geomcollection" => bytes_cell(&bytes).compare(Compare::Never),
            _ => Cell::unknown(shortened(&format!("0x{}", hex(&bytes)))),
        },
    }
}

/// Whether a column logged as `raw` can be the table's `data_type` of now.
fn fits(raw: ColumnType, data_type: &str) -> bool {
    use ColumnType::*;
    let spatial = |name: &str| name.starts_with("geom") || name.starts_with("multi") || matches!(name, "point" | "linestring" | "polygon");
    match raw {
        MYSQL_TYPE_TINY => data_type == "tinyint",
        MYSQL_TYPE_SHORT => data_type == "smallint",
        MYSQL_TYPE_INT24 => data_type == "mediumint",
        MYSQL_TYPE_LONG => data_type == "int",
        MYSQL_TYPE_LONGLONG => data_type == "bigint",
        MYSQL_TYPE_FLOAT => data_type == "float",
        MYSQL_TYPE_DOUBLE => data_type == "double",
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => data_type == "decimal",
        MYSQL_TYPE_YEAR => data_type == "year",
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => data_type == "date",
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => data_type == "time",
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => data_type == "datetime",
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => data_type == "timestamp",
        MYSQL_TYPE_BIT => data_type == "bit",
        MYSQL_TYPE_ENUM => data_type == "enum",
        MYSQL_TYPE_SET => data_type == "set",
        MYSQL_TYPE_JSON => data_type == "json",
        MYSQL_TYPE_GEOMETRY => spatial(data_type),
        MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => matches!(data_type, "varchar" | "varbinary"),
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
            data_type.ends_with("text") || data_type.ends_with("blob")
        }
        // MariaDB logs its UUID and INET types as fixed strings: shown, not written back.
        MYSQL_TYPE_STRING => !matches!(data_type, "varchar" | "varbinary" | "enum" | "set"),
        _ => true,
    }
}

type Image = Vec<Option<Cell>>;

/// ` = value`, or ` IS NULL`.
fn push_equals(out: &mut String, column: &str, cell: &Cell, sql: &str) {
    push_ident(out, column);
    if cell.is_null() {
        out.push_str(" IS NULL");
    } else {
        let _ = write!(out, " = {sql}");
    }
}

/// The `WHERE` that finds the row as `image` has it: its primary key, then the values in `also`. Without a primary key,
/// every column, and text by its bytes (`a` is not `A`).
fn push_where(out: &mut String, columns: &[TableColumn], image: &Image, also: impl Fn(usize) -> bool) -> Result<(), Blocked> {
    let keyed = columns.iter().any(|column| column.primary);
    let mut first = true;
    let mut push = |out: &mut String, text: String| {
        out.push_str(if std::mem::take(&mut first) { " WHERE " } else { " AND " });
        out.push_str(&text);
    };
    for column in columns.iter().zip(image).filter(|(column, _)| column.primary) {
        let (column, cell) = column;
        let cell = cell.as_ref().ok_or(Blocked::Image)?;
        let sql = cell.sql.as_deref().filter(|_| cell.compare != Compare::Never).ok_or(Blocked::Key)?;
        let mut text = String::new();
        push_equals(&mut text, &column.name, cell, sql);
        push(out, text);
    }
    for (at, (column, cell)) in columns.iter().zip(image).enumerate() {
        if column.primary || (keyed && !also(at)) {
            continue;
        }
        let mut text = String::new();
        if keyed {
            let Some(cell) = cell.as_ref().filter(|cell| cell.compare == Compare::Exact) else { continue };
            let Some(sql) = cell.sql.as_deref() else { continue };
            push_equals(&mut text, &column.name, cell, sql);
        } else {
            let cell = cell.as_ref().ok_or(Blocked::Image)?;
            let sql = cell.sql.as_deref().filter(|_| cell.compare != Compare::Never).ok_or(Blocked::Key)?;
            match &cell.bytes {
                Some(bytes) => {
                    text.push_str("CAST(");
                    push_ident(&mut text, &column.name);
                    let _ = write!(text, " AS BINARY) = x'{}'", hex(bytes));
                }
                None => push_equals(&mut text, &column.name, cell, sql),
            }
        }
        push(out, text);
    }
    out.push_str(" LIMIT 1");
    Ok(())
}

/// The table the changes are of.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Table {
    pub database: String,
    pub name: String,
    pub columns: Vec<TableColumn>,
    /// `lower_case_table_names`: the names are compared without their case.
    pub folds: bool,
}

/// What a change did to one row.
#[derive(Debug, Clone, PartialEq)]
enum Change {
    Insert(Image),
    Update(Image, Image),
    Delete(Image),
}

/// The columns an update changed: those of `after` whose value is not the one of `before`.
fn changed(before: &Image, after: &Image) -> Vec<usize> {
    before
        .iter()
        .zip(after)
        .enumerate()
        .filter(|(_, (before, after))| after.is_some() && before.as_ref().map(|cell| (&cell.sql, &cell.shown)) != after.as_ref().map(|cell| (&cell.sql, &cell.shown)))
        .map(|(at, _)| at)
        .collect()
}

/// The statement that undoes `change`.
fn undo(table: &Table, columns: &[TableColumn], change: &Change) -> Result<String, Blocked> {
    let mut out = String::new();
    match change {
        Change::Insert(after) => {
            out.push_str("DELETE FROM ");
            push_qualified(&mut out, Some(&table.database), &table.name);
            push_where(&mut out, columns, after, |_| true)?;
        }
        Change::Delete(before) => {
            out.push_str("INSERT INTO ");
            push_qualified(&mut out, Some(&table.database), &table.name);
            let mut values = String::new();
            out.push_str(" (");
            for (column, cell) in columns.iter().zip(before).filter(|(column, _)| !column.generated) {
                let sql = cell.as_ref().ok_or(Blocked::Image)?.sql.as_deref().ok_or(Blocked::Type)?;
                // The server would number the row anew.
                if column.auto_increment && sql == "0" {
                    return Err(Blocked::Type);
                }
                if !values.is_empty() {
                    out.push_str(", ");
                    values.push_str(", ");
                }
                push_ident(&mut out, &column.name);
                values.push_str(sql);
            }
            let _ = write!(out, ") VALUES ({values})");
        }
        Change::Update(before, after) => {
            let changed = changed(before, after);
            out.push_str("UPDATE ");
            push_qualified(&mut out, Some(&table.database), &table.name);
            let mut set = false;
            for &at in &changed {
                if columns[at].generated {
                    continue;
                }
                let sql = before[at].as_ref().ok_or(Blocked::Image)?.sql.as_deref().ok_or(Blocked::Type)?;
                out.push_str(if std::mem::replace(&mut set, true) { ", " } else { " SET " });
                push_ident(&mut out, &columns[at].name);
                let _ = write!(out, " = {sql}");
            }
            if !set {
                return Err(Blocked::Image);
            }
            // What the log leaves out of the row after (a minimal image) is as it was before.
            let now: Image = after.iter().zip(before).map(|(after, before)| after.clone().or_else(|| before.clone())).collect();
            push_where(&mut out, columns, &now, |at| changed.contains(&at))?;
        }
    }
    Ok(out)
}

/// The row as a JSON object: the primary key first, then the other columns, each in the table's order (a `Map` would sort
/// them by name). A reader names the row by its first column.
fn shown(columns: &[TableColumn], image: &Image) -> String {
    let (keys, others): (Vec<_>, Vec<_>) = columns.iter().zip(image).partition(|(column, _)| column.primary);
    let fields: Vec<String> =
        keys.into_iter().chain(others).filter_map(|(column, cell)| Some(format!("{}:{}", Json::from(column.name.as_str()), cell.as_ref()?.shown))).collect();
    format!("{{{}}}", fields.join(","))
}

/// One row of the answer.
#[derive(Debug, Clone, Default, PartialEq)]
struct Entry {
    time: i64,
    kind: &'static str,
    transaction: String,
    before: Option<String>,
    after: Option<String>,
    changed: Option<String>,
    statement: Option<String>,
    undo: Option<String>,
    blocked: Option<&'static str>,
}

impl Entry {
    fn weight(&self) -> usize {
        [&self.before, &self.after, &self.changed, &self.statement, &self.undo].into_iter().flatten().map(String::len).sum::<usize>() + 128
    }
}

/// The first word of `sql` past its comments, and the rest.
fn first_word(sql: &str) -> (String, &str) {
    let mut rest = sql.trim_start();
    loop {
        let after = if let Some(comment) = rest.strip_prefix("/*") {
            // A versioned comment holds code.
            if comment.starts_with('!') || comment.starts_with("M!") {
                rest = comment.trim_start_matches(['M', '!']).trim_start_matches(|ch: char| ch.is_ascii_digit()).trim_start();
                continue;
            }
            comment.find("*/").map(|end| &comment[end + 2..])
        } else if rest.starts_with("--") || rest.starts_with('#') {
            rest.find('\n').map(|end| &rest[end + 1..])
        } else {
            break;
        };
        match after {
            Some(after) => rest = after.trim_start(),
            None => return (String::new(), ""),
        }
    }
    let end = rest.find(|ch: char| !ch.is_ascii_alphabetic()).unwrap_or(rest.len());
    (rest[..end].to_ascii_uppercase(), &rest[end..])
}

/// Whether `sql` names `table` as a word of its own.
fn names(sql: &str, table: &str) -> bool {
    let (sql, table) = (sql.to_lowercase(), table.to_lowercase());
    let word = |ch: Option<char>| ch.is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$');
    !table.is_empty()
        && sql.match_indices(&table).any(|(at, found)| !word(sql[..at].chars().next_back()) && !word(sql[at + found.len()..].chars().next()))
}

/// Whether an `ALTER TABLE` leaves the columns as they are: it only adds, drops or renames indexes and constraints.
fn keeps_columns(rest: &str) -> bool {
    let words: Vec<String> =
        rest.split(|ch: char| !(ch.is_alphanumeric() || ch == '_')).filter(|word| !word.is_empty()).map(str::to_ascii_uppercase).collect();
    !words.iter().any(|word| matches!(word.as_str(), "COLUMN" | "CHANGE" | "MODIFY" | "CONVERT" | "AFTER" | "FIRST"))
        && words.windows(2).filter(|pair| matches!(pair[0].as_str(), "ADD" | "DROP" | "RENAME")).all(|pair| {
            matches!(
                pair[1].as_str(),
                "INDEX" | "KEY" | "UNIQUE" | "FULLTEXT" | "SPATIAL" | "CONSTRAINT" | "PRIMARY" | "FOREIGN" | "CHECK" | "PARTITION"
            )
        })
}

/// What a statement in the log is to the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Logged {
    /// `BEGIN`, or a statement that is not about the table.
    Begin,
    Other,
    Rows,
    Removed,
    /// Its columns may be others now.
    Altered,
    Ddl,
}

fn logged(sql: &str, table: &str) -> Logged {
    let (word, rest) = first_word(sql);
    if word == "BEGIN" {
        return Logged::Begin;
    }
    if !names(sql, table) {
        return Logged::Other;
    }
    match word.as_str() {
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH" | "LOAD" | "CALL" => Logged::Rows,
        "TRUNCATE" => Logged::Removed,
        // The table of now is not the one dropped.
        "DROP" | "CREATE" | "RENAME" => {
            let (object, _) = first_word(rest);
            match object.as_str() {
                "INDEX" | "UNIQUE" | "FULLTEXT" | "SPATIAL" | "TRIGGER" | "VIEW" | "PROCEDURE" | "FUNCTION" | "EVENT" | "DEFINER" => Logged::Ddl,
                _ => Logged::Altered,
            }
        }
        "ALTER" if keeps_columns(rest) => Logged::Ddl,
        "ALTER" => Logged::Altered,
        _ => Logged::Other,
    }
}

/// The changes found so far, the newest last.
struct Found {
    table: Table,
    since: i64,
    limit: usize,
    kept: VecDeque<Entry>,
    weight: usize,
    truncated: bool,
    file: String,
    /// The server's log files when the reading began.
    files: Vec<String>,
    transaction: String,
    /// The text of the statement the next row events belong to (`binlog_rows_query_log_events`).
    text: Option<String>,
}

impl Found {
    fn new(table: Table, since: i64, limit: usize) -> Self {
        Self {
            table,
            since,
            limit,
            kept: VecDeque::new(),
            weight: 0,
            truncated: false,
            file: String::new(),
            files: Vec::new(),
            transaction: String::new(),
            text: None,
        }
    }

    fn is_table(&self, database: &str, name: &str) -> bool {
        if self.table.folds {
            database.eq_ignore_ascii_case(&self.table.database) && name.eq_ignore_ascii_case(&self.table.name)
        } else {
            database == self.table.database && name == self.table.name
        }
    }

    fn push(&mut self, entry: Entry) {
        if entry.time < self.since {
            return;
        }
        self.weight += entry.weight();
        self.kept.push_back(entry);
        while self.kept.len() > self.limit || (self.weight > MAX_WEIGHT && self.kept.len() > 1) {
            if let Some(dropped) = self.kept.pop_front() {
                self.weight -= dropped.weight();
                self.truncated = true;
            }
        }
    }

    /// The columns are others from here on: what came before cannot be told by the table of now.
    fn altered(&mut self) {
        for entry in &mut self.kept {
            if entry.undo.take().is_some() {
                entry.blocked = Some(Blocked::Altered.as_str());
            }
        }
    }

    fn statement(&mut self, time: i64, start: u64, sql: &str) {
        let what = logged(sql, &self.table.name);
        let (kind, blocked) = match what {
            Logged::Begin => {
                self.transaction = format!("{}:{start}", self.file);
                self.text = None;
                return;
            }
            Logged::Other => return,
            Logged::Rows => ("statement", Blocked::Statement),
            Logged::Removed => ("truncate", Blocked::Removed),
            Logged::Altered | Logged::Ddl => ("ddl", Blocked::Ddl),
        };
        if what == Logged::Altered {
            self.altered();
        }
        // A DDL statement commits by itself.
        let transaction = if matches!(what, Logged::Rows) { self.transaction.clone() } else { format!("{}:{start}", self.file) };
        self.push(Entry {
            time,
            kind,
            transaction,
            statement: Some(shortened(sql)),
            blocked: Some(blocked.as_str()),
            ..Entry::default()
        });
    }

    /// The columns of now, when the logged ones can be the same.
    fn logged_columns(&self, map: &TableMapEvent<'_>) -> Option<Vec<TableColumn>> {
        let columns = &self.table.columns;
        (map.columns_count() == columns.len() as u64
            && columns.iter().enumerate().all(|(at, column)| match map.get_column_type(at) {
                Ok(Some(raw)) => fits(raw, &column.data_type),
                // A type the client does not know: its value is not read, the row's other values may be.
                _ => true,
            }))
        .then(|| columns.clone())
    }

    fn image(&self, row: Option<BinlogRow>, map: &TableMapEvent<'_>, columns: &[TableColumn], present: &[bool]) -> Image {
        let Some(row) = row else {
            return vec![None; columns.len()];
        };
        let mut values = row.unwrap().into_iter();
        columns
            .iter()
            .enumerate()
            .map(|(at, column)| {
                present.get(at).copied().unwrap_or(false).then(|| values.next()).flatten().map(|value| cell(value, map.get_column_type(at).ok().flatten(), column))
            })
            .collect()
    }

    fn blocked(&mut self, time: i64, kind: &'static str, blocked: Blocked) {
        let entry = Entry {
            time,
            kind,
            transaction: self.transaction.clone(),
            statement: self.text.clone(),
            blocked: Some(blocked.as_str()),
            ..Entry::default()
        };
        self.push(entry);
    }

    fn rows(&mut self, time: i64, rows: &RowsEventData<'_>, map: &TableMapEvent<'_>) {
        if time < self.since {
            return;
        }
        let kind = match rows {
            RowsEventData::WriteRowsEventV1(_) | RowsEventData::WriteRowsEvent(_) => "insert",
            RowsEventData::DeleteRowsEventV1(_) | RowsEventData::DeleteRowsEvent(_) => "delete",
            _ => "update",
        };
        let Some(columns) = self.logged_columns(map) else {
            self.blocked(time, kind, Blocked::Altered);
            return;
        };
        // Which columns the log has a value of.
        let before_bits: Vec<bool> = rows.columns_before_image().into_iter().flatten().map(|bit| *bit).collect();
        let after_bits: Vec<bool> = rows.columns_after_image().into_iter().flatten().map(|bit| *bit).collect();
        for row in rows.rows(map) {
            let Ok((before, after)) = row else {
                self.blocked(time, kind, Blocked::Type);
                return;
            };
            let before = self.image(before, map, &columns, &before_bits);
            let after = self.image(after, map, &columns, &after_bits);
            let change = match kind {
                "insert" => Change::Insert(after),
                "delete" => Change::Delete(before),
                _ => Change::Update(before, after),
            };
            let (undo, blocked) = match undo(&self.table, &columns, &change) {
                Ok(sql) => (Some(sql), None),
                Err(blocked) => (None, Some(blocked.as_str())),
            };
            let (before, after, changed) = match &change {
                Change::Insert(after) => (None, Some(shown(&columns, after)), None),
                Change::Delete(before) => (Some(shown(&columns, before)), None, None),
                Change::Update(before, after) => {
                    let names: Vec<&str> = changed(before, after).into_iter().map(|at| columns[at].name.as_str()).collect();
                    (Some(shown(&columns, before)), Some(shown(&columns, after)), Some(Json::from(names).to_string()))
                }
            };
            self.push(Entry {
                time,
                kind,
                transaction: self.transaction.clone(),
                before,
                after,
                changed,
                statement: self.text.clone(),
                undo,
                blocked,
            });
        }
    }
}

struct Job<'a> {
    table: &'a str,
    since: i64,
    last: Option<i64>,
    until: i64,
    limit: usize,
}

fn failed(error: &mysql_async::Error) -> BackendError {
    if let mysql_async::Error::Server(server) = error {
        // ER_SPECIFIC_ACCESS_DENIED_ERROR, ER_ACCESS_DENIED_ERROR
        if matches!(server.code, 1227 | 1045) {
            return BackendError::with_code(
                "row_changes.denied",
                format!("the binary log needs the REPLICATION SLAVE and REPLICATION CLIENT privileges: {}", server.message),
            );
        }
        // ER_NO_BINARY_LOGGING
        if server.code == 1381 {
            return no_log();
        }
    }
    BackendError::with_code("query.failed", describe_error(error))
}

fn no_log() -> BackendError {
    BackendError::with_code("row_changes.no_log", "the server does not write a binary log (log_bin is OFF)")
}

async fn read_table(conn: &mut Conn, database: Option<&str>, name: &str) -> Result<Table, BackendError> {
    type Row = (String, String, String, String, String, Option<String>, String, String, Option<u64>, i64);
    let rows: Vec<Row> = conn
        .exec(
            "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, LOWER(DATA_TYPE), COLUMN_TYPE, CHARACTER_SET_NAME, COLUMN_KEY, \
                    UPPER(EXTRA), CHARACTER_OCTET_LENGTH, @@lower_case_table_names \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
            (database.unwrap_or_default(), name),
        )
        .await
        .map_err(|error| failed(&error))?;
    let folds = rows.first().is_some_and(|row| row.9 != 0);
    let rows: Vec<Row> = rows.into_iter().filter(|row| folds || (Some(row.0.as_str()) == database && row.1 == name)).collect();
    let Some((schema, table)) = rows.first().map(|row| (row.0.clone(), row.1.clone())) else {
        return Err(BackendError::with_code("query.bad_request", format!("there is no table {name}")));
    };
    Ok(Table {
        database: schema,
        name: table,
        folds,
        columns: rows
            .into_iter()
            .map(|(_, _, name, data_type, column_type, charset, key, extra, width, _)| {
                // Not `DEFAULT_GENERATED`, a default that is an expression.
                let generated = extra.contains("VIRTUAL GENERATED") || extra.contains("STORED GENERATED");
                TableColumn {
                    unsigned: column_type.to_ascii_lowercase().contains("unsigned"),
                    labels: if matches!(data_type.as_str(), "enum" | "set") { labels(&column_type) } else { Vec::new() },
                    name,
                    data_type,
                    charset,
                    primary: key == "PRI",
                    generated,
                    auto_increment: extra.contains("AUTO_INCREMENT"),
                    width: width.and_then(|width| usize::try_from(width).ok()).unwrap_or(0),
                }
            })
            .collect(),
    })
}

/// Opens the log at the start of `file`; the server ends the stream at the end of its newest file.
async fn open_log(connection: &MyConnection, file: &str) -> Result<BinlogStream, BackendError> {
    let open = async {
        let conn = connection.open_like_session().await?;
        conn.get_binlog_stream(BinlogStreamRequest::new(0).with_non_blocking().with_filename(file.as_bytes()).with_pos(4)).await
    };
    tokio::time::timeout(CONNECT_TIMEOUT, open)
        .await
        .map_err(|_| BackendError::with_code("query.failed", "opening the binary log timed out"))?
        .map_err(|error| failed(&error))
}

/// The next event; `None` at the end of the log.
async fn next_event(stream: &mut BinlogStream, cancelled_by: &impl Fn() -> bool) -> Result<Option<Event>, BackendError> {
    let mut waited = Duration::ZERO;
    loop {
        if cancelled_by() {
            return Err(cancelled(Area::Query, None));
        }
        let next = std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx));
        match tokio::time::timeout(CANCEL_POLL, next).await {
            Ok(Some(event)) => return event.map(Some).map_err(|error| failed(&error)),
            Ok(None) => return Ok(None),
            Err(_) => waited += CANCEL_POLL,
        }
        if waited >= SILENCE {
            return Err(BackendError::with_code("query.failed", "the server stopped sending its binary log"));
        }
    }
}

/// Ends a stream before its end: the connection is closed, not drained.
async fn close(stream: BinlogStream) {
    let _ = tokio::time::timeout(CANCEL_POLL, stream.close()).await;
}

/// When `file` was started.
async fn file_start(connection: &MyConnection, file: &str, cancelled_by: &impl Fn() -> bool) -> Result<i64, BackendError> {
    let mut stream = open_log(connection, file).await?;
    let start = loop {
        match next_event(&mut stream, cancelled_by).await? {
            Some(event) if event.header().timestamp() != 0 => break i64::from(event.header().timestamp()),
            Some(_) => {}
            None => break i64::MAX,
        }
    };
    close(stream).await;
    Ok(start)
}

async fn read(connection: &MyConnection, database: Option<&str>, job: Job<'_>, cancelled_by: impl Fn() -> bool) -> Result<Found, BackendError> {
    let mut conn = tokio::time::timeout(CONNECT_TIMEOUT, connection.open_like_session())
        .await
        .map_err(|_| BackendError::with_code("query.failed", "connecting timed out"))?
        .map_err(|error| failed(&error))?;
    let table = read_table(&mut conn, database, job.table).await?;
    let settings: Option<(i64, i64)> =
        conn.query_first("SELECT @@log_bin, UNIX_TIMESTAMP()").await.map_err(|error| failed(&error))?;
    let Some((1, now)) = settings else {
        return Err(no_log());
    };
    let logs: Vec<mysql_async::Row> = conn.query("SHOW BINARY LOGS").await.map_err(|error| failed(&error))?;
    let files: Vec<String> = logs.iter().filter_map(|row| row.get::<String, _>(0)).collect();
    let _ = conn.disconnect().await;
    if files.is_empty() {
        return Err(no_log());
    }
    let since = job.last.map_or(job.since, |last| now.saturating_sub(last));
    // The newest file started before `since`: the files are in the order they were written.
    let (mut low, mut high) = (0, files.len());
    while since > 0 && high - low > 1 {
        let middle = low + (high - low) / 2;
        if file_start(connection, &files[middle], &cancelled_by).await? <= since {
            low = middle;
        } else {
            high = middle;
        }
    }
    let mut found = Found::new(table, since, job.limit);
    found.file = files[low].clone();
    let mut stream = open_log(connection, &files[low]).await?;
    found.files = files;
    // Events inside a compressed transaction carry no position of their own.
    let mut start = 0_u64;
    let mut seen = 0_u32;
    while let Some(event) = next_event(&mut stream, &cancelled_by).await? {
        let header = event.header();
        let time = i64::from(header.timestamp());
        // What the server writes while this reads is not asked for, and would never end.
        if time > now {
            break;
        }
        if header.log_pos() != 0 {
            start = u64::from(header.log_pos().saturating_sub(header.event_size()));
        }
        seen = seen.wrapping_add(1);
        if seen.is_multiple_of(1024) {
            tokio::task::yield_now().await;
        }
        found.event(&event, &stream, time, start, job.until);
    }
    close(stream).await;
    Ok(found)
}

impl Found {
    fn event(&mut self, event: &Event, stream: &BinlogStream, time: i64, start: u64, until: i64) {
        let raw = event.header().event_type_raw();
        // A column change after `until` still decides what can be undone.
        let late = time > until;
        if COMPRESSED_ROWS.contains(&raw) {
            let id = event.data().get(..6).map(|bytes| bytes.iter().rev().fold(0_u64, |id, byte| id << 8 | u64::from(*byte)));
            let ours = id.and_then(|id| stream.get_tme(id)).is_some_and(|map| self.is_table(&map.database_name(), &map.table_name()));
            if ours && !late {
                let kind = match raw {
                    166 | 169 => "insert",
                    167 | 170 => "update",
                    _ => "delete",
                };
                self.blocked(time, kind, Blocked::Compressed);
            }
            return;
        }
        // An event the client cannot read is not one of rows.
        let Ok(Some(data)) = event.read_data() else { return };
        match data {
            // MariaDB ends the name of the first one with a checksum the client does not cut off.
            EventData::RotateEvent(rotate) => {
                let name = String::from_utf8_lossy(rotate.name_raw()).into_owned();
                self.file = match self.files.iter().filter(|file| name.starts_with(file.as_str())).max_by_key(|file| file.len()) {
                    Some(file) => file.clone(),
                    None => name,
                };
            }
            EventData::RowsQueryEvent(query) if !late => self.text = Some(shortened(&query.query())),
            EventData::QueryEvent(query) => {
                let sql = query.query();
                if late {
                    if logged(&sql, &self.table.name) == Logged::Altered {
                        self.altered();
                    }
                } else {
                    self.statement(time, start, &sql);
                }
            }
            EventData::RowsEvent(rows) if !late => {
                let Some(map) = stream.get_tme(rows.table_id()) else { return };
                if self.is_table(&map.database_name(), &map.table_name()) {
                    self.rows(time, &rows, map);
                }
            }
            _ => {}
        }
    }
}

fn output(found: Found) -> Result<QueryOutput, BackendError> {
    let entries: Vec<Entry> = found.kept.into();
    let text = |of: fn(&Entry) -> Option<&str>| -> ArrayRef { Arc::new(entries.iter().map(of).collect::<StringArray>()) };
    let columns: Vec<(&str, ArrayRef)> = vec![
        ("time", Arc::new(entries.iter().map(|entry| entry.time).collect::<Int64Array>())),
        ("kind", text(|entry| Some(entry.kind))),
        ("transaction", text(|entry| Some(&entry.transaction))),
        ("before", text(|entry| entry.before.as_deref())),
        ("after", text(|entry| entry.after.as_deref())),
        ("changed", text(|entry| entry.changed.as_deref())),
        ("statement", text(|entry| entry.statement.as_deref())),
        ("undo", text(|entry| entry.undo.as_deref())),
        ("blocked", text(|entry| entry.blocked)),
    ];
    let page = columns
        .iter()
        .enumerate()
        .map(|(at, (name, array))| PageColumn {
            id: at.to_string(),
            name: (*name).to_owned(),
            data_type: if *array.data_type() == DataType::Int64 { "bigint" } else { "text" }.to_owned(),
            nullable: true,
        })
        .collect();
    let fields: Vec<Field> = columns.iter().map(|(name, array)| Field::new(*name, array.data_type().clone(), true)).collect();
    let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns.into_iter().map(|(_, array)| array).collect())
        .map_err(|error| BackendError::with_code("query.failed", error.to_string()))?;
    Ok(QueryOutput {
        batch,
        columns: page,
        total_count: None,
        total_is_exact: false,
        flags: PageFlags { truncated: found.truncated, cancelled: false, read_only: true },
        context: (),
    })
}

/// Answers a `sql_row_changes` request.
pub(super) fn open(connection: &MyConnection, request: &QueryRequest, operation: &mut OperationGuard<'_>) -> Result<QueryOutput, BackendError> {
    let table = request.payload.get("table").and_then(Json::as_str).filter(|table| !table.is_empty());
    let Some(table) = table else {
        return Err(BackendError::with_code("query.bad_request", "missing the table"));
    };
    let time = |name: &str| request.payload.get(name).and_then(Json::as_i64);
    let limit = if request.limit == 0 { DEFAULT_CHANGES } else { request.limit.min(MAX_CHANGES) };
    let job = Job {
        table,
        since: time("since").unwrap_or(0),
        last: time("last"),
        until: time("until").unwrap_or(i64::MAX),
        limit: usize::try_from(limit).unwrap_or(usize::MAX),
    };
    let database = request.database.clone().or_else(|| connection.current_database());
    let guard = connection.lock(Area::Query)?;
    let active = operation.activate(guard)?;
    let running = connection.mark_running(active.operation_id());
    let found = super::conn::block_on(read(connection, database.as_deref(), job, || active.cancel_requested() || running.cancel_requested()))?;
    output(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str) -> TableColumn {
        TableColumn { name: name.into(), data_type: data_type.into(), ..TableColumn::default() }
    }

    fn table(columns: Vec<TableColumn>) -> Table {
        Table { database: "shop".into(), name: "it`em".into(), columns, folds: false }
    }

    fn keyed() -> Table {
        table(vec![TableColumn { primary: true, ..column("id", "int") }, column("name", "varchar"), column("ratio", "float"), column("at", "timestamp")])
    }

    fn row(id: i64, name: Option<&str>, ratio: f32) -> Image {
        let columns = keyed().columns;
        let values = [Value::Int(id), name.map_or(Value::NULL, |name| Value::Bytes(name.into())), Value::Float(ratio), Value::Bytes("1700000000.25".into())];
        values.into_iter().zip(&columns).map(|(value, column)| Some(cell(BinlogValue::Value(value), None, column))).collect()
    }

    #[test]
    fn a_row_is_shown_key_first_and_not_by_name() {
        let mut table = keyed();
        table.columns[1].name = "a \"city\"".into();
        table.columns[2].primary = true;
        table.columns[0].primary = false;
        assert_eq!(shown(&table.columns, &row(5, Some("x\"y"), 0.5)), r#"{"ratio":0.5,"id":5,"a \"city\"":"x\"y","at":"2023-11-14 22:13:20.25 UTC"}"#);
        let mut partial = row(5, None, 0.5);
        partial[3] = None;
        assert_eq!(shown(&table.columns, &partial), r#"{"ratio":0.5,"id":5,"a \"city\"":null}"#);
    }

    #[test]
    fn an_undo_names_the_key_and_what_the_change_stored() {
        let table = keyed();
        let of = |change: Change| undo(&table, &table.columns, &change);
        // Never the FLOAT (it does not compare equal to its text) nor the time.
        assert_eq!(of(Change::Insert(row(1, Some("a'b"), 0.1))).unwrap(), "DELETE FROM `shop`.`it``em` WHERE `id` = 1 AND `name` = 'a''b' LIMIT 1");
        assert_eq!(
            of(Change::Delete(row(1, None, 0.1))).unwrap(),
            "INSERT INTO `shop`.`it``em` (`id`, `name`, `ratio`, `at`) VALUES (1, NULL, 0.1, FROM_UNIXTIME(1700000000.25))"
        );
        assert_eq!(
            of(Change::Update(row(1, None, 0.1), row(2, Some("b\\"), 0.5))).unwrap(),
            "UPDATE `shop`.`it``em` SET `id` = 1, `name` = NULL, `ratio` = 0.1 WHERE `id` = 2 AND `name` = _utf8mb4 x'625C' LIMIT 1"
        );
    }

    #[test]
    fn a_row_the_log_holds_a_part_of_is_undone_only_when_the_old_values_are_there() {
        let table = keyed();
        let of = |change: Change| undo(&table, &table.columns, &change);
        let part = |image: Image, keep: &[usize]| -> Image { image.into_iter().enumerate().map(|(at, cell)| cell.filter(|_| keep.contains(&at))).collect() };
        assert_eq!(of(Change::Delete(part(row(1, None, 0.1), &[0]))), Err(Blocked::Image));
        assert_eq!(of(Change::Update(part(row(1, None, 0.1), &[0]), part(row(1, Some("b"), 0.1), &[1]))), Err(Blocked::Image));
        // The old value and the key are in the row before.
        assert_eq!(
            of(Change::Update(part(row(1, Some("a"), 0.1), &[0, 1]), part(row(1, Some("b"), 0.1), &[1]))).unwrap(),
            "UPDATE `shop`.`it``em` SET `name` = 'a' WHERE `id` = 1 AND `name` = 'b' LIMIT 1"
        );
    }

    #[test]
    fn a_table_without_a_key_is_told_apart_by_every_column() {
        let mut without = table(vec![column("name", "varchar"), column("n", "int")]);
        let of = |table: &Table, values: Vec<Value>| {
            let image = values.into_iter().zip(&table.columns).map(|(value, column)| Some(cell(BinlogValue::Value(value), None, column))).collect();
            undo(table, &table.columns, &Change::Insert(image))
        };
        assert_eq!(of(&without, vec![Value::Bytes("A".into()), Value::NULL]).unwrap(), "DELETE FROM `shop`.`it``em` WHERE CAST(`name` AS BINARY) = x'41' AND `n` IS NULL LIMIT 1");
        without.columns[1].data_type = "float".into();
        assert_eq!(of(&without, vec![Value::Bytes("A".into()), Value::Float(0.1)]), Err(Blocked::Key));
    }

    #[test]
    fn values_the_client_reads_wrong_are_put_right() {
        assert_eq!(integer(-1, 8, true), "255");
        assert_eq!(integer(-1, 24, true), "16777215");
        assert_eq!(integer(-1, 64, true), "18446744073709551615");
        assert_eq!(integer(8_777_216, 24, false), "-8000000");
        assert_eq!(integer(-5, 32, false), "-5");
        assert_eq!(time_text(false, 523, 61, 60, 16_277_216), "-101:02:03.5");
        assert_eq!(time_text(true, 1, 2, 3, 40), "-01:02:03.00004");
        assert_eq!(time_text(false, 838, 59, 59, 0), "838:59:59");
        // What is past 2038, read as a negative number.
        assert_eq!(timestamp_cell("-2147483648").shown, "2038-01-19 03:14:08 UTC");
        assert_eq!(timestamp_cell("0").sql.as_deref(), Some("'0000-00-00 00:00:00'"));
        assert_eq!(cell(BinlogValue::Value(Value::Bytes("1900".into())), None, &column("y", "year")).sql.as_deref(), Some("0"));
    }

    #[test]
    fn labels_dates_and_text_are_read_as_the_server_has_them() {
        assert_eq!(labels("enum('a','b''c','d,e','')"), ["a", "b'c", "d,e", ""]);
        assert!(labels("int").is_empty());
        assert_eq!((utc(0), utc(951_782_400), utc(1_798_761_599)), ("1970-01-01 00:00:00".into(), "2000-02-29 00:00:00".into(), "2026-12-31 23:59:59".into()));
        assert_eq!(text_cell(vec![0xE9, 0x80], Some("latin1")).shown, "é€");
        assert_eq!(text_cell(vec![0, 0x41], Some("ucs2")).sql.as_deref(), Some("_ucs2 x'0041'"));
        let binary = TableColumn { width: 4, ..column("b", "binary") };
        assert_eq!(cell(BinlogValue::Value(Value::Bytes(vec![1])), None, &binary).sql.as_deref(), Some("x'01000000'"));
        assert_eq!(cell(BinlogValue::Value(Value::Bytes(vec![1; 16])), None, &column("u", "uuid")).sql, None);
    }

    #[test]
    fn a_statement_in_the_log_is_what_it_does_to_the_table() {
        for (sql, expected) in [
            ("BEGIN", Logged::Begin),
            ("INSERT INTO items VALUES (1)", Logged::Rows),
            ("/* app */ update `shop`.`Items` set a = 1", Logged::Rows),
            ("INSERT INTO items_old VALUES (1)", Logged::Other),
            ("TRUNCATE TABLE items", Logged::Removed),
            ("ALTER TABLE items ADD COLUMN x INT", Logged::Altered),
            ("ALTER TABLE items ADD x INT", Logged::Altered),
            ("ALTER TABLE items MODIFY x BIGINT, ADD INDEX (x)", Logged::Altered),
            ("ALTER TABLE items ADD UNIQUE INDEX i (x), DROP FOREIGN KEY f", Logged::Ddl),
            ("CREATE INDEX i ON items (x)", Logged::Ddl),
            ("DROP TABLE `items` /* generated by server */", Logged::Altered),
            ("/*!40000 ALTER TABLE items DISABLE KEYS */", Logged::Ddl),
            ("RENAME TABLE items TO gone", Logged::Altered),
            ("GRANT SELECT ON items TO a", Logged::Other),
        ] {
            assert_eq!(logged(sql, "items"), expected, "{sql}");
        }
    }

    #[test]
    fn the_newest_changes_are_kept_and_an_altered_table_takes_their_undo() {
        let mut found = Found::new(keyed(), 10, 2);
        let entry = |time: i64| Entry { time, kind: "insert", undo: Some("DELETE".into()), ..Entry::default() };
        found.push(entry(9));
        assert!(found.kept.is_empty() && !found.truncated, "before the asked time");
        for time in 10..13 {
            found.push(entry(time));
        }
        assert!(found.truncated);
        assert_eq!(found.kept.iter().map(|entry| entry.time).collect::<Vec<_>>(), [11, 12]);
        found.statement(13, 4, "ALTER TABLE `it`em` DROP COLUMN x");
        assert_eq!(found.kept[0].blocked, Some("altered"));
        assert!(found.kept[0].undo.is_none());
    }
}
