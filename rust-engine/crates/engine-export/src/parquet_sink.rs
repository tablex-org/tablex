//! The Parquet writer of [`crate::TableExporter`]: rows go into column builders, a batch of them is handed to the
//! arrow writer, and the writer closes a row group when it holds enough rows or bytes. An export therefore holds one
//! batch plus one row group, never the result.

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::sync::Arc;

use arrow_array::builder::{
    BinaryBuilder, BooleanBuilder, Date32Builder, Decimal128Builder, Float64Builder, Int64Builder, StringBuilder,
    TimestampMicrosecondBuilder,
};
use arrow_array::timezone::Tz;
use arrow_array::types::Date32Type;
use arrow_array::{ArrayRef, RecordBatch};
use arrow_cast::parse::{string_to_datetime, Parser};
use arrow_schema::{DataType, Field, Schema, TimeUnit};
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;

use crate::{ExportCell, ParquetCompression, ParquetType};

/// Rows turned into arrays at a time.
const BATCH_ROWS: usize = 8192;
/// A row group closes at this many rows ...
const ROW_GROUP_ROWS: usize = 65_536;
/// ... or when its encoded size reaches this many bytes.
const ROW_GROUP_BYTES: usize = 64 << 20;

enum Builder {
    Bool(BooleanBuilder),
    Int(Int64Builder),
    Float(Float64Builder),
    Decimal(Decimal128Builder, u8, i8),
    Date(Date32Builder),
    /// A text with no offset is read as UTC.
    Timestamp(TimestampMicrosecondBuilder, Tz),
    Binary(BinaryBuilder),
    Text(StringBuilder),
}

impl Builder {
    fn new(kind: ParquetType) -> Result<(Self, DataType), String> {
        Ok(match kind {
            ParquetType::Bool => (Self::Bool(BooleanBuilder::new()), DataType::Boolean),
            ParquetType::Int64 => (Self::Int(Int64Builder::new()), DataType::Int64),
            ParquetType::Float64 => (Self::Float(Float64Builder::new()), DataType::Float64),
            ParquetType::Decimal { precision, scale } => {
                let data_type = DataType::Decimal128(precision, scale);
                if precision == 0 || precision > 38 || scale < 0 || scale as u8 > precision {
                    return Err(format!("a decimal of precision {precision} and scale {scale} is not supported"));
                }
                (Self::Decimal(Decimal128Builder::new().with_data_type(data_type.clone()), precision, scale), data_type)
            }
            ParquetType::Date => (Self::Date(Date32Builder::new()), DataType::Date32),
            ParquetType::Timestamp { utc } => {
                let zone: Option<Arc<str>> = utc.then(|| Arc::from("UTC"));
                let data_type = DataType::Timestamp(TimeUnit::Microsecond, zone.clone());
                let utc = "+00:00".parse::<Tz>().map_err(|error| error.to_string())?;
                (Self::Timestamp(TimestampMicrosecondBuilder::new().with_data_type(data_type.clone()), utc), data_type)
            }
            ParquetType::Binary => (Self::Binary(BinaryBuilder::new()), DataType::Binary),
            ParquetType::Text => (Self::Text(StringBuilder::new()), DataType::Utf8),
        })
    }

