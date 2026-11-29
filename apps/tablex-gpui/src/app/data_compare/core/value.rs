//! A cell as bytes that compare: the same value on two servers gives the same bytes whatever the types are called there.
//!
//! A page is encoded once, column by column, into two arenas (the keys and the cells) with a list of ends, so comparing a row of
//! one side with a row of the other is slice equality and nothing is allocated per cell. A cell is a tag byte (`0` NULL, `1` the
//! value in the form of its [`Kind`], `2` the text of a value the kind could not read) and its payload:
//!
//! * `Number`: integers, decimals and booleans as one canonical decimal, `mantissa (i128) · exponent (i8)` with the trailing zeros
//!   of the mantissa moved into the exponent, so `1`, `1.00` and `true` agree;
//! * `Float`: the `f64` bits with `-0` as `0` and every NaN as one NaN; where one side is a 32-bit float both are rounded to 32 bits;
//! * `Instant`: microseconds since the epoch (a naive timestamp is its wall clock, a zoned one is UTC, a date is its midnight);
//! * `Text`: the UTF-8 bytes (a `CHAR` column without its trailing spaces);
//! * `Bytes`, `Uuid` (16 bytes, from bytes or from text with or without dashes).
//!
//! A key is the same value in a form whose byte order is the value order (see [`encode_key`]).

use std::fmt::Write as _;

use arrow_array::cast::AsArray;
use arrow_array::types::{Date32Type, Date64Type, Time32MillisecondType, Time32SecondType, Time64MicrosecondType, Time64NanosecondType, TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType, TimestampSecondType};
use arrow_array::{Array, ArrayRef, BooleanArray, Decimal128Array, FixedSizeBinaryArray, LargeStringArray, RecordBatch, StringArray, StringViewArray};
use arrow_schema::{DataType, TimeUnit};
use engine_driver_api::PageColumn;

use super::{CompareError, Kind, Plan, Side};
use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};

const NULL: u8 = 0;
const VALUE: u8 = 1;
const TEXT: u8 = 2;

