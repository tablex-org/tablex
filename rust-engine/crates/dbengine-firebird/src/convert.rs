//! Firebird values -> Arrow columns.
//!
//! One Arrow builder per result column, chosen from what the server says about the column when it
//! prepares the statement (`ColumnDesc`: type code, subtype, scale, length), so a result with no row has
//! its types too. `rsfbclient` hands each row as `SqlType` cells and a cell is written straight into its
//! builder.
//!
//! | Firebird | Arrow | note |
//! |---|---|---|
//! | `SMALLINT`, `INTEGER`, `BIGINT` | `Int64` | exact; the label keeps the SQL name |
//! | `NUMERIC(p,s)`, `DECIMAL(p,s)` (`s > 0`) | `Decimal128(p, s)` | exact. The server does not send `p`: it is the most digits the storage holds (4, 9, 18, 38) and shows in the label; the scale is the column's |
//! | `INT128`, `NUMERIC(38,s)` | `Decimal128(38, 0)` and `Decimal128(38, s)` | exact (Firebird 4+); a value of 39 digits is kept whole, as a decimal of 38 digits it is out of range for Arrow's own checks only |
//! | `FLOAT` | `Float32` | the client widens it to a double; it is narrowed back, which is exact |
//! | `DOUBLE PRECISION` | `Float64` | |
//! | `DECFLOAT(16)`, `DECFLOAT(34)` | `Utf8` | the server's text (`1.5`, `1.2E+10`, `NaN`, `Infinity`): a decimal float has an exponent and special values `Decimal128` cannot hold, and the text loses nothing |
//! | `BOOLEAN` | `Boolean` | |
//! | `DATE` | `Date32` | |
//! | `TIME` | `Time64(microsecond)` | a time of day, no date (Firebird counts in 100 microseconds) |
//! | `TIMESTAMP` | `Timestamp(microsecond)`, no zone | |
//! | `TIME WITH TIME ZONE`, `TIMESTAMP WITH TIME ZONE` | `Utf8` | the server's text with its zone (`2024-02-29 23:59:59.1234 Europe/Berlin`, `12:30:45 +02:00`): Arrow's time-zone column holds one zone for the whole column, the text keeps each row's |
//! | `CHAR`, `VARCHAR` (any charset but `OCTETS`) | `Utf8` | in the connection's charset; a `CHARACTER SET NONE` column's bytes are read as UTF-8 and a byte that is not shows as U+FFFD; a `CHAR` keeps its blank padding, as Firebird returns it |
//! | `CHAR`, `VARCHAR` `CHARACTER SET OCTETS` (`BINARY`, `VARBINARY`) | `Binary` | |
//! | `BLOB SUB_TYPE TEXT` | `Utf8` | |
//! | `BLOB SUB_TYPE BINARY` and every other subtype (BLR, ...) | `Binary` | |
//! | `ARRAY` | `Utf8` | the marker `[ARRAY]`: an array is read with a round trip of its own per cell, too costly for a grid; `describe_object` names the column's type |
//!
//! No text or binary column of a page holds more than 1 GiB (`i32` offsets); a larger page is refused with a
//! message that says to read fewer rows. The client enforces that for `BLOB`s while their segments arrive
//! (all the blobs of one statement share the 1 GiB, a single one is limited to 128 MiB), so a result of
//! 50 MB blobs is refused after about twenty rows, not read to its end; rows that a page skips (the
//! rows before its offset, the rest of a script's result) are passed over without opening their blobs.
//!
//! The Firebird type name (`NUMERIC(18,2)`, `VARCHAR(30)`) rides along as the column's native type (page
//! column `type` and the Arrow field metadata [`NATIVE_TYPE_KEY`]).

