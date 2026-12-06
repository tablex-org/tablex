//! Db2 values -> Arrow columns, with no per-cell allocation for fixed-width types.
//!
//! One Arrow builder per result column, chosen from the column's SQL type. `engine-drda` hands
//! each row to a visitor as borrowed [`Value`]s, and a cell is written straight into its builder:
//!
//! * `SMALLINT`, `INTEGER`, `BIGINT` are `Int64`, `REAL` is `Float32`, `DOUBLE` `Float64`,
//!   `BOOLEAN` (Db2 11.5.1 and later) `Boolean`;
//! * `DECIMAL(p, s)` is `Decimal128(p, s)`, exact (at most 31 digits);
//! * `DECFLOAT(16|34)` is `Utf8`, the scientific string of IEEE 754-2008 (`1.5`, `1E+3`, `NaN`,
//!   `Infinity`): a decimal float has an exponent and special values `Decimal128` cannot hold;
//! * `DATE` is `Date32`, `TIME` is `Time64(microsecond)`, `TIMESTAMP(0..6)` is
//!   `Timestamp(microsecond)` without a zone; `TIMESTAMP(7..12)` is `Utf8`
//!   (`2024-02-29 13:14:15.123456789012`): Arrow has no picosecond unit and the text keeps every digit;
//! * `CHAR`, `VARCHAR`, `LONG VARCHAR`, `GRAPHIC`, `VARGRAPHIC`, `CLOB`, `DBCLOB` and `XML` are `Utf8`
//!   (a CHAR keeps its blank padding, as Db2 returns it);
//! * `BINARY`, `VARBINARY`, `BLOB` and the character types `FOR BIT DATA` are `Binary`.
//!
//! The Db2 type name (`DECIMAL(10,2)`, `VARCHAR(30)`) rides along as the column's native type (page
//! column `type` and the Arrow field metadata [`NATIVE_TYPE_KEY`]).

