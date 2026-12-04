//! Oracle values -> Arrow columns.
//!
//! One Arrow builder per result column, chosen from the column's metadata. The column set is
//! the widened one the other SQL drivers use:
//!
//! * `NUMBER(p, 0)` with `p` up to 18 is `Int64`; `NUMBER(p, s)` with a scale, a precision over 18
//!   and `NUMBER`/`FLOAT` read as exact text (`-12.50`, never a float); a `NUMBER` without
//!   precision (every `SELECT 1 FROM dual` and most computed columns) is `Int64` when all its
//!   values of the page are integers that fit and exact text otherwise;
//! * `BINARY_FLOAT` is `Float32`, `BINARY_DOUBLE` `Float64`, `BOOLEAN` (23ai) `Boolean`;
//! * `RAW`, `LONG RAW` and `BLOB` are `Binary`;
//! * `DATE` is `YYYY-MM-DD hh:mm:ss`, `TIMESTAMP(n)` adds `n` fraction digits, and the zoned
//!   types (`WITH TIME ZONE`, `WITH LOCAL TIME ZONE`) are the instant in UTC with ` +00:00` (the
//!   client delivers them in UTC; the stored offset is not kept);
//! * `INTERVAL DAY TO SECOND` is `+dd hh:mm:ss.fff` and `INTERVAL YEAR TO MONTH` `+yy-mm`, as
//!   Oracle prints them;
//! * `JSON` is its text, `VECTOR` is `[1,2,3]`, `ROWID` and `UROWID` their text, `CLOB`, `NCLOB`
//!   and every character type the text as sent; a type with no text form (`BFILE`, object
//!   types, `XMLTYPE` where the server sends none) shows as `<TYPE>`.
//!
//! The Oracle type name (`NUMBER(10,2)`, `VARCHAR2(30)`) rides along as the column's native type
//! (page column `type` and the Arrow field metadata [`NATIVE_TYPE_KEY`]).

use arrow_array::builder::{BinaryBuilder, BooleanBuilder, Float32Builder, Float64Builder, Int64Builder, StringBuilder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use engine_driver_kit::api::PageColumn;
use engine_driver_kit::{batch_with_row_count, BackendError};
use oracledb::{JsonValue, Metadata, OracleIntervalDS, OracleIntervalYM, OracleNumber, OracleTimestamp, Row};
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

/// Arrow field metadata key carrying the Oracle type name.
pub(crate) const NATIVE_TYPE_KEY: &str = "tablex.native_type";
/// No text or binary column of a page may hold more than this; `i32` offsets address 2 GiB.
const COLUMN_BYTES_LIMIT: usize = 1 << 30;
const INITIAL_ROWS: usize = 256;

/// How a column's cells are read and written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cell {
    Int,
    Float32,
    Float64,
    Bool,
    Text,
    Bytes,
    /// An exact `NUMBER` as text.
    Number,
    /// A `NUMBER` without precision: integers when the whole page allows it.
    Loose,
    Date,
    Timestamp(u32),
    Zoned(u32),
    IntervalDs(u32),
    IntervalYm,
    Json,
    Vector,
    /// No text form: shows as `<TYPE>`.
    Opaque,
}

fn cell_of(meta: &Metadata) -> Cell {
    let precision = i32::from(meta.precision());
    let scale = i32::from(meta.scale());
    let fraction = u32::try_from(scale).unwrap_or(6).min(9);
    match meta.db_type().name() {
        "DB_TYPE_NUMBER" | "DB_TYPE_BINARY_INTEGER" => match (precision, scale) {
            (0, _) => Cell::Loose,
            (1..=18, 0) => Cell::Int,
            (_, -127) => Cell::Number,
            _ => Cell::Number,
        },
        "DB_TYPE_BINARY_FLOAT" => Cell::Float32,
        "DB_TYPE_BINARY_DOUBLE" => Cell::Float64,
        "DB_TYPE_BOOLEAN" => Cell::Bool,
        "DB_TYPE_RAW" | "DB_TYPE_LONG_RAW" | "DB_TYPE_BLOB" => Cell::Bytes,
        "DB_TYPE_DATE" => Cell::Date,
        "DB_TYPE_TIMESTAMP" => Cell::Timestamp(fraction),
        "DB_TYPE_TIMESTAMP_TZ" | "DB_TYPE_TIMESTAMP_LTZ" => Cell::Zoned(fraction),
        "DB_TYPE_INTERVAL_DS" => Cell::IntervalDs(fraction),
        "DB_TYPE_INTERVAL_YM" => Cell::IntervalYm,
        "DB_TYPE_JSON" => Cell::Json,
        "DB_TYPE_VECTOR" => Cell::Vector,
        "DB_TYPE_VARCHAR" | "DB_TYPE_CHAR" | "DB_TYPE_NVARCHAR" | "DB_TYPE_NCHAR" | "DB_TYPE_LONG"
        | "DB_TYPE_LONG_NVARCHAR" | "DB_TYPE_CLOB" | "DB_TYPE_NCLOB" | "DB_TYPE_ROWID" | "DB_TYPE_UROWID"
        | "DB_TYPE_XMLTYPE" => Cell::Text,
        _ => Cell::Opaque,
    }
}