use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Date32Builder, Decimal128Builder, Float32Builder, Float64Builder, Int64Builder,
    StringBuilder, Time64MicrosecondBuilder, TimestampMicrosecondBuilder,
};
use arrow_array::{Array, ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use chrono::{Datelike, NaiveDate, NaiveTime, Timelike};
use engine_driver_kit::api::PageColumn;
use engine_driver_kit::{batch_with_row_count, BackendError};
use rsfbclient::{ColumnDesc, Row, SqlType};
use rsfbclient_core::ibase;
use std::collections::HashMap;
use std::sync::Arc;

/// Arrow field metadata key carrying the Firebird type name.
pub(crate) const NATIVE_TYPE_KEY: &str = "tablex.native_type";
/// No text or binary column of a page may hold more than this; `i32` offsets address 2 GiB.
pub(crate) const COLUMN_BYTES_LIMIT: usize = 1 << 30;
/// The largest `BLOB` one cell reads. A bigger one is refused (with the way out: `SUBSTRING`) while its
/// segments arrive, never read to its end.
pub(crate) const BLOB_CELL_LIMIT: usize = 128 << 20;
const INITIAL_ROWS: usize = 256;
/// The charset id of `OCTETS`; `NONE` is 0.
const OCTETS: i16 = 1;

/// How a column's cells are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cell {
    Int,
    Float32,
    Float64,
    Bool,
    Decimal { precision: u8, scale: i8 },
    Text,
    Bytes,
    Date,
    Time,
    Timestamp,
}

/// The charset id of a text column (the low byte of the subtype; the high byte is the collation).
fn charset_id(desc: &ColumnDesc) -> i16 {
    desc.sub_type & 0xFF
}

/// The digits a fixed-point column is declared with when its type name is written (`NUMERIC(18,2)`):
/// the largest count of nines the storage always holds. The values themselves can have one more digit
/// (a `BIGINT` holds 9 223 372 036 854 775 807, 19 digits), which is what [`arrow_digits`] is for.
fn storage_digits(sql_type: u32) -> u8 {
    match sql_type {
        ibase::SQL_SHORT => 4,
        ibase::SQL_LONG => 9,
        ibase::SQL_INT64 => 18,
        _ => 38,
    }
}

/// The precision of the Arrow decimal for the storage of a fixed-point column: the digits of the
/// largest value the storage holds (32 767, 2 147 483 647, 9 223 372 036 854 775 807), one more than the
/// label's, so that `NUMERIC(18,4)` holding 922337203685477.5807 is still a valid value of its column.
fn arrow_digits(sql_type: u32) -> u8 {
    match sql_type {
        ibase::SQL_SHORT => 5,
        ibase::SQL_LONG => 10,
        ibase::SQL_INT64 => 19,
        _ => 38,
    }
}

fn cell_of(desc: &ColumnDesc) -> Cell {
    match desc.sql_type {
        ibase::SQL_SHORT | ibase::SQL_LONG | ibase::SQL_INT64 | ibase::SQL_INT128 => {
            let scale = i8::try_from(-i32::from(desc.scale)).unwrap_or(0).max(0);
            if desc.sql_type == ibase::SQL_INT128 {
                Cell::Decimal { precision: 38, scale }
            } else if scale == 0 {
                Cell::Int
            } else {
                Cell::Decimal { precision: arrow_digits(desc.sql_type), scale }
            }
        }
        ibase::SQL_FLOAT => Cell::Float32,
        ibase::SQL_DOUBLE | ibase::SQL_D_FLOAT => Cell::Float64,
        ibase::SQL_BOOLEAN => Cell::Bool,
        ibase::SQL_TYPE_DATE => Cell::Date,
        ibase::SQL_TYPE_TIME => Cell::Time,
        ibase::SQL_TIMESTAMP => Cell::Timestamp,
        ibase::SQL_TEXT | ibase::SQL_VARYING if charset_id(desc) == OCTETS => Cell::Bytes,
        ibase::SQL_BLOB if desc.sub_type != 1 => Cell::Bytes,
        // Text, text blobs, DECFLOAT, the zoned types, arrays and anything else: text.
        _ => Cell::Text,
    }
}

/// How many bytes a character of the charset takes in `CHAR(n)`'s length, for the label.
fn bytes_per_char(charset: i16) -> i16 {
    match charset {
        3 => 3,
        4 | 67 => 4,
        5 | 6 | 44 | 56 | 57 => 2,
        _ => 1,
    }
}