    fn append(&mut self, cell: ExportCell<'_>) -> Result<(), String> {
        let text = match cell {
            ExportCell::Null => return self.append_null(),
            ExportCell::Bool(value) => {
                if let Self::Bool(builder) = self {
                    builder.append_value(value);
                    return Ok(());
                }
                if value { "true" } else { "false" }
            }
            ExportCell::Text(text) | ExportCell::Number(text) => text,
        };
        match self {
            Self::Bool(builder) => match text.trim().to_ascii_lowercase().as_str() {
                "true" | "t" | "1" => builder.append_value(true),
                "false" | "f" | "0" => builder.append_value(false),
                _ => return Err(unreadable(text, "a boolean")),
            },
            Self::Int(builder) => builder.append_value(text.trim().parse().map_err(|_| unreadable(text, "an integer"))?),
            Self::Float(builder) => builder.append_value(text.trim().parse().map_err(|_| unreadable(text, "a number"))?),
            Self::Decimal(builder, precision, scale) => {
                builder.append_value(decimal_units(text, *precision, *scale).ok_or_else(|| unreadable(text, "a decimal that fits its type"))?)
            }
            Self::Date(builder) => builder.append_value(Date32Type::parse(text).ok_or_else(|| unreadable(text, "a date"))?),
            Self::Timestamp(builder, zone) => {
                let moment = string_to_datetime(zone, text.trim()).map_err(|_| unreadable(text, "a timestamp"))?;
                builder.append_value(moment.timestamp_micros())
            }
            Self::Binary(builder) => builder.append_value(bytes_of(text)),
            Self::Text(builder) => builder.append_value(text),
        }
        Ok(())
    }

    fn append_null(&mut self) -> Result<(), String> {
        match self {
            Self::Bool(builder) => builder.append_null(),
            Self::Int(builder) => builder.append_null(),
            Self::Float(builder) => builder.append_null(),
            Self::Decimal(builder, ..) => builder.append_null(),
            Self::Date(builder) => builder.append_null(),
            Self::Timestamp(builder, _) => builder.append_null(),
            Self::Binary(builder) => builder.append_null(),
            Self::Text(builder) => builder.append_null(),
        }
        Ok(())
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Bool(builder) => Arc::new(builder.finish()),
            Self::Int(builder) => Arc::new(builder.finish()),
            Self::Float(builder) => Arc::new(builder.finish()),
            Self::Decimal(builder, ..) => Arc::new(builder.finish()),
            Self::Date(builder) => Arc::new(builder.finish()),
            Self::Timestamp(builder, _) => Arc::new(builder.finish()),
            Self::Binary(builder) => Arc::new(builder.finish()),
            Self::Text(builder) => Arc::new(builder.finish()),
        }
    }
}

fn unreadable(text: &str, wanted: &str) -> String {
    let shown: String = text.chars().take(40).collect();
    format!("{shown:?} is not {wanted}")
}

/// The bytes a binary cell stands for: `0x` or `\x` and hex digits as the grid shows them, else the text itself.
fn bytes_of(text: &str) -> Vec<u8> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("\\x")).filter(|digits| digits.len() % 2 == 0);
    match digits.and_then(|digits| {
        digits
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect::<Option<Vec<u8>>>()
    }) {
        Some(bytes) => bytes,
        None => text.as_bytes().to_vec(),
    }
}

/// `text` as the whole number of `10^-scale` units it stands for, when it is a plain decimal that has at most `scale`
/// meaningful fraction digits and fits `precision` digits: nothing is ever rounded.
fn decimal_units(text: &str, precision: u8, scale: i8) -> Option<i128> {
    let text = text.trim();
    let (negative, unsigned) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if (whole.is_empty() && fraction.is_empty()) || !whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let scale = scale as usize;
    let kept = fraction.trim_end_matches('0');
    if kept.len() > scale {
        return None;
    }
    let mut units: i128 = 0;
    for byte in whole.bytes().chain(kept.bytes()).chain(std::iter::repeat_n(b'0', scale - kept.len())) {
        units = units.checked_mul(10)?.checked_add(i128::from(byte - b'0'))?;
    }
    (units < 10_i128.pow(u32::from(precision))).then_some(if negative { -units } else { units })
}

pub(crate) struct ParquetSink {
    writer: ArrowWriter<BufWriter<File>>,
    schema: Arc<Schema>,
    builders: Vec<Builder>,
    names: Vec<String>,
    pending: usize,
}