/// The type name shown for a result column.
pub(crate) fn column_label(meta: &Metadata) -> String {
    meta.data_type()
}

enum Sink {
    Int(Int64Builder),
    F32(Float32Builder),
    F64(Float64Builder),
    Bool(BooleanBuilder),
    Text(StringBuilder),
    Bytes(BinaryBuilder),
    Loose(Vec<Option<String>>),
}

struct Column {
    sink: Sink,
    cell: Cell,
    label: String,
    name: String,
    /// Bytes held by a text or binary sink.
    bytes: usize,
}

impl Column {
    fn new(meta: &Metadata, capacity: usize) -> Self {
        let cell = cell_of(meta);
        let sink = match cell {
            Cell::Int => Sink::Int(Int64Builder::with_capacity(capacity)),
            Cell::Float32 => Sink::F32(Float32Builder::with_capacity(capacity)),
            Cell::Float64 => Sink::F64(Float64Builder::with_capacity(capacity)),
            Cell::Bool => Sink::Bool(BooleanBuilder::with_capacity(capacity)),
            Cell::Bytes => Sink::Bytes(BinaryBuilder::with_capacity(capacity, capacity * 16)),
            Cell::Loose => Sink::Loose(Vec::with_capacity(capacity)),
            _ => Sink::Text(StringBuilder::with_capacity(capacity, capacity * 16)),
        };
        Self {
            sink,
            cell,
            label: column_label(meta),
            name: meta.name().to_owned(),
            bytes: 0,
        }
    }

    fn push(&mut self, row: &Row, index: usize) -> Result<(), BackendError> {
        let failed = |error: oracledb::Error| BackendError::new(format!("column {}: {error}", self.name));
        let mut text = String::new();
        match (&mut self.sink, self.cell) {
            (Sink::Int(builder), _) => builder.append_option(row.get::<Option<i64>>(index).map_err(failed)?),
            (Sink::F32(builder), _) => builder.append_option(row.get::<Option<f32>>(index).map_err(failed)?),
            (Sink::F64(builder), _) => builder.append_option(row.get::<Option<f64>>(index).map_err(failed)?),
            (Sink::Bool(builder), _) => builder.append_option(row.get::<Option<bool>>(index).map_err(failed)?),
            (Sink::Bytes(builder), _) => match row.get::<Option<Vec<u8>>>(index).map_err(failed)? {
                Some(bytes) => {
                    self.bytes += bytes.len();
                    builder.append_value(bytes);
                }
                None => builder.append_null(),
            },
            (Sink::Loose(values), _) => {
                let value = row.get::<Option<OracleNumber>>(index).map_err(failed)?;
                if let Some(number) = &value {
                    self.bytes += 24 + number.to_string().len();
                }
                values.push(value.map(|number| number.to_string()));
            }
            (Sink::Text(builder), cell) => {
                let present = write_text(&mut text, row, index, cell, &self.label).map_err(failed)?;
                if present {
                    self.bytes += text.len();
                    builder.append_value(&text);
                } else {
                    builder.append_null();
                }
            }
        }
        if self.bytes > COLUMN_BYTES_LIMIT {
            return Err(BackendError::new(format!(
                "column {} holds more than 1 GiB in one page; read fewer rows",
                self.name
            )));
        }
        Ok(())
    }

    fn finish(&mut self) -> (ArrayRef, DataType) {
        match &mut self.sink {
            Sink::Int(builder) => (Arc::new(builder.finish()), DataType::Int64),
            Sink::F32(builder) => (Arc::new(builder.finish()), DataType::Float32),
            Sink::F64(builder) => (Arc::new(builder.finish()), DataType::Float64),
            Sink::Bool(builder) => (Arc::new(builder.finish()), DataType::Boolean),
            Sink::Text(builder) => (Arc::new(builder.finish()), DataType::Utf8),
            Sink::Bytes(builder) => (Arc::new(builder.finish()), DataType::Binary),
            Sink::Loose(values) => {
                let integers: Option<Vec<Option<i64>>> = values
                    .iter()
                    .map(|value| match value {
                        None => Some(None),
                        Some(text) => text.parse::<i64>().ok().map(Some),
                    })
                    .collect();
                match integers {
                    Some(integers) => (Arc::new(integers.into_iter().collect::<arrow_array::Int64Array>()), DataType::Int64),
                    None => (
                        Arc::new(values.iter().map(|value| value.as_deref()).collect::<arrow_array::StringArray>()),
                        DataType::Utf8,
                    ),
                }
            }
        }
    }
}