/// The type name shown for a result column, as `CREATE TABLE` writes it.
pub(crate) fn column_label(desc: &ColumnDesc) -> String {
    let fixed = |name: &str| {
        let scale = -i32::from(desc.scale);
        match desc.sub_type {
            1 | 2 => format!("{}({},{scale})", if desc.sub_type == 1 { "NUMERIC" } else { "DECIMAL" }, storage_digits(desc.sql_type)),
            _ if scale > 0 => format!("NUMERIC({},{scale})", storage_digits(desc.sql_type)),
            _ => name.to_owned(),
        }
    };
    let text = |name: &str| {
        let charset = charset_id(desc);
        let length = desc.length / bytes_per_char(charset).max(1);
        match charset {
            OCTETS => format!("{name}({}) CHARACTER SET OCTETS", desc.length),
            0 => format!("{name}({length}) CHARACTER SET NONE"),
            _ => format!("{name}({length})"),
        }
    };
    match desc.sql_type {
        ibase::SQL_SHORT => fixed("SMALLINT"),
        ibase::SQL_LONG => fixed("INTEGER"),
        ibase::SQL_INT64 => fixed("BIGINT"),
        ibase::SQL_INT128 => match fixed("INT128") {
            label if label == "INT128" => label,
            _ => format!("{}(38,{})", if desc.sub_type == 2 { "DECIMAL" } else { "NUMERIC" }, -i32::from(desc.scale)),
        },
        ibase::SQL_FLOAT => "FLOAT".into(),
        ibase::SQL_DOUBLE | ibase::SQL_D_FLOAT => "DOUBLE PRECISION".into(),
        ibase::SQL_DEC16 => "DECFLOAT(16)".into(),
        ibase::SQL_DEC34 => "DECFLOAT(34)".into(),
        ibase::SQL_BOOLEAN => "BOOLEAN".into(),
        ibase::SQL_TYPE_DATE => "DATE".into(),
        ibase::SQL_TYPE_TIME => "TIME".into(),
        ibase::SQL_TIMESTAMP => "TIMESTAMP".into(),
        ibase::SQL_TIME_TZ => "TIME WITH TIME ZONE".into(),
        ibase::SQL_TIMESTAMP_TZ => "TIMESTAMP WITH TIME ZONE".into(),
        ibase::SQL_TEXT => text("CHAR"),
        ibase::SQL_VARYING => text("VARCHAR"),
        ibase::SQL_BLOB => match desc.sub_type {
            0 => "BLOB SUB_TYPE BINARY".into(),
            1 => "BLOB SUB_TYPE TEXT".into(),
            other => format!("BLOB SUB_TYPE {other}"),
        },
        ibase::SQL_ARRAY => "ARRAY".into(),
        ibase::SQL_NULL => "NULL".into(),
        other => format!("TYPE {other}"),
    }
}

enum Sink {
    Int(Int64Builder),
    F32(Float32Builder),
    F64(Float64Builder),
    Bool(BooleanBuilder),
    Decimal(Decimal128Builder),
    Text(StringBuilder),
    Bytes(BinaryBuilder),
    Date(Date32Builder),
    Time(Time64MicrosecondBuilder),
    Timestamp(TimestampMicrosecondBuilder),
}

struct Column {
    sink: Sink,
    cell: Cell,
    label: String,
    name: String,
    /// Bytes held by a text or binary sink.
    bytes: usize,
}

fn power_of_ten(exponent: u32) -> Option<i128> {
    10_i128.checked_pow(exponent)
}

/// Days from 1970-01-01 to the date.
fn days_since_epoch(date: NaiveDate) -> i32 {
    // 719_163: days from 0001-01-01 (day 1 of the proleptic calendar) to 1970-01-01.
    date.num_days_from_ce() - 719_163
}

fn micros_of_day(time: NaiveTime) -> i64 {
    i64::from(time.num_seconds_from_midnight()) * 1_000_000 + i64::from(time.nanosecond() / 1000)
}

impl Column {
    fn new(desc: &ColumnDesc, capacity: usize) -> Self {
        let cell = cell_of(desc);
        let sink = match cell {
            Cell::Int => Sink::Int(Int64Builder::with_capacity(capacity)),
            Cell::Float32 => Sink::F32(Float32Builder::with_capacity(capacity)),
            Cell::Float64 => Sink::F64(Float64Builder::with_capacity(capacity)),
            Cell::Bool => Sink::Bool(BooleanBuilder::with_capacity(capacity)),
            Cell::Decimal { precision, scale } => Sink::Decimal(
                Decimal128Builder::with_capacity(capacity).with_data_type(DataType::Decimal128(precision, scale)),
            ),
            Cell::Bytes => Sink::Bytes(BinaryBuilder::with_capacity(capacity, capacity * 16)),
            Cell::Text => Sink::Text(StringBuilder::with_capacity(capacity, capacity * 16)),
            Cell::Date => Sink::Date(Date32Builder::with_capacity(capacity)),
            Cell::Time => Sink::Time(Time64MicrosecondBuilder::with_capacity(capacity)),
            Cell::Timestamp => Sink::Timestamp(TimestampMicrosecondBuilder::with_capacity(capacity)),
        };
        Self {
            sink,
            cell,
            label: column_label(desc),
            name: desc.name.clone(),
            bytes: 0,
        }
    }