use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Date32Builder, Decimal128Builder, Float32Builder, Float64Builder, Int64Builder,
    StringBuilder, Time64MicrosecondBuilder, TimestampMicrosecondBuilder,
};
use arrow_array::{Array, ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use engine_drda::{Column as DrdaColumn, SqlType, Value};
use engine_driver_kit::api::PageColumn;
use engine_driver_kit::{batch_with_row_count, BackendError};
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

/// Arrow field metadata key carrying the Db2 type name.
pub(crate) const NATIVE_TYPE_KEY: &str = "tablex.native_type";
/// No text or binary column of a page may hold more than this; `i32` offsets address 2 GiB.
const COLUMN_BYTES_LIMIT: usize = 1 << 30;
const INITIAL_ROWS: usize = 256;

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

fn cell_of(sql_type: &SqlType) -> Cell {
    match sql_type {
        SqlType::SmallInt | SqlType::Integer | SqlType::BigInt => Cell::Int,
        SqlType::Real => Cell::Float32,
        SqlType::Double => Cell::Float64,
        SqlType::Boolean => Cell::Bool,
        SqlType::Decimal { precision, scale } => Cell::Decimal {
            precision: (*precision).clamp(1, 38),
            scale: i8::try_from(*scale).unwrap_or(0),
        },
        SqlType::Date => Cell::Date,
        SqlType::Time => Cell::Time,
        SqlType::Timestamp { precision } if *precision <= 6 => Cell::Timestamp,
        SqlType::Binary { .. } | SqlType::VarBinary { .. } | SqlType::Blob { .. } => Cell::Bytes,
        SqlType::Char { bit_data: true, .. } | SqlType::VarChar { bit_data: true, .. } => Cell::Bytes,
        _ => Cell::Text,
    }
}

/// The type name shown for a result column, as `CREATE TABLE` writes it.
pub(crate) fn column_label(sql_type: &SqlType) -> String {
    let bit = |bit_data: &bool| if *bit_data { " FOR BIT DATA" } else { "" };
    match sql_type {
        SqlType::SmallInt => "SMALLINT".into(),
        SqlType::Integer => "INTEGER".into(),
        SqlType::BigInt => "BIGINT".into(),
        SqlType::Real => "REAL".into(),
        SqlType::Double => "DOUBLE".into(),
        SqlType::Decimal { precision, scale } => format!("DECIMAL({precision},{scale})"),
        SqlType::DecFloat { digits } => format!("DECFLOAT({digits})"),
        SqlType::Char { length, bit_data } => format!("CHAR({length}){}", bit(bit_data)),
        SqlType::VarChar { length, bit_data } => format!("VARCHAR({length}){}", bit(bit_data)),
        SqlType::LongVarChar => "LONG VARCHAR".into(),
        SqlType::Graphic { length } => format!("GRAPHIC({length})"),
        SqlType::VarGraphic { length } => format!("VARGRAPHIC({length})"),
        SqlType::LongVarGraphic => "LONG VARGRAPHIC".into(),
        SqlType::Binary { length } => format!("BINARY({length})"),
        SqlType::VarBinary { length } => format!("VARBINARY({length})"),
        SqlType::Date => "DATE".into(),
        SqlType::Time => "TIME".into(),
        SqlType::Timestamp { precision } => format!("TIMESTAMP({precision})"),
        SqlType::Boolean => "BOOLEAN".into(),
        SqlType::Xml => "XML".into(),
        SqlType::Blob { length } => format!("BLOB({length})"),
        SqlType::Clob { length } => format!("CLOB({length})"),
        SqlType::Dbclob { length } => format!("DBCLOB({length})"),
        SqlType::Other(code) => format!("TYPE {code}"),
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
    /// Reused for the cells that are written through `Display`.
    scratch: String,
}

fn power_of_ten(exponent: u32) -> Option<i128> {
    10_i128.checked_pow(exponent)
}

impl Column {
    fn new(meta: &DrdaColumn, capacity: usize) -> Self {
        let cell = cell_of(&meta.sql_type);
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
            label: column_label(&meta.sql_type),
            name: meta.name.clone(),
            bytes: 0,
            scratch: String::new(),
        }
    }

    fn unexpected(&self, value: &Value<'_>) -> BackendError {
        BackendError::new(format!("column {} ({}): unexpected value {value:?}", self.name, self.label))
    }

    fn push(&mut self, value: &Value<'_>) -> Result<(), BackendError> {
        let null = value.is_null();
        match (&mut self.sink, value) {
            (Sink::Int(builder), Value::SmallInt(v)) => builder.append_value(i64::from(*v)),
            (Sink::Int(builder), Value::Int(v)) => builder.append_value(i64::from(*v)),
            (Sink::Int(builder), Value::BigInt(v)) => builder.append_value(*v),
            (Sink::F32(builder), Value::Real(v)) => builder.append_value(*v),
            (Sink::F64(builder), Value::Double(v)) => builder.append_value(*v),
            (Sink::F64(builder), Value::Real(v)) => builder.append_value(f64::from(*v)),
            (Sink::Bool(builder), Value::Bool(v)) => builder.append_value(*v),
            (Sink::Decimal(builder), Value::Decimal(d)) => {
                let Cell::Decimal { scale, .. } = self.cell else { unreachable!() };
                let want = u32::from(scale.unsigned_abs());
                let have = u32::from(d.scale);
                let unscaled = match have.cmp(&want) {
                    std::cmp::Ordering::Equal => Some(d.unscaled),
                    std::cmp::Ordering::Less => power_of_ten(want - have).and_then(|f| d.unscaled.checked_mul(f)),
                    std::cmp::Ordering::Greater => power_of_ten(have - want).map(|f| d.unscaled / f),
                };
                match unscaled {
                    Some(unscaled) => builder.append_value(unscaled),
                    None => return Err(self.unexpected(value)),
                }
            }
            (Sink::Date(builder), Value::Date(d)) => builder.append_value(d.days_since_unix_epoch()),
            (Sink::Time(builder), Value::Time(t)) => builder.append_value(i64::from(t.seconds_of_day()) * 1_000_000),
            (Sink::Timestamp(builder), Value::Timestamp(t)) => builder.append_value(t.unix_micros()),
            (Sink::Bytes(builder), Value::Bytes(bytes)) => {
                self.bytes += bytes.len();
                builder.append_value(bytes);
            }
            (Sink::Bytes(builder), Value::Text(text)) => {
                self.bytes += text.len();
                builder.append_value(text.as_bytes());
            }
            (Sink::Text(builder), Value::Text(text)) => {
                self.bytes += text.len();
                builder.append_value(text);
            }
            // DECFLOAT, the long timestamps and anything else without a typed column: its text form.
            (Sink::Text(builder), other) if !null => {
                self.scratch.clear();
                let _ = write!(self.scratch, "{other}");
                self.bytes += self.scratch.len();
                builder.append_value(&self.scratch);
            }
            (_, Value::Null) => self.append_null(),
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
    pub(crate) fn new(metadata: &[DrdaColumn], limit: u64) -> Self {
        let capacity = usize::try_from(limit.saturating_add(1)).unwrap_or(INITIAL_ROWS).min(INITIAL_ROWS);
        Self {
            columns: metadata.iter().map(|meta| Column::new(meta, capacity)).collect(),
            rows: 0,
        }
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    pub(crate) fn push_row(&mut self, row: &[Value<'_>]) -> Result<(), BackendError> {
        for (column, value) in self.columns.iter_mut().zip(row) {
            column.push(value)?;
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
    use arrow_array::types::{Date32Type, Decimal128Type, Int64Type, Time64MicrosecondType, TimestampMicrosecondType};
    use engine_drda::{Date, DecFloat, DecFloatKind, Decimal, Time, Timestamp};

    fn column(name: &str, sql_type: SqlType) -> DrdaColumn {
        DrdaColumn {
            name: name.into(),
            sql_type,
            nullable: true,
        }
    }

    #[test]
    fn labels_print_the_way_create_table_writes_them() {
        assert_eq!(column_label(&SqlType::Decimal { precision: 10, scale: 2 }), "DECIMAL(10,2)");
        assert_eq!(column_label(&SqlType::VarChar { length: 30, bit_data: true }), "VARCHAR(30) FOR BIT DATA");
        assert_eq!(column_label(&SqlType::Timestamp { precision: 12 }), "TIMESTAMP(12)");
        assert_eq!(column_label(&SqlType::Blob { length: 1_048_576 }), "BLOB(1048576)");
    }

    #[test]
    fn rows_become_typed_columns() {
        let metadata = [
            column("i", SqlType::Integer),
            column("d", SqlType::Decimal { precision: 12, scale: 3 }),
            column("dt", SqlType::Date),
            column("t", SqlType::Time),
            column("ts", SqlType::Timestamp { precision: 6 }),
            column("long_ts", SqlType::Timestamp { precision: 12 }),
            column("f", SqlType::DecFloat { digits: 34 }),
            column("s", SqlType::VarChar { length: 10, bit_data: false }),
            column("b", SqlType::VarChar { length: 10, bit_data: true }),
        ];
        let mut collector = Collector::new(&metadata, 10);
        let date = Date { year: 2024, month: 2, day: 29 };
        let time = Time { hour: 13, minute: 14, second: 15 };
        let stamp = |precision: u8, picos: u64| Timestamp { date, time, picos, precision };
        collector
            .push_row(&[
                Value::Int(7),
                Value::Decimal(Decimal { unscaled: 12_345_678, scale: 3 }),
                Value::Date(date),
                Value::Time(time),
                Value::Timestamp(stamp(6, 123_456_000_000)),
                Value::Timestamp(stamp(12, 123_456_789_012)),
                Value::DecFloat(DecFloat { negative: false, kind: DecFloatKind::Finite, coefficient: 15, exponent: -1 }),
                Value::Text("héllo".into()),
                Value::Bytes(&[1, 2]),
            ])
            .unwrap();
        collector.push_row(&std::array::from_fn::<_, 9, _>(|_| Value::Null)).unwrap();
        let (batch, columns) = collector.finish().unwrap();
        assert_eq!(batch.num_rows(), 2);
        assert_eq!(columns[1].data_type, "DECIMAL(12,3)");
        assert_eq!(batch.column(0).as_primitive::<Int64Type>().value(0), 7);
        let decimal = batch.column(1).as_primitive::<Decimal128Type>();
        assert_eq!((decimal.value(0), decimal.precision(), decimal.scale()), (12_345_678, 12, 3));
        assert_eq!(batch.column(2).as_primitive::<Date32Type>().value(0), 19_782);
        assert_eq!(batch.column(3).as_primitive::<Time64MicrosecondType>().value(0), 47_655_000_000);
        assert_eq!(batch.column(4).as_primitive::<TimestampMicrosecondType>().value(0), 1_709_212_455_123_456);
        assert_eq!(batch.column(5).as_string::<i32>().value(0), "2024-02-29 13:14:15.123456789012");
        assert_eq!(batch.column(6).as_string::<i32>().value(0), "1.5");
        assert_eq!(batch.column(7).as_string::<i32>().value(0), "héllo");
        assert_eq!(batch.column(8).as_binary::<i32>().value(0), [1, 2]);
        for index in 0..9 {
            assert!(batch.column(index).is_null(1), "column {index}");
        }
    }

    #[test]
    fn a_value_of_the_wrong_shape_is_an_error_not_a_panic() {
        let mut collector = Collector::new(&[column("i", SqlType::Integer)], 1);
        assert!(collector.push_row(&[Value::Text("x".into())]).is_err());
    }
}