/// Writes the cell as text; `false` when it is NULL.
fn write_text(out: &mut String, row: &Row, index: usize, cell: Cell, label: &str) -> Result<bool, oracledb::Error> {
    match cell {
        Cell::Text => match row.get::<Option<String>>(index)? {
            Some(text) => {
                *out = text;
                Ok(true)
            }
            None => Ok(false),
        },
        Cell::Number => Ok(match row.get::<Option<OracleNumber>>(index)? {
            Some(number) => {
                let _ = write!(out, "{number}");
                true
            }
            None => false,
        }),
        Cell::Date | Cell::Timestamp(_) | Cell::Zoned(_) => {
            let (digits, zoned) = match cell {
                Cell::Timestamp(digits) => (digits, false),
                Cell::Zoned(digits) => (digits, true),
                _ => (0, false),
            };
            Ok(match row.get::<Option<OracleTimestamp>>(index)? {
                Some(timestamp) => {
                    format_timestamp(out, &timestamp, digits, zoned);
                    true
                }
                None => false,
            })
        }
        Cell::IntervalDs(digits) => Ok(match row.get::<Option<OracleIntervalDS>>(index)? {
            Some(interval) => {
                format_interval_ds(out, &interval, digits);
                true
            }
            None => false,
        }),
        Cell::IntervalYm => Ok(match row.get::<Option<OracleIntervalYM>>(index)? {
            Some(interval) => {
                format_interval_ym(out, &interval);
                true
            }
            None => false,
        }),
        Cell::Json => Ok(match row.get::<Option<JsonValue>>(index)? {
            Some(value) => {
                *out = json_value(&value).to_string();
                true
            }
            None => false,
        }),
        Cell::Vector => Ok(match row.get::<Option<oracledb::Vector>>(index)? {
            Some(vector) => {
                *out = vector_text(&vector);
                true
            }
            None => false,
        }),
        _ => {
            // No text form: a NULL is still NULL, anything else is named. A cell that cannot be
            // read as text is NULL here only when the server sent NULL.
            let is_null = matches!(row.get::<Option<String>>(index), Ok(None));
            if is_null {
                return Ok(false);
            }
            let _ = write!(out, "<{}>", label.split('(').next().unwrap_or(label));
            Ok(true)
        }
    }
}

pub(crate) fn format_timestamp(out: &mut String, timestamp: &OracleTimestamp, digits: u32, zoned: bool) {
    let _ = write!(
        out,
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        timestamp.year(),
        timestamp.month(),
        timestamp.day(),
        timestamp.hour(),
        timestamp.minute(),
        timestamp.second()
    );
    if digits > 0 {
        let fraction = timestamp.nanoseconds() / 10_u32.pow(9 - digits);
        let _ = write!(out, ".{fraction:0width$}", width = digits as usize);
    }
    if zoned {
        out.push_str(" +00:00");
    }
}

pub(crate) fn format_interval_ds(out: &mut String, interval: &OracleIntervalDS, digits: u32) {
    let negative = interval.days() < 0
        || interval.hours() < 0
        || interval.minutes() < 0
        || interval.seconds() < 0
        || interval.nanoseconds() < 0;
    let _ = write!(
        out,
        "{}{:02} {:02}:{:02}:{:02}",
        if negative { '-' } else { '+' },
        interval.days().unsigned_abs(),
        interval.hours().unsigned_abs(),
        interval.minutes().unsigned_abs(),
        interval.seconds().unsigned_abs()
    );
    if digits > 0 {
        let fraction = interval.nanoseconds().unsigned_abs() / 10_u32.pow(9 - digits);
        let _ = write!(out, ".{fraction:0width$}", width = digits as usize);
    }
}

pub(crate) fn format_interval_ym(out: &mut String, interval: &OracleIntervalYM) {
    let negative = interval.years() < 0 || interval.months() < 0;
    let _ = write!(
        out,
        "{}{:02}-{:02}",
        if negative { '-' } else { '+' },
        interval.years().unsigned_abs(),
        interval.months().unsigned_abs()
    );
}