    fn unexpected(&self, value: &SqlType) -> BackendError {
        BackendError::new(format!("column {} ({}): unexpected value {value:?}", self.name, self.label))
    }

    fn push(&mut self, value: &SqlType) -> Result<(), BackendError> {
        match (&mut self.sink, value) {
            (_, SqlType::Null) => self.append_null(),
            (Sink::Int(builder), SqlType::Integer(v)) => builder.append_value(*v),
            (Sink::F32(builder), SqlType::Floating(v)) => builder.append_value(*v as f32),
            (Sink::F64(builder), SqlType::Floating(v)) => builder.append_value(*v),
            (Sink::Bool(builder), SqlType::Boolean(v)) => builder.append_value(*v),
            (Sink::Decimal(builder), SqlType::Decimal(d)) => {
                let Cell::Decimal { scale, .. } = self.cell else { unreachable!() };
                let want = u32::from(scale.unsigned_abs());
                let have = u32::from(d.scale().unsigned_abs());
                // A positive Firebird scale (`NUMERIC(9,-2)`) is a multiple of a power of ten: whole.
                let unscaled = if d.scale() > 0 {
                    power_of_ten(have + want).and_then(|f| d.coefficient().checked_mul(f))
                } else {
                    match have.cmp(&want) {
                        std::cmp::Ordering::Equal => Some(d.coefficient()),
                        std::cmp::Ordering::Less => power_of_ten(want - have).and_then(|f| d.coefficient().checked_mul(f)),
                        std::cmp::Ordering::Greater => power_of_ten(have - want).map(|f| d.coefficient() / f),
                    }
                };
                match unscaled {
                    Some(unscaled) => builder.append_value(unscaled),
                    None => return Err(self.unexpected(value)),
                }
            }
            (Sink::Decimal(builder), SqlType::Int128(v)) => builder.append_value(*v),
            (Sink::Decimal(builder), SqlType::Integer(v)) => builder.append_value(i128::from(*v)),
            (Sink::Date(builder), SqlType::Timestamp(t)) => builder.append_value(days_since_epoch(t.date())),
            (Sink::Time(builder), SqlType::Time(t)) => builder.append_value(micros_of_day(*t)),
            (Sink::Time(builder), SqlType::Timestamp(t)) => builder.append_value(micros_of_day(t.time())),
            (Sink::Timestamp(builder), SqlType::Timestamp(t)) => builder.append_value(t.and_utc().timestamp_micros()),
            (Sink::Bytes(builder), SqlType::Octets(bytes) | SqlType::Binary(bytes)) => {
                self.bytes += bytes.len();
                builder.append_value(bytes);
            }
            (Sink::Text(builder), SqlType::Text(text) | SqlType::TextBlob(text)) => {
                self.bytes += text.len();
                builder.append_value(text);
            }
            (Sink::Text(builder), SqlType::Array(_)) => {
                self.bytes += 7;
                builder.append_value("[ARRAY]");
            }
            // Anything else without a typed column: its text form.
            (Sink::Text(builder), other) => {
                let text = crate::conn::cell_text(other).unwrap_or_default();
                self.bytes += text.len();
                builder.append_value(&text);
            }
            _ => return Err(self.unexpected(value)),
        }
        if self.bytes > COLUMN_BYTES_LIMIT {
            return Err(BackendError::new(format!(
                "column {} holds more than 1 GiB in one page; read fewer rows",
                self.name
            )));
        }
        Ok(())
    }