impl ParquetSink {
    pub(crate) fn create(path: &Path, columns: &[(String, ParquetType)], compression: ParquetCompression) -> Result<Self, String> {
        if columns.is_empty() {
            return Err("a Parquet file needs at least one column".to_string());
        }
        let mut builders = Vec::with_capacity(columns.len());
        let mut fields = Vec::with_capacity(columns.len());
        for (name, kind) in columns {
            let (builder, data_type) = Builder::new(*kind).map_err(|error| format!("column {name:?}: {error}"))?;
            builders.push(builder);
            fields.push(Field::new(name, data_type, true));
        }
        let schema = Arc::new(Schema::new(fields));
        let properties = WriterProperties::builder()
            .set_compression(match compression {
                ParquetCompression::Snappy => Compression::SNAPPY,
                ParquetCompression::None => Compression::UNCOMPRESSED,
            })
            .set_max_row_group_row_count(Some(ROW_GROUP_ROWS))
            .set_max_row_group_bytes(Some(ROW_GROUP_BYTES))
            .build();
        let file = File::create(path).map_err(|error| error.to_string())?;
        let writer = ArrowWriter::try_new(BufWriter::new(file), schema.clone(), Some(properties)).map_err(|error| error.to_string())?;
        Ok(Self {
            writer,
            schema,
            builders,
            names: columns.iter().map(|(name, _)| name.clone()).collect(),
            pending: 0,
        })
    }