fn json_value(value: &JsonValue) -> serde_json::Value {
    use serde_json::Value;
    match value {
        JsonValue::Null => Value::Null,
        JsonValue::Boolean(flag) => Value::Bool(*flag),
        JsonValue::String(text) => Value::String(text.clone()),
        JsonValue::Number(number) => serde_json::from_str(&number.to_string()).unwrap_or(Value::Null),
        JsonValue::BinaryDouble(number) => serde_json::Number::from_f64(*number).map_or(Value::Null, Value::Number),
        JsonValue::BinaryFloat(number) => {
            serde_json::Number::from_f64(f64::from(*number)).map_or(Value::Null, Value::Number)
        }
        JsonValue::JsonArray(items) => Value::Array(items.iter().map(json_value).collect()),
        JsonValue::JsonObject(fields) => {
            let mut keys: Vec<_> = fields.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|key| (key.clone(), json_value(&fields[key]))).collect())
        }
        JsonValue::Raw(bytes) | JsonValue::JsonId(bytes) => {
            Value::String(bytes.iter().map(|byte| format!("{byte:02X}")).collect())
        }
        JsonValue::Timestamp(timestamp) => {
            let mut out = String::new();
            format_timestamp(&mut out, timestamp, 6, timestamp.is_utc());
            Value::String(out)
        }
        JsonValue::IntervalDS(interval) => {
            let mut out = String::new();
            format_interval_ds(&mut out, interval, 6);
            Value::String(out)
        }
        JsonValue::IntervalYM(interval) => {
            let mut out = String::new();
            format_interval_ym(&mut out, interval);
            Value::String(out)
        }
        JsonValue::Vector(vector) => Value::String(vector_text(vector)),
    }
}

fn vector_text(vector: &oracledb::Vector) -> String {
    use oracledb::{Vector, VectorData};
    let list = |data: &VectorData| match data {
        VectorData::Float32(values) => serde_json::to_string(values),
        VectorData::Float64(values) => serde_json::to_string(values),
        VectorData::Int8(values) => serde_json::to_string(values),
        VectorData::Binary(values) => serde_json::to_string(values),
    }
    .unwrap_or_default();
    match vector {
        Vector::Dense(data) => list(data),
        Vector::Sparse(sparse) => format!(
            "{{\"dimensions\":{},\"indices\":{:?},\"values\":{}}}",
            sparse.num_dimensions(),
            sparse.indices(),
            list(sparse.values())
        ),
    }
}

/// One Arrow builder per result column, filled row by row.
pub(crate) struct Collector {
    columns: Vec<Column>,
    rows: usize,
}

impl Collector {
    pub(crate) fn new(metadata: &[Metadata], limit: u64) -> Self {
        let capacity = usize::try_from(limit.saturating_add(1)).unwrap_or(INITIAL_ROWS).min(INITIAL_ROWS);
        Self {
            columns: metadata.iter().map(|meta| Column::new(meta, capacity)).collect(),
            rows: 0,
        }
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    pub(crate) fn push_row(&mut self, row: &Row) -> Result<(), BackendError> {
        for (index, column) in self.columns.iter_mut().enumerate() {
            column.push(row, index)?;
        }
        self.rows += 1;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<(RecordBatch, Vec<PageColumn>), BackendError> {
        let mut fields = Vec::with_capacity(self.columns.len());
        let mut arrays = Vec::with_capacity(self.columns.len());
        let mut page_columns = Vec::with_capacity(self.columns.len());
        for (index, column) in self.columns.iter_mut().enumerate() {
            let (array, data_type) = column.finish();
            fields.push(
                Field::new(column.name.clone(), data_type, true)
                    .with_metadata(HashMap::from([(NATIVE_TYPE_KEY.to_owned(), column.label.clone())])),
            );
            arrays.push(array);
            page_columns.push(PageColumn {
                id: index.to_string(),
                name: column.name.clone(),
                data_type: column.label.clone(),
                nullable: true,
            });
        }
        let batch = batch_with_row_count(Arc::new(Schema::new(fields)), arrays, self.rows)?;
        Ok((batch, page_columns))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_print_with_the_columns_fraction_digits() {
        let timestamp = OracleTimestamp::new_timestamp(2024, 2, 29, 13, 14, 15, 123_456_789);
        let mut out = String::new();
        format_timestamp(&mut out, &timestamp, 6, false);
        assert_eq!(out, "2024-02-29 13:14:15.123456");
        out.clear();
        format_timestamp(&mut out, &timestamp, 0, true);
        assert_eq!(out, "2024-02-29 13:14:15 +00:00");
        out.clear();
        format_timestamp(&mut out, &timestamp, 9, false);
        assert_eq!(out, "2024-02-29 13:14:15.123456789");
    }

    #[test]
    fn intervals_print_the_way_oracle_does() {
        let mut out = String::new();
        format_interval_ds(&mut out, &OracleIntervalDS::new(3, 4, 5, 6, 780_000_000), 2);
        assert_eq!(out, "+03 04:05:06.78");
        out.clear();
        format_interval_ds(&mut out, &OracleIntervalDS::new(-3, -4, -5, -6, 0), 0);
        assert_eq!(out, "-03 04:05:06");
        out.clear();
        format_interval_ym(&mut out, &OracleIntervalYM::new(1, 2));
        assert_eq!(out, "+01-02");
        out.clear();
        format_interval_ym(&mut out, &OracleIntervalYM::new(-1, -2));
        assert_eq!(out, "-01-02");
    }
}