    fn append_null(&mut self) {
        match &mut self.sink {
            Sink::Int(builder) => builder.append_null(),
            Sink::F32(builder) => builder.append_null(),
            Sink::F64(builder) => builder.append_null(),
            Sink::Bool(builder) => builder.append_null(),
            Sink::Decimal(builder) => builder.append_null(),
            Sink::Text(builder) => builder.append_null(),
            Sink::Bytes(builder) => builder.append_null(),
            Sink::Date(builder) => builder.append_null(),
            Sink::Time(builder) => builder.append_null(),
            Sink::Timestamp(builder) => builder.append_null(),
        }
    }

    fn finish(&mut self) -> (ArrayRef, DataType) {
        match &mut self.sink {
            Sink::Int(builder) => (Arc::new(builder.finish()), DataType::Int64),
            Sink::F32(builder) => (Arc::new(builder.finish()), DataType::Float32),
            Sink::F64(builder) => (Arc::new(builder.finish()), DataType::Float64),
            Sink::Bool(builder) => (Arc::new(builder.finish()), DataType::Boolean),
            Sink::Decimal(builder) => {
                let array = builder.finish();
                let data_type = array.data_type().clone();
                (Arc::new(array), data_type)
            }
            Sink::Text(builder) => (Arc::new(builder.finish()), DataType::Utf8),
            Sink::Bytes(builder) => (Arc::new(builder.finish()), DataType::Binary),
            Sink::Date(builder) => (Arc::new(builder.finish()), DataType::Date32),
            Sink::Time(builder) => (Arc::new(builder.finish()), DataType::Time64(TimeUnit::Microsecond)),
            Sink::Timestamp(builder) => (
                Arc::new(builder.finish()),
                DataType::Timestamp(TimeUnit::Microsecond, None),
            ),
        }
    }
}

/// One Arrow builder per result column, filled row by row.
pub(crate) struct Collector {
    columns: Vec<Column>,
    rows: usize,
}

impl Collector {
    pub(crate) fn new(descriptors: &[ColumnDesc], limit: u64) -> Self {
        let capacity = usize::try_from(limit.saturating_add(1)).unwrap_or(INITIAL_ROWS).min(INITIAL_ROWS);
        Self {
            columns: descriptors.iter().map(|desc| Column::new(desc, capacity)).collect(),
            rows: 0,
        }
    }