/// One column of a page, read the way its [`Kind`] needs.
enum Src<'a> {
    I8(&'a [i8]),
    I16(&'a [i16]),
    I32(&'a [i32]),
    I64(&'a [i64]),
    U8(&'a [u8]),
    U16(&'a [u16]),
    U32(&'a [u32]),
    U64(&'a [u64]),
    F32(&'a [f32]),
    F64(&'a [f64]),
    Bool(&'a BooleanArray),
    Dec(&'a [i128], i8),
    /// Microseconds = value * `mul` / `div`.
    Instant(&'a [i64], i64, i64),
    /// The same for a 32-bit value (a date, a time of day).
    Instant32(&'a [i32], i64),
    Utf8(&'a StringArray),
    LargeUtf8(&'a LargeStringArray),
    Utf8View(&'a StringViewArray),
    Bin(&'a dyn Array),
    Fixed(&'a FixedSizeBinaryArray),
    /// Everything else, as the grid shows it.
    Display(ArrowCellReader<'a>),
}

struct Col<'a> {
    array: &'a dyn Array,
    src: Src<'a>,
    kind: Kind,
    /// How a value that is not a string is written as text, built once per page (text compare, a number that cannot be read).
    reader: Option<ArrowCellReader<'a>>,
    /// Every value of the column is NULL (the array has the null type).
    all_null: bool,
}

impl<'a> Col<'a> {
    fn new(array: &'a dyn Array, kind: Kind) -> Self {
        let src = match array.data_type() {
            DataType::Int8 => Src::I8(array.as_primitive::<arrow_array::types::Int8Type>().values()),
            DataType::Int16 => Src::I16(array.as_primitive::<arrow_array::types::Int16Type>().values()),
            DataType::Int32 => Src::I32(array.as_primitive::<arrow_array::types::Int32Type>().values()),
            DataType::Int64 => Src::I64(array.as_primitive::<arrow_array::types::Int64Type>().values()),
            DataType::UInt8 => Src::U8(array.as_primitive::<arrow_array::types::UInt8Type>().values()),
            DataType::UInt16 => Src::U16(array.as_primitive::<arrow_array::types::UInt16Type>().values()),
            DataType::UInt32 => Src::U32(array.as_primitive::<arrow_array::types::UInt32Type>().values()),
            DataType::UInt64 => Src::U64(array.as_primitive::<arrow_array::types::UInt64Type>().values()),
            DataType::Float32 => Src::F32(array.as_primitive::<arrow_array::types::Float32Type>().values()),
            DataType::Float64 => Src::F64(array.as_primitive::<arrow_array::types::Float64Type>().values()),
            DataType::Boolean => Src::Bool(array.as_boolean()),
            DataType::Decimal128(_, scale) => match array.as_any().downcast_ref::<Decimal128Array>() {
                Some(values) => Src::Dec(values.values(), *scale),
                None => Src::Display(ArrowCellReader::new(array, BinaryDisplay::Hex)),
            },
            DataType::Timestamp(unit, _) => match unit {
                TimeUnit::Second => Src::Instant(array.as_primitive::<TimestampSecondType>().values(), 1_000_000, 1),
                TimeUnit::Millisecond => Src::Instant(array.as_primitive::<TimestampMillisecondType>().values(), 1_000, 1),
                TimeUnit::Microsecond => Src::Instant(array.as_primitive::<TimestampMicrosecondType>().values(), 1, 1),
                TimeUnit::Nanosecond => Src::Instant(array.as_primitive::<TimestampNanosecondType>().values(), 1, 1_000),
            },
            DataType::Date32 => Src::Instant32(array.as_primitive::<Date32Type>().values(), 86_400_000_000),
            DataType::Date64 => Src::Instant(array.as_primitive::<Date64Type>().values(), 1_000, 1),
            DataType::Time32(TimeUnit::Second) => Src::Instant32(array.as_primitive::<Time32SecondType>().values(), 1_000_000),
            DataType::Time32(_) => Src::Instant32(array.as_primitive::<Time32MillisecondType>().values(), 1_000),
            DataType::Time64(TimeUnit::Nanosecond) => Src::Instant(array.as_primitive::<Time64NanosecondType>().values(), 1, 1_000),
            DataType::Time64(_) => Src::Instant(array.as_primitive::<Time64MicrosecondType>().values(), 1, 1),
            DataType::Utf8 => Src::Utf8(array.as_string::<i32>()),
            DataType::LargeUtf8 => Src::LargeUtf8(array.as_string::<i64>()),
            DataType::Utf8View => Src::Utf8View(array.as_string_view()),
            DataType::Binary | DataType::LargeBinary | DataType::BinaryView => Src::Bin(array),
            DataType::FixedSizeBinary(_) => Src::Fixed(array.as_fixed_size_binary()),
            _ => Src::Display(ArrowCellReader::new(array, BinaryDisplay::Hex)),
        };
        let text_wanted = matches!(kind, Kind::Text | Kind::Uuid) && matches!(array.data_type(), DataType::Binary | DataType::LargeBinary | DataType::BinaryView | DataType::FixedSizeBinary(_) | DataType::Boolean | DataType::Date32 | DataType::Date64 | DataType::Timestamp(..) | DataType::Time32(_) | DataType::Time64(_) | DataType::Decimal128(..) | DataType::Float32 | DataType::Float64 | DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 | DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64);
        let reader = text_wanted.then(|| ArrowCellReader::new(array, BinaryDisplay::Hex));
        Self { array, src, kind, reader, all_null: matches!(array.data_type(), DataType::Null) }
    }

    fn is_null(&self, row: usize) -> bool {
        if self.all_null {
            return true;
        }
        match &self.src {
            Src::Display(reader) => reader.is_null(row),
            _ => self.array.is_null(row),
        }
    }

    /// The value as `(mantissa, exponent)`, when the column is a number (or a text that reads as one).
    fn number(&self, row: usize) -> Option<(i128, i8)> {
        Some(match &self.src {
            Src::I8(v) => (i128::from(v[row]), 0),
            Src::I16(v) => (i128::from(v[row]), 0),
            Src::I32(v) => (i128::from(v[row]), 0),
            Src::I64(v) => (i128::from(v[row]), 0),
            Src::U8(v) => (i128::from(v[row]), 0),
            Src::U16(v) => (i128::from(v[row]), 0),
            Src::U32(v) => (i128::from(v[row]), 0),
            Src::U64(v) => (i128::from(v[row]), 0),
            Src::Bool(v) => (i128::from(v.value(row)), 0),
            Src::Dec(v, scale) => (v[row], -*scale),
            Src::F32(_) | Src::F64(_) => parse_decimal(&self.float_text(row))?,
            Src::Utf8(_) | Src::LargeUtf8(_) | Src::Utf8View(_) => parse_decimal(self.str_value(row)?)?,
            Src::Display(reader) => {
                let mut buffer = String::new();
                parse_decimal(reader.text(row, &mut buffer))?
            }
            _ => return None,
        })
    }

    fn float_text(&self, row: usize) -> String {
        match &self.src {
            Src::F32(v) => v[row].to_string(),
            Src::F64(v) => v[row].to_string(),
            _ => String::new(),
        }
    }

    fn float(&self, row: usize, narrow: bool) -> Option<f64> {
        let value = match &self.src {
            Src::F32(v) => f64::from(v[row]),
            Src::F64(v) => v[row],
            Src::Utf8(_) | Src::LargeUtf8(_) | Src::Utf8View(_) => self.str_value(row)?.trim().parse::<f64>().ok()?,
            Src::Display(reader) => {
                let mut buffer = String::new();
                reader.text(row, &mut buffer).trim().parse::<f64>().ok()?
            }
            _ => {
                let (mantissa, exponent) = self.number(row)?;
                mantissa as f64 * 10f64.powi(i32::from(exponent))
            }
        };
        Some(canonical_float(if narrow { f64::from(value as f32) } else { value }))
    }

    fn instant(&self, row: usize) -> Option<i64> {
        match &self.src {
            Src::Instant(v, mul, div) => Some(if *div == 1 { v[row].saturating_mul(*mul) } else { v[row].div_euclid(*div) }),
            Src::Instant32(v, mul) => Some(i64::from(v[row]).saturating_mul(*mul)),
            _ => None,
        }
    }

    fn str_value(&self, row: usize) -> Option<&str> {
        match &self.src {
            Src::Utf8(v) => Some(v.value(row)),
            Src::LargeUtf8(v) => Some(v.value(row)),
            Src::Utf8View(v) => Some(v.value(row)),
            _ => None,
        }
    }

    fn bytes(&self, row: usize) -> Option<&[u8]> {
        match &self.src {
            Src::Bin(array) => match array.data_type() {
                DataType::Binary => Some(array.as_binary::<i32>().value(row)),
                DataType::LargeBinary => Some(array.as_binary::<i64>().value(row)),
                _ => Some(array.as_binary_view().value(row)),
            },
            Src::Fixed(v) => Some(v.value(row)),
            _ => None,
        }
    }

    /// The text of the value: borrowed for a string column, else formatted into `buffer`.
    fn text<'b>(&'b self, row: usize, buffer: &'b mut String) -> &'b str {
        if let Some(text) = self.str_value(row) {
            return text;
        }
        match (&self.src, &self.reader) {
            (Src::Display(reader), _) | (_, Some(reader)) => reader.text(row, buffer),
            _ => {
                buffer.clear();
                // The grid's own reader formats every other type (a path only a number that could not be read takes).
                let reader = ArrowCellReader::new(self.array, BinaryDisplay::Hex);
                reader.write_value(row, buffer);
                buffer.as_str()
            }
        }
    }
}

/// `-0` is `0`, every NaN is one NaN: two values that are the same number have the same bits.
fn canonical_float(value: f64) -> f64 {
    if value.is_nan() {
        f64::NAN
    } else if value == 0.0 {
        0.0
    } else {
        value
    }
}

/// `[-+]digits[.digits][e[-+]digits]` as `(mantissa, exponent)` with no trailing zeros in the mantissa; `None` when it is not a
/// number or has more digits than an `i128` holds.
pub(in crate::app) fn parse_decimal(text: &str) -> Option<(i128, i8)> {
    let text = text.trim();
    let (negative, rest) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (number, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], rest[at + 1..].parse::<i32>().ok()?),
        None => (rest, 0),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() && fraction.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut mantissa: i128 = 0;
    for digit in whole.bytes().chain(fraction.bytes()) {
        mantissa = mantissa.checked_mul(10)?.checked_add(i128::from(digit - b'0'))?;
    }
    Some(canonical_number(if negative { -mantissa } else { mantissa }, exponent - fraction.len() as i32))
}

/// The mantissa without trailing zeros (they move into the exponent); zero is `(0, 0)`.
fn canonical_number(mut mantissa: i128, exponent: i32) -> (i128, i8) {
    if mantissa == 0 {
        return (0, 0);
    }
    let mut exponent = exponent;
    while mantissa % 10 == 0 {
        mantissa /= 10;
        exponent += 1;
    }
    (mantissa, exponent.clamp(-127, 127) as i8)
}

/// The cell of `row` appended to `out`.
fn encode_cell(col: &Col<'_>, row: usize, narrow: bool, trim: bool, out: &mut Vec<u8>) {
    if col.is_null(row) {
        out.push(NULL);
        return;
    }
    let mut buffer = String::new();
    let fallback = |col: &Col<'_>, out: &mut Vec<u8>, buffer: &mut String| {
        out.push(TEXT);
        out.extend_from_slice(col.text(row, buffer).as_bytes());
    };
    match col.kind {
        Kind::Number => match col.number(row) {
            Some((mantissa, exponent)) => {
                let (mantissa, exponent) = canonical_number(mantissa, i32::from(exponent));
                out.push(VALUE);
                out.extend_from_slice(&mantissa.to_be_bytes());
                out.push(exponent as u8);
            }
            None => fallback(col, out, &mut buffer),
        },
        Kind::Float => match col.float(row, narrow) {
            Some(value) => {
                out.push(VALUE);
                out.extend_from_slice(&value.to_bits().to_be_bytes());
            }
            None => fallback(col, out, &mut buffer),
        },
        Kind::Instant => match col.instant(row) {
            Some(micros) => {
                out.push(VALUE);
                out.extend_from_slice(&micros.to_be_bytes());
            }
            None => fallback(col, out, &mut buffer),
        },
        Kind::Bytes => match col.bytes(row) {
            Some(bytes) => {
                out.push(VALUE);
                out.extend_from_slice(bytes);
            }
            None => fallback(col, out, &mut buffer),
        },
        Kind::Uuid => {
            let bytes = col.bytes(row).filter(|bytes| bytes.len() == 16).map(<[u8]>::to_vec).or_else(|| uuid_bytes(col.text(row, &mut buffer)));
            match bytes {
                Some(bytes) => {
                    out.push(VALUE);
                    out.extend_from_slice(&bytes);
                }
                None => fallback(col, out, &mut buffer),
            }
        }
        Kind::Text => {
            out.push(VALUE);
            let text = col.text(row, &mut buffer);
            out.extend_from_slice(if trim { text.trim_end_matches(' ') } else { text }.as_bytes());
        }
    }
}

/// The 16 bytes of a UUID written as 32 hex digits, with or without dashes and braces.
fn uuid_bytes(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.bytes().filter(|byte| !matches!(byte, b'-' | b'{' | b'}')).collect();
    if digits.len() != 32 {
        return None;
    }
    digits
        .chunks(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some((high * 16 + low) as u8)
        })
        .collect()
}

/// Whether two cells of one column are the same value; `tolerance` is the absolute difference two floats may have.
pub(in crate::app) fn cells_equal(kind: Kind, tolerance: f64, a: &[u8], b: &[u8]) -> bool {
    if a == b {
        return true;
    }
    if kind == Kind::Float && tolerance > 0.0 && a.len() == 9 && b.len() == 9 && a[0] == VALUE && b[0] == VALUE {
        let value = |cell: &[u8]| f64::from_bits(u64::from_be_bytes(cell[1..9].try_into().unwrap_or([0; 8])));
        return (value(a) - value(b)).abs() <= tolerance;
    }
    false
}

/// A page of one side: its keys and its cells, as bytes that compare.
pub(in crate::app) struct EncodedPage {
    pub(in crate::app) rows: usize,
    columns: usize,
    keys: Vec<u8>,
    key_ends: Vec<usize>,
    cells: Vec<u8>,
    cell_ends: Vec<usize>,
}

impl EncodedPage {
    pub(in crate::app) fn key(&self, row: usize) -> &[u8] {
        let start = if row == 0 { 0 } else { self.key_ends[row - 1] };
        &self.keys[start..self.key_ends[row]]
    }

    pub(in crate::app) fn cell(&self, row: usize, column: usize) -> &[u8] {
        let at = row * self.columns + column;
        let start = if at == 0 { 0 } else { self.cell_ends[at - 1] };
        &self.cells[start..self.cell_ends[at]]
    }

}

/// The index of the column `name` in a page: the exact name, else the same ignoring ASCII case.
pub(in crate::app) fn column_index(columns: &[PageColumn], name: &str) -> Option<usize> {
    columns.iter().position(|column| column.name == name).or_else(|| columns.iter().position(|column| column.name.eq_ignore_ascii_case(name)))
}

/// Encodes the pages of one side of `plan`.
pub(in crate::app) fn encode_page(plan: &Plan, side: Side, batch: &RecordBatch, page_columns: &[PageColumn]) -> Result<EncodedPage, CompareError> {
    let arrays: Vec<ArrayRef> = plan
        .columns
        .iter()
        .map(|column| {
            let name = column.name_on(side);
            column_index(page_columns, name).map(|index| batch.column(index).clone()).ok_or_else(|| CompareError::MissingColumn(side, name.to_owned()))
        })
        .collect::<Result<_, _>>()?;
    let cols: Vec<Col<'_>> = plan.columns.iter().zip(&arrays).map(|(column, array)| Col::new(array.as_ref(), column.kind)).collect();
    let rows = batch.num_rows();
    let mut page = EncodedPage { rows, columns: cols.len(), keys: Vec::new(), key_ends: Vec::with_capacity(rows), cells: Vec::new(), cell_ends: Vec::with_capacity(rows * cols.len()) };
    for row in 0..rows {
        for &at in &plan.key {
            encode_key(&cols[at], row, &mut page.keys).map_err(|()| CompareError::KeyNull(side, plan.columns[at].name.clone()))?;
        }
        page.key_ends.push(page.keys.len());
        for (column, col) in plan.columns.iter().zip(&cols) {
            encode_cell(col, row, column.narrow, column.trim, &mut page.cells);
            page.cell_ends.push(page.cells.len());
        }
    }
    Ok(page)
}

/// The text of a row's cells, in plan order (`None` for NULL): what a diff row shows and a script writes.
pub(in crate::app) fn display_row(plan: &Plan, side: Side, batch: &RecordBatch, page_columns: &[PageColumn], row: usize) -> Vec<Option<String>> {
    let mut buffer = String::new();
    plan.columns
        .iter()
        .map(|column| {
            let index = column_index(page_columns, column.name_on(side))?;
            let array = batch.column(index);
            let reader = ArrowCellReader::new(array.as_ref(), BinaryDisplay::Hex);
            (!reader.is_null(row)).then(|| reader.text(row, &mut buffer).to_owned())
        })
        .collect()
}

/// A value in a form whose bytes compare as the value does. `Err`: the key is NULL.
fn encode_key(col: &Col<'_>, row: usize, out: &mut Vec<u8>) -> Result<(), ()> {
    if col.is_null(row) {
        return Err(());
    }
    let mut buffer = String::new();
    match col.kind {
        Kind::Number => match col.number(row) {
            Some((mantissa, exponent)) => number_key(mantissa, exponent, out),
            None => escaped(col.text(row, &mut buffer).as_bytes(), out),
        },
        Kind::Float => match col.float(row, false) {
            Some(value) => {
                let bits = value.to_bits();
                out.extend_from_slice(&(if bits >> 63 == 1 { !bits } else { bits ^ (1 << 63) }).to_be_bytes());
            }
            None => escaped(col.text(row, &mut buffer).as_bytes(), out),
        },
        Kind::Instant => match col.instant(row) {
            Some(micros) => out.extend_from_slice(&((micros as u64) ^ (1 << 63)).to_be_bytes()),
            None => escaped(col.text(row, &mut buffer).as_bytes(), out),
        },
        Kind::Bytes => match col.bytes(row) {
            Some(bytes) => escaped(bytes, out),
            None => escaped(col.text(row, &mut buffer).as_bytes(), out),
        },
        Kind::Uuid => match col.bytes(row).filter(|bytes| bytes.len() == 16).map(<[u8]>::to_vec).or_else(|| uuid_bytes(col.text(row, &mut buffer))) {
            Some(bytes) => out.extend_from_slice(&bytes),
            None => escaped(col.text(row, &mut buffer).as_bytes(), out),
        },
        Kind::Text => escaped(col.text(row, &mut buffer).as_bytes(), out),
    }
    Ok(())
}

/// `0x00` is `0x00 0xFF` and the value ends with `0x00 0x01`: a prefix sorts before what it is a prefix of.
fn escaped(bytes: &[u8], out: &mut Vec<u8>) {
    for &byte in bytes {
        out.push(byte);
        if byte == 0 {
            out.push(0xFF);
        }
    }
    out.extend_from_slice(&[0, 1]);
}

/// The integer part (sign flipped, big endian) then the fraction at 30 digits: numbers sort as they are. A number with more than
/// 30 fraction digits or 38 integer digits is cut to what fits (a key that wide is never a real one).
fn number_key(mantissa: i128, exponent: i8, out: &mut Vec<u8>) {
    const FRACTION_DIGITS: i32 = 30;
    let exponent = i32::from(exponent);
    let (whole, fraction) = if exponent >= 0 {
        (mantissa.saturating_mul(10i128.checked_pow(exponent as u32).unwrap_or(i128::MAX)), 0)
    } else if -exponent > FRACTION_DIGITS {
        let divisor = 10i128.checked_pow((-exponent - FRACTION_DIGITS) as u32).unwrap_or(i128::MAX);
        let scaled = mantissa / divisor;
        let unit = 10i128.pow(FRACTION_DIGITS as u32);
        (scaled.div_euclid(unit), scaled.rem_euclid(unit))
    } else {
        let divisor = 10i128.pow((-exponent) as u32);
        (mantissa.div_euclid(divisor), mantissa.rem_euclid(divisor) * 10i128.pow((FRACTION_DIGITS + exponent) as u32))
    };
    out.extend_from_slice(&((whole as u128) ^ (1 << 127)).to_be_bytes());
    out.extend_from_slice(&(fraction as u128).to_be_bytes());
}

/// The text of a key as the person reads it (for a message).
pub(in crate::app) fn describe_key(values: &[Option<String>]) -> String {
    let mut text = String::new();
    for (at, value) in values.iter().enumerate() {
        if at > 0 {
            text.push_str(", ");
        }
        let _ = write!(text, "{}", value.as_deref().unwrap_or("NULL"));
    }
    text
}