    pub(crate) fn write_cells(&mut self, row: &[ExportCell<'_>]) -> Result<(), String> {
        for (index, builder) in self.builders.iter_mut().enumerate() {
            let cell = row.get(index).copied().unwrap_or(ExportCell::Null);
            builder.append(cell).map_err(|error| format!("column {:?}: {error}", self.names[index]))?;
        }
        self.pending += 1;
        if self.pending >= BATCH_ROWS {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> Result<(), String> {
        if self.pending == 0 {
            return Ok(());
        }
        let arrays = self.builders.iter_mut().map(Builder::finish).collect();
        let batch = RecordBatch::try_new(self.schema.clone(), arrays).map_err(|error| error.to_string())?;
        self.pending = 0;
        self.writer.write(&batch).map_err(|error| error.to_string())
    }

    pub(crate) fn finish(mut self) -> Result<(), String> {
        self.flush_batch()?;
        self.writer.close().map(|_| ()).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExportDialect, ExportFormat, TableExporter};
    use arrow_array::cast::AsArray;
    use arrow_array::types::{Decimal128Type, Float64Type, Int64Type, TimestampMicrosecondType};
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("engine-export-{}-{name}", std::process::id()))
    }

    fn typed() -> Vec<(String, ParquetType)> {
        vec![
            ("b".into(), ParquetType::Bool),
            ("i".into(), ParquetType::Int64),
            ("f".into(), ParquetType::Float64),
            ("d".into(), ParquetType::Decimal { precision: 10, scale: 2 }),
            ("dt".into(), ParquetType::Date),
            ("ts".into(), ParquetType::Timestamp { utc: false }),
            ("tz".into(), ParquetType::Timestamp { utc: true }),
            ("bin".into(), ParquetType::Binary),
            ("j".into(), ParquetType::Text),
        ]
    }

    fn read(path: &std::path::Path) -> (Schema, Vec<RecordBatch>, parquet::file::metadata::ParquetMetaData) {
        let builder = ParquetRecordBatchReaderBuilder::try_new(File::open(path).unwrap()).unwrap();
        let schema = builder.schema().as_ref().clone();
        let metadata = builder.metadata().as_ref().clone();
        (schema, builder.build().unwrap().map(|batch| batch.unwrap()).collect(), metadata)
    }

    #[test]
    fn every_type_is_written_with_its_type_and_values_and_nulls_are_kept() {
        let path = temp("types.parquet");
        let mut exporter = TableExporter::create_parquet(&path, typed(), ParquetCompression::Snappy).unwrap();
        exporter
            .write_cells(&[
                ExportCell::Bool(true),
                ExportCell::Number("-9223372036854775808"),
                ExportCell::Number("1.5e3"),
                ExportCell::Number("-12345678.90"),
                ExportCell::Text("2024-02-29"),
                ExportCell::Text("2024-02-29 13:14:15.123456"),
                ExportCell::Text("2024-02-29 13:14:15.5+02"),
                ExportCell::Text("0xdeadBEEF"),
                ExportCell::Text(r#"{"a": [1, "x"]}"#),
            ])
            .unwrap();
        exporter.write_cells(&[ExportCell::Null; 9]).unwrap();
        exporter
            .write_cells(&[
                ExportCell::Text("f"),
                ExportCell::Text("7"),
                ExportCell::Text("NaN"),
                ExportCell::Text("0.5"),
                ExportCell::Text("1969-12-31"),
                ExportCell::Text("1969-12-31T23:59:59Z"),
                ExportCell::Text("1970-01-01 00:00:00+00:00"),
                ExportCell::Text("plain"),
                ExportCell::Text("naïve \"é\" 日本"),
            ])
            .unwrap();
        assert_eq!(exporter.finish().unwrap(), 3);

        let (schema, batches, metadata) = read(&path);
        let types: Vec<_> = schema.fields().iter().map(|field| field.data_type().clone()).collect();
        assert_eq!(
            types,
            [
                DataType::Boolean,
                DataType::Int64,
                DataType::Float64,
                DataType::Decimal128(10, 2),
                DataType::Date32,
                DataType::Timestamp(TimeUnit::Microsecond, None),
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                DataType::Binary,
                DataType::Utf8,
            ]
        );
        assert_eq!(metadata.file_metadata().num_rows(), 3);
        let batch = &batches[0];
        assert_eq!(batch.num_rows(), 3);
        assert!(batch.columns().iter().all(|column| column.is_null(1)), "the NULL row stays NULL in every column");
        assert!(batch.column(0).as_boolean().value(0) && !batch.column(0).as_boolean().value(2));
        assert_eq!(batch.column(1).as_primitive::<Int64Type>().value(0), i64::MIN);
        assert_eq!(batch.column(1).as_primitive::<Int64Type>().value(2), 7);
        assert_eq!(batch.column(2).as_primitive::<Float64Type>().value(0), 1500.0);
        assert!(batch.column(2).as_primitive::<Float64Type>().value(2).is_nan());
        let decimals = batch.column(3).as_primitive::<Decimal128Type>();
        assert_eq!((decimals.value(0), decimals.value(2)), (-1_234_567_890, 50));
        // 2024-02-29 is day 19782 of the epoch; 1969-12-31 is -1.
        let days = batch.column(4).as_primitive::<arrow_array::types::Date32Type>();
        assert_eq!((days.value(0), days.value(2)), (19782, -1));
        let naive = batch.column(5).as_primitive::<TimestampMicrosecondType>();
        assert_eq!(naive.value(0), 19782 * 86_400_000_000 + (13 * 3600 + 14 * 60 + 15) * 1_000_000 + 123_456);
        assert_eq!(naive.value(2), -1_000_000);
        let instant = batch.column(6).as_primitive::<TimestampMicrosecondType>();
        // 13:14:15.5 at +02:00 is 11:14:15.5 UTC.
        assert_eq!(instant.value(0), 19782 * 86_400_000_000 + (11 * 3600 + 14 * 60 + 15) * 1_000_000 + 500_000);
        assert_eq!(instant.value(2), 0);
        assert_eq!(batch.column(7).as_binary::<i32>().value(0), [0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(batch.column(7).as_binary::<i32>().value(2), b"plain");
        assert_eq!(batch.column(8).as_string::<i32>().value(0), r#"{"a": [1, "x"]}"#);
        assert_eq!(batch.column(8).as_string::<i32>().value(2), "naïve \"é\" 日本");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_value_the_type_cannot_hold_is_an_error_naming_the_column_not_a_rounded_value() {
        let path = temp("bad.parquet");
        let mut exporter = TableExporter::create_parquet(&path, typed(), ParquetCompression::None).unwrap();
        let row = |index: usize, text: &'static str| {
            let mut cells = [ExportCell::Null; 9];
            cells[index] = ExportCell::Text(text);
            cells
        };
        for (index, text) in [(1, "1.5"), (3, "1.234"), (3, "123456789.00"), (4, "soon"), (6, "yesterday"), (0, "maybe")] {
            let error = exporter.write_cells(&row(index, text)).unwrap_err();
            assert!(error.contains(&format!("{:?}", typed()[index].0)), "{error}");
        }
        drop(exporter);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn an_export_streams_in_row_groups_and_compression_is_the_one_asked_for() {
        use parquet::basic::Compression as Codec;
        for (compression, expected) in [
            (ParquetCompression::Snappy, Codec::SNAPPY),
            (ParquetCompression::None, Codec::UNCOMPRESSED),
        ] {
            let path = temp(&format!("groups-{compression:?}.parquet"));
            let mut exporter = TableExporter::create_parquet(
                &path,
                vec![("id".into(), ParquetType::Int64), ("name".into(), ParquetType::Text)],
                compression,
            )
            .unwrap();
            let total = ROW_GROUP_ROWS * 2 + 17;
            for id in 0..total {
                let number = id.to_string();
                exporter.write_cells(&[ExportCell::Number(&number), ExportCell::Text("some text, repeated")]).unwrap();
            }
            assert_eq!(exporter.finish().unwrap(), total);
            let (_, batches, metadata) = read(&path);
            assert_eq!(metadata.num_row_groups(), 3, "{compression:?}");
            assert_eq!(metadata.row_group(0).column(0).compression(), expected);
            assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), total);
            let last = batches.last().unwrap();
            assert_eq!(last.column(0).as_primitive::<Int64Type>().value(last.num_rows() - 1), total as i64 - 1);
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn rows_given_as_text_make_a_file_of_text_columns_and_the_word_null_is_a_null() {
        let path = temp("text.parquet");
        let mut exporter =
            TableExporter::create(&path, ExportFormat::Parquet, ExportDialect::Postgres, "t".into(), vec!["a".into(), "b".into()]).unwrap();
        exporter.write_rows(&[vec!["1".into(), "null".into()], vec!["x".into(), "y".into()]]).unwrap();
        assert_eq!(exporter.finish().unwrap(), 2);
        let (schema, batches, _) = read(&path);
        assert!(schema.fields().iter().all(|field| field.data_type() == &DataType::Utf8));
        assert!(batches[0].column(1).is_null(0));
        assert_eq!(batches[0].column(0).as_string::<i32>().value(1), "x");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn decimals_are_exact_or_refused() {
        assert_eq!(decimal_units("12.30", 5, 2), Some(1230));
        assert_eq!(decimal_units("12.3", 5, 2), Some(1230));
        assert_eq!(decimal_units("-0.05", 5, 2), Some(-5));
        assert_eq!(decimal_units("+7", 5, 0), Some(7));
        assert_eq!(decimal_units("1.20", 5, 1), Some(12), "a trailing zero beyond the scale is no loss");
        assert_eq!(decimal_units("1.25", 5, 1), None);
        assert_eq!(decimal_units("100000", 5, 0), None);
        assert_eq!(decimal_units("1e3", 5, 0), None);
        assert_eq!(decimal_units("", 5, 0), None);
        assert_eq!(decimal_units(".", 5, 0), None);
    }

    #[test]
    fn a_file_without_columns_is_refused() {
        let path = temp("none.parquet");
        assert!(TableExporter::create_parquet(&path, vec![], ParquetCompression::Snappy).is_err());
        let _ = std::fs::remove_file(path);
    }
}