    pub(crate) fn push_row(&mut self, row: &Row) -> Result<(), BackendError> {
        if row.cols.len() != self.columns.len() {
            return Err(BackendError::new(format!(
                "a row has {} columns, the statement {}",
                row.cols.len(),
                self.columns.len()
            )));
        }
        for (column, value) in self.columns.iter_mut().zip(&row.cols) {
            column.push(&value.value)?;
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
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Date32Type, Decimal128Type, Float32Type, Int64Type, Time64MicrosecondType, TimestampMicrosecondType};
    use chrono::NaiveDateTime;
    use rsfbclient::FixedDecimal;

    fn desc(name: &str, sql_type: u32, sub_type: i16, scale: i16, length: i16) -> ColumnDesc {
        ColumnDesc {
            name: name.into(),
            sql_type,
            sub_type,
            scale,
            length,
            nullable: true,
            ..Default::default()
        }
    }

    fn row(values: Vec<SqlType>) -> Row {
        Row {
            cols: values
                .into_iter()
                .map(|value| rsfbclient::Column::new("C", 0, value))
                .collect(),
        }
    }

    fn stamp(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").unwrap()
    }

    #[test]
    fn labels_print_the_way_create_table_writes_them() {
        let label = |sql_type, sub_type, scale, length| column_label(&desc("C", sql_type, sub_type, scale, length));
        assert_eq!(label(ibase::SQL_SHORT, 0, 0, 2), "SMALLINT");
        assert_eq!(label(ibase::SQL_LONG, 0, 0, 4), "INTEGER");
        assert_eq!(label(ibase::SQL_INT64, 0, 0, 8), "BIGINT");
        assert_eq!(label(ibase::SQL_INT64, 1, -4, 8), "NUMERIC(18,4)");
        assert_eq!(label(ibase::SQL_LONG, 2, -2, 4), "DECIMAL(9,2)");
        assert_eq!(label(ibase::SQL_INT128, 0, 0, 16), "INT128");
        assert_eq!(label(ibase::SQL_INT128, 1, -10, 16), "NUMERIC(38,10)");
        assert_eq!(label(ibase::SQL_VARYING, 4, 0, 120), "VARCHAR(30)");
        assert_eq!(label(ibase::SQL_TEXT, 4, 0, 20), "CHAR(5)");
        assert_eq!(label(ibase::SQL_TEXT, 1, 0, 4), "CHAR(4) CHARACTER SET OCTETS");
        assert_eq!(label(ibase::SQL_VARYING, 0, 0, 20), "VARCHAR(20) CHARACTER SET NONE");
        assert_eq!(label(ibase::SQL_BLOB, 1, 0, 8), "BLOB SUB_TYPE TEXT");
        assert_eq!(label(ibase::SQL_BLOB, 2, 0, 8), "BLOB SUB_TYPE 2");
        assert_eq!(label(ibase::SQL_DEC34, 0, 0, 16), "DECFLOAT(34)");
        assert_eq!(label(ibase::SQL_TIMESTAMP_TZ, 0, 0, 12), "TIMESTAMP WITH TIME ZONE");
        assert_eq!(label(ibase::SQL_DOUBLE, 0, 0, 8), "DOUBLE PRECISION");
    }

    #[test]
    fn rows_become_typed_columns() {
        let metadata = [
            desc("small", ibase::SQL_SHORT, 0, 0, 2),
            desc("n", ibase::SQL_INT64, 1, -3, 8),
            desc("i128", ibase::SQL_INT128, 0, 0, 16),
            desc("n38", ibase::SQL_INT128, 1, -2, 16),
            desc("f", ibase::SQL_FLOAT, 0, 0, 4),
            desc("dt", ibase::SQL_TYPE_DATE, 0, 0, 4),
            desc("t", ibase::SQL_TYPE_TIME, 0, 0, 4),
            desc("ts", ibase::SQL_TIMESTAMP, 0, 0, 8),
            desc("df", ibase::SQL_DEC34, 0, 0, 16),
            desc("s", ibase::SQL_VARYING, 4, 0, 40),
            desc("o", ibase::SQL_VARYING, 1, 0, 10),
            desc("b", ibase::SQL_BLOB, 0, 0, 8),
            desc("bt", ibase::SQL_BLOB, 1, 0, 8),
            desc("arr", ibase::SQL_ARRAY, 0, 0, 8),
            desc("flag", ibase::SQL_BOOLEAN, 0, 0, 1),
        ];
        let mut collector = Collector::new(&metadata, 10);
        collector
            .push_row(&row(vec![
                SqlType::Integer(-32768),
                SqlType::Decimal(FixedDecimal::new(12_345_678, -3)),
                SqlType::Int128(170_141_183_460_469_231_731_687_303_715_884_105_727),
                SqlType::Decimal(FixedDecimal::new(-5, -2)),
                SqlType::Floating(f64::from(1.5_f32)),
                SqlType::Timestamp(stamp("2024-02-29 00:00:00")),
                SqlType::Time(NaiveTime::from_hms_micro_opt(13, 14, 15, 123_400).unwrap()),
                SqlType::Timestamp(stamp("2024-02-29 13:14:15.123400")),
                SqlType::Text("1.234567890123456789012345678901234E+10".into()),
                SqlType::Text("h\u{e9}llo".into()),
                SqlType::Octets(vec![0xDE, 0xAD]),
                SqlType::Binary(vec![1, 2, 3]),
                SqlType::Text("text blob".into()),
                SqlType::Array(rsfbclient_core::ArrayId::from_u64(7)),
                SqlType::Boolean(true),
            ]))
            .unwrap();
        collector.push_row(&row(vec![SqlType::Null; 15])).unwrap();
        let (batch, columns) = collector.finish().unwrap();
        assert_eq!(batch.num_rows(), 2);
        assert_eq!(columns[1].data_type, "NUMERIC(18,3)");
        assert_eq!(columns[0].data_type, "SMALLINT");
        assert_eq!(batch.column(0).as_primitive::<Int64Type>().value(0), -32768);
        let decimal = batch.column(1).as_primitive::<Decimal128Type>();
        assert_eq!((decimal.value(0), decimal.precision(), decimal.scale()), (12_345_678, 19, 3));
        let wide = batch.column(2).as_primitive::<Decimal128Type>();
        assert_eq!((wide.value(0), wide.precision(), wide.scale()), (i128::MAX, 38, 0));
        let n38 = batch.column(3).as_primitive::<Decimal128Type>();
        assert_eq!((n38.value(0), n38.precision(), n38.scale()), (-5, 38, 2));
        assert_eq!(batch.column(4).as_primitive::<Float32Type>().value(0), 1.5);
        assert_eq!(batch.column(5).as_primitive::<Date32Type>().value(0), 19_782);
        assert_eq!(batch.column(6).as_primitive::<Time64MicrosecondType>().value(0), 47_655_123_400);
        assert_eq!(batch.column(7).as_primitive::<TimestampMicrosecondType>().value(0), 1_709_212_455_123_400);
        assert_eq!(batch.column(8).as_string::<i32>().value(0), "1.234567890123456789012345678901234E+10");
        assert_eq!(batch.column(9).as_string::<i32>().value(0), "h\u{e9}llo");
        assert_eq!(batch.column(10).as_binary::<i32>().value(0), [0xDE, 0xAD]);
        assert_eq!(batch.column(11).as_binary::<i32>().value(0), [1, 2, 3]);
        assert_eq!(batch.column(12).as_string::<i32>().value(0), "text blob");
        assert_eq!(batch.column(13).as_string::<i32>().value(0), "[ARRAY]");
        assert!(batch.column(14).as_boolean().value(0));
        for index in 0..15 {
            assert!(batch.column(index).is_null(1), "column {index}");
        }
    }

    /// The widest value of every storage is a valid value of the column's Arrow type: `NUMERIC(18,4)`
    /// holds up to 922337203685477.5807, a number of 19 digits.
    #[test]
    fn the_largest_value_of_each_storage_fits_the_precision_of_its_arrow_column() {
        let metadata = [
            desc("s", ibase::SQL_SHORT, 1, -2, 2),
            desc("i", ibase::SQL_LONG, 1, -2, 4),
            desc("b", ibase::SQL_INT64, 1, -4, 8),
        ];
        let mut collector = Collector::new(&metadata, 10);
        collector
            .push_row(&row(vec![
                SqlType::Decimal(FixedDecimal::new(i128::from(i16::MAX), -2)),
                SqlType::Decimal(FixedDecimal::new(i128::from(i32::MAX), -2)),
                SqlType::Decimal(FixedDecimal::new(i128::from(i64::MAX), -4)),
            ]))
            .unwrap();
        collector
            .push_row(&row(vec![
                SqlType::Decimal(FixedDecimal::new(i128::from(i16::MIN), -2)),
                SqlType::Decimal(FixedDecimal::new(i128::from(i32::MIN), -2)),
                SqlType::Decimal(FixedDecimal::new(i128::from(i64::MIN), -4)),
            ]))
            .unwrap();
        let (batch, columns) = collector.finish().unwrap();
        assert_eq!(columns[2].data_type, "NUMERIC(18,4)", "the label keeps the declared digits");
        for (index, digits) in [(0, 5), (1, 10), (2, 19)] {
            let array = batch.column(index).as_primitive::<Decimal128Type>();
            assert_eq!(array.precision(), digits);
            array.validate_decimal_precision(digits).expect("every value fits");
        }
        assert_eq!(batch.column(2).as_primitive::<Decimal128Type>().value_as_string(0), "922337203685477.5807");
    }

    #[test]
    fn a_value_of_the_wrong_shape_is_an_error_not_a_panic() {
        let mut collector = Collector::new(&[desc("i", ibase::SQL_LONG, 0, 0, 4)], 1);
        assert!(collector.push_row(&row(vec![SqlType::Text("x".into())])).is_err());
        assert!(collector.push_row(&row(vec![])).is_err());
    }

    #[test]
    fn dates_before_1970_and_midnight_are_exact() {
        assert_eq!(days_since_epoch(NaiveDate::from_ymd_opt(1970, 1, 1).unwrap()), 0);
        assert_eq!(days_since_epoch(NaiveDate::from_ymd_opt(1969, 12, 31).unwrap()), -1);
        assert_eq!(days_since_epoch(NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()), 19_782);
        assert_eq!(micros_of_day(NaiveTime::from_hms_opt(0, 0, 0).unwrap()), 0);
    }
}
