//! Cell values and the decoders of the fixed-format types.
//!
//! A `Value` borrows from the bytes of the query block it was read from: strings and binary values are
//! slices (UTF-8 is validated, not copied), fixed-width numbers are plain Rust numbers, so decoding a
//! row of fixed-width columns allocates nothing. Only GRAPHIC/DBCLOB text (UTF-16 on the wire) is
//! converted into an owned string.

use std::borrow::Cow;
use std::fmt;

use crate::error::{protocol, Error, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    Real(f32),
    Double(f64),
    /// DECIMAL / NUMERIC.
    Decimal(Decimal),
    /// DECFLOAT(16) and DECFLOAT(34).
    DecFloat(DecFloat),
    /// CHAR, VARCHAR, LONG VARCHAR, GRAPHIC, VARGRAPHIC, CLOB, DBCLOB and XML (as text).
    Text(Cow<'a, str>),
    /// BINARY, VARBINARY, character types FOR BIT DATA, BLOB.
    Bytes(&'a [u8]),
    Date(Date),
    Time(Time),
    Timestamp(Timestamp),
}

impl Value<'_> {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }
}

/// An exact decimal number: `unscaled / 10^scale`. DECIMAL has at most 31 digits, which fits an i128.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decimal {
    pub unscaled: i128,
    pub scale: u8,
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digits = self.unscaled.unsigned_abs().to_string();
        let sign = if self.unscaled < 0 { "-" } else { "" };
        let scale = self.scale as usize;
        if scale == 0 {
            write!(f, "{sign}{digits}")
        } else if digits.len() > scale {
            let (int, frac) = digits.split_at(digits.len() - scale);
            write!(f, "{sign}{int}.{frac}")
        } else {
            write!(f, "{sign}0.{}{digits}", "0".repeat(scale - digits.len()))
        }
    }
}

/// `-123.45`, `+7`, `.5`, `12.`: digits with an optional sign and point, at most 31 digits.
impl std::str::FromStr for Decimal {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let bad = || Error::Param(format!("{s:?} is not a decimal number"));
        let t = s.trim();
        let (negative, t) = match t.as_bytes().first() {
            Some(b'-') => (true, &t[1..]),
            Some(b'+') => (false, &t[1..]),
            _ => (false, t),
        };
        let (int, frac) = t.split_once('.').unwrap_or((t, ""));
        if (int.is_empty() && frac.is_empty()) || !int.bytes().chain(frac.bytes()).all(|c| c.is_ascii_digit()) || int.len() + frac.len() > 31 {
            return Err(bad());
        }
        let unscaled: i128 = format!("{int}{frac}").parse().map_err(|_| bad())?;
        Ok(Decimal { unscaled: if negative { -unscaled } else { unscaled }, scale: frac.len() as u8 })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecFloatKind {
    Finite,
    Infinity,
    NaN,
    SignalingNaN,
}

/// A decimal floating point number (IEEE 754-2008 decimal64/decimal128): `coefficient * 10^exponent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecFloat {
    pub negative: bool,
    pub kind: DecFloatKind,
    pub coefficient: u128,
    pub exponent: i32,
}

impl fmt::Display for DecFloat {
    /// The scientific string of the General Decimal Arithmetic specification (`1.5`, `1E+3`, `0.00001`).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.negative { "-" } else { "" };
        match self.kind {
            DecFloatKind::Infinity => return write!(f, "{sign}Infinity"),
            DecFloatKind::NaN => return write!(f, "{sign}NaN"),
            DecFloatKind::SignalingNaN => return write!(f, "{sign}sNaN"),
            DecFloatKind::Finite => {}
        }
        let digits = self.coefficient.to_string();
        let len = digits.len() as i32;
        let adjusted = self.exponent + len - 1;
        if self.exponent <= 0 && adjusted >= -6 {
            if self.exponent == 0 {
                write!(f, "{sign}{digits}")
            } else if len > -self.exponent {
                let (int, frac) = digits.split_at((len + self.exponent) as usize);
                write!(f, "{sign}{int}.{frac}")
            } else {
                write!(f, "{sign}0.{}{digits}", "0".repeat((-self.exponent - len) as usize))
            }
        } else {
            let (first, rest) = digits.split_at(1);
            let point = if rest.is_empty() { "" } else { "." };
            write!(f, "{sign}{first}{point}{rest}E{}{adjusted}", if adjusted >= 0 { "+" } else { "" })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Date {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl Date {
    /// Days since 1970-01-01 (negative before).
    pub fn days_since_unix_epoch(&self) -> i32 {
        // Days from civil, proleptic Gregorian calendar.
        let y = self.year - (self.month <= 2) as i32;
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let m = self.month as i32;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + self.day as i32 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Time {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl Time {
    pub fn seconds_of_day(&self) -> u32 {
        self.hour as u32 * 3600 + self.minute as u32 * 60 + self.second as u32
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }
}

/// TIMESTAMP(0..12): the fraction is kept in picoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp {
    pub date: Date,
    pub time: Time,
    pub picos: u64,
    /// Fraction digits the column has (0..=12), for display.
    pub precision: u8,
}

impl Timestamp {
    pub fn unix_micros(&self) -> i64 {
        (self.date.days_since_unix_epoch() as i64 * 86_400 + self.time.seconds_of_day() as i64) * 1_000_000 + (self.picos / 1_000_000) as i64
    }

    pub fn unix_nanos(&self) -> i128 {
        (self.date.days_since_unix_epoch() as i128 * 86_400 + self.time.seconds_of_day() as i128) * 1_000_000_000 + (self.picos / 1000) as i128
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.date, self.time)?;
        if self.precision > 0 {
            let digits = format!("{:012}", self.picos);
            write!(f, ".{}", &digits[..self.precision as usize])?;
        }
        Ok(())
    }
}

impl fmt::Display for Value<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => write!(f, "NULL"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::SmallInt(v) => write!(f, "{v}"),
            Value::Int(v) => write!(f, "{v}"),
            Value::BigInt(v) => write!(f, "{v}"),
            Value::Real(v) => write!(f, "{v}"),
            Value::Double(v) => write!(f, "{v}"),
            Value::Decimal(v) => write!(f, "{v}"),
            Value::DecFloat(v) => write!(f, "{v}"),
            Value::Text(s) => write!(f, "{s}"),
            Value::Bytes(b) => {
                for byte in b.iter() {
                    write!(f, "{byte:02X}")?;
                }
                Ok(())
            }
            Value::Date(v) => write!(f, "{v}"),
            Value::Time(v) => write!(f, "{v}"),
            Value::Timestamp(v) => write!(f, "{v}"),
        }
    }
}

/// Packed decimal: two digits per byte, the last nibble is the sign (0xD and 0xB are negative).
pub(crate) fn packed_decimal(bytes: &[u8], scale: u8) -> Result<Decimal> {
    let mut acc: i128 = 0;
    let last = bytes.len().saturating_sub(1);
    let mut negative = false;
    for (i, &b) in bytes.iter().enumerate() {
        let (hi, lo) = (b >> 4, b & 0x0F);
        if hi > 9 {
            return Err(protocol(format!("invalid packed decimal digit x{hi:X}")));
        }
        acc = acc.checked_mul(10).and_then(|v| v.checked_add(hi as i128)).ok_or_else(|| protocol("packed decimal overflows 38 digits"))?;
        if i == last {
            negative = matches!(lo, 0x0B | 0x0D);
            if lo < 0x0A {
                return Err(protocol(format!("invalid packed decimal sign x{lo:X}")));
            }
        } else {
            if lo > 9 {
                return Err(protocol(format!("invalid packed decimal digit x{lo:X}")));
            }
            acc = acc.checked_mul(10).and_then(|v| v.checked_add(lo as i128)).ok_or_else(|| protocol("packed decimal overflows 38 digits"))?;
        }
    }
    Ok(Decimal { unscaled: if negative { -acc } else { acc }, scale })
}

/// The three digits of a densely packed decimal declet (10 bits).
fn declet(bits: u32) -> u32 {
    let b = |n: u32| (bits >> n) & 1;
    let (p, q, r, s, t, u, v, w, x, y) = (b(9), b(8), b(7), b(6), b(5), b(4), b(3), b(2), b(1), b(0));
    let (d1, d2, d3) = if v == 0 {
        (p << 2 | q << 1 | r, s << 2 | t << 1 | u, w << 2 | x << 1 | y)
    } else {
        match (w, x) {
            (0, 0) => (p << 2 | q << 1 | r, s << 2 | t << 1 | u, 8 | y),
            (0, 1) => (p << 2 | q << 1 | r, 8 | u, s << 2 | t << 1 | y),
            (1, 0) => (8 | r, s << 2 | t << 1 | u, p << 2 | q << 1 | y),
            _ => match (s, t) {
                (0, 0) => (8 | r, 8 | u, p << 2 | q << 1 | y),
                (0, 1) => (8 | r, p << 2 | q << 1 | u, 8 | y),
                (1, 0) => (p << 2 | q << 1 | r, 8 | u, 8 | y),
                _ => (8 | r, 8 | u, 8 | y),
            },
        }
    };
    d1 * 100 + d2 * 10 + d3
}

/// DECFLOAT(16) (8 bytes) or DECFLOAT(34) (16 bytes), IEEE 754-2008 with densely packed decimal
/// coefficients, most significant byte first.
pub(crate) fn decfloat(bytes: &[u8]) -> Result<DecFloat> {
    let (econt_bits, bias, declets) = match bytes.len() {
        8 => (8u32, 398i32, 5u32),
        16 => (12, 6176, 11),
        n => return Err(protocol(format!("DECFLOAT of {n} bytes"))),
    };
    let mut raw: u128 = 0;
    for &b in bytes {
        raw = raw << 8 | b as u128;
    }
    let total = bytes.len() as u32 * 8;
    let negative = raw >> (total - 1) & 1 == 1;
    let comb = (raw >> (total - 6) & 0x1F) as u32;
    let econt = (raw >> (declets * 10) & ((1 << econt_bits) - 1)) as i32;
    let special = |kind| DecFloat { negative, kind, coefficient: 0, exponent: 0 };
    if comb == 0b11110 {
        return Ok(special(DecFloatKind::Infinity));
    }
    if comb == 0b11111 {
        let signaling = econt >> (econt_bits - 1) & 1 == 1;
        return Ok(special(if signaling { DecFloatKind::SignalingNaN } else { DecFloatKind::NaN }));
    }
    let (exp_msb, lead) = if comb >> 3 != 0b11 { (comb >> 3, comb & 0b111) } else { ((comb >> 1) & 0b11, 8 | (comb & 1)) };
    let exponent = ((exp_msb as i32) << econt_bits | econt) - bias;
    let mut coefficient = lead as u128;
    for i in (0..declets).rev() {
        let bits = (raw >> (i * 10) & 0x3FF) as u32;
        coefficient = coefficient * 1000 + declet(bits) as u128;
    }
    Ok(DecFloat { negative, kind: DecFloatKind::Finite, coefficient, exponent })
}

fn digits(b: &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u64;
    }
    Some(v)
}

fn bad(what: &str, b: &[u8]) -> Error {
    protocol(format!("unreadable {what} {:?}", String::from_utf8_lossy(b)))
}

/// `yyyy-mm-dd`.
pub(crate) fn date(b: &[u8]) -> Result<Date> {
    if b.len() != 10 || !matches!(b[4], b'-' | b'/' | b'.') || !matches!(b[7], b'-' | b'/' | b'.') {
        return Err(bad("DATE", b));
    }
    match (digits(&b[0..4]), digits(&b[5..7]), digits(&b[8..10])) {
        (Some(y), Some(m), Some(d)) => Ok(Date { year: y as i32, month: m as u8, day: d as u8 }),
        _ => Err(bad("DATE", b)),
    }
}

/// `hh.mm.ss` (ISO) or `hh:mm:ss`.
pub(crate) fn time(b: &[u8]) -> Result<Time> {
    if b.len() != 8 || !matches!(b[2], b'.' | b':') || !matches!(b[5], b'.' | b':') {
        return Err(bad("TIME", b));
    }
    match (digits(&b[0..2]), digits(&b[3..5]), digits(&b[6..8])) {
        (Some(h), Some(m), Some(s)) => Ok(Time { hour: h as u8, minute: m as u8, second: s as u8 }),
        _ => Err(bad("TIME", b)),
    }
}

/// `yyyy-mm-dd-hh.mm.ss[.ffffffffffff]`.
pub(crate) fn timestamp(b: &[u8]) -> Result<Timestamp> {
    if b.len() < 19 || !matches!(b[10], b'-' | b' ' | b'T') {
        return Err(bad("TIMESTAMP", b));
    }
    let date = date(&b[..10])?;
    let time = time(&b[11..19])?;
    let (picos, precision) = if b.len() > 20 && b[19] == b'.' {
        let frac = &b[20..];
        if frac.len() > 12 {
            return Err(bad("TIMESTAMP", b));
        }
        let v = digits(frac).ok_or_else(|| bad("TIMESTAMP", b))?;
        (v * 10u64.pow(12 - frac.len() as u32), frac.len() as u8)
    } else if b.len() == 19 {
        (0, 0)
    } else {
        return Err(bad("TIMESTAMP", b));
    };
    Ok(Timestamp { date, time, picos, precision })
}

/// Text out of UTF-16 (GRAPHIC, DBCLOB): big-endian code units.
pub(crate) fn utf16be(b: &[u8]) -> Result<String> {
    if !b.len().is_multiple_of(2) {
        return Err(protocol("UTF-16 text with an odd byte count"));
    }
    let units = b.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]]));
    char::decode_utf16(units).collect::<std::result::Result<String, _>>().map_err(|_| protocol("invalid UTF-16 text"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_decimals() {
        let d = packed_decimal(&[0x00, 0x00, 0x12, 0x34, 0x56, 0x7C], 2).unwrap();
        assert_eq!(d.to_string(), "12345.67");
        assert_eq!(packed_decimal(&[0x12, 0x3D], 0).unwrap().to_string(), "-123");
        assert_eq!(packed_decimal(&[0x00, 0x5D], 3).unwrap().to_string(), "-0.005");
        assert_eq!(packed_decimal(&[0x0F], 0).unwrap().to_string(), "0");
        let big = packed_decimal(&[0x12, 0x34, 0x56, 0x78, 0x90, 0x12, 0x34, 0x56, 0x78, 0x90, 0x12, 0x34, 0x56, 0x78, 0x90, 0x1C], 5).unwrap();
        assert_eq!(big.to_string(), "12345678901234567890123456.78901");
        assert!(packed_decimal(&[0x1A, 0x3C], 0).is_err());
        assert!(packed_decimal(&[0x12, 0x30], 0).is_err());
    }

    #[test]
    fn declets_roundtrip_known_values() {
        assert_eq!(declet(0x000), 0);
        assert_eq!(declet(0x015), 15);
        assert_eq!(declet(0x0FF), 999);
        assert_eq!(declet(0x008), 8);
        assert_eq!(declet(0x009), 9);
        assert_eq!(declet(0x00A), 80);
        assert_eq!(declet(0x00C), 800);
        assert_eq!(declet(0x080), 100);
    }

    #[test]
    fn decfloat16_and_34_from_the_server() {
        // 1.5 as DECFLOAT(16), seen on the wire
        let d = decfloat(&[0x22, 0x34, 0, 0, 0, 0, 0, 0x15]).unwrap();
        assert_eq!((d.coefficient, d.exponent, d.negative), (15, -1, false));
        assert_eq!(d.to_string(), "1.5");
        // 3.14159265358979323846264338327950 as DECFLOAT(34), seen on the wire
        let d = decfloat(&[0x22, 0x00, 0x19, 0x43, 0x65, 0x65, 0x76, 0x3B, 0xF6, 0x8F, 0x4C, 0x59, 0x1B, 0x86, 0x9C, 0xDC]).unwrap();
        assert_eq!(d.to_string(), "3.14159265358979323846264338327950");
    }

    #[test]
    fn decfloat_specials_and_scientific() {
        // zero with exponent 0 in decimal64: biased exponent 398 = 0b0110001110
        let zero = decfloat(&[0x22, 0x38, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(zero.to_string(), "0");
        let inf = decfloat(&[0x78, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(inf.kind, DecFloatKind::Infinity);
        let neg_inf = decfloat(&[0xF8, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(neg_inf.to_string(), "-Infinity");
        let nan = decfloat(&[0x7C, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(nan.kind, DecFloatKind::NaN);
        let snan = decfloat(&[0x7E, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(snan.kind, DecFloatKind::SignalingNaN);
        let e = |c, x| DecFloat { negative: false, kind: DecFloatKind::Finite, coefficient: c, exponent: x }.to_string();
        assert_eq!(e(1, 3), "1E+3");
        assert_eq!(e(15, 2), "1.5E+3");
        assert_eq!(e(1, -7), "1E-7");
        assert_eq!(e(123, -8), "0.00000123");
        assert_eq!(e(5, -3), "0.005");
        assert!(decfloat(&[0; 4]).is_err());
    }

    #[test]
    fn dates_times_timestamps() {
        let d = date(b"2024-02-29").unwrap();
        assert_eq!((d.year, d.month, d.day), (2024, 2, 29));
        assert_eq!(d.days_since_unix_epoch(), 19782);
        assert_eq!(Date { year: 1970, month: 1, day: 1 }.days_since_unix_epoch(), 0);
        assert_eq!(Date { year: 1969, month: 12, day: 31 }.days_since_unix_epoch(), -1);
        assert_eq!(Date { year: 1, month: 1, day: 1 }.days_since_unix_epoch(), -719_162);
        assert_eq!(time(b"13.45.59").unwrap().to_string(), "13:45:59");
        let t = timestamp(b"2024-02-29-13.45.59.123456789012").unwrap();
        assert_eq!((t.picos, t.precision), (123_456_789_012, 12));
        assert_eq!(t.to_string(), "2024-02-29 13:45:59.123456789012");
        let t = timestamp(b"2024-02-29-13.45.59.123456").unwrap();
        assert_eq!(t.unix_micros(), 1_709_214_359_123_456);
        assert_eq!(t.to_string(), "2024-02-29 13:45:59.123456");
        let t = timestamp(b"2024-02-29-13.45.59").unwrap();
        assert_eq!((t.picos, t.precision), (0, 0));
        assert_eq!(t.to_string(), "2024-02-29 13:45:59");
        assert!(timestamp(b"2024-02-29-13.45.5x").is_err());
        assert!(date(b"2024-0x-29").is_err());
        assert!(timestamp(b"2024-02-29-13.45.59.1234567890123").is_err());
    }

    #[test]
    fn utf16() {
        assert_eq!(utf16be(&[0x00, 0x78, 0x00, 0x79, 0x1E, 0xBF, 0x00, 0x20]).unwrap(), "xyế ");
        assert_eq!(utf16be(&[0xD8, 0x3D, 0xDE, 0x00]).unwrap(), "😀");
        assert!(utf16be(&[0xD8, 0x3D]).is_err());
        assert!(utf16be(&[0x00]).is_err());
    }

    #[test]
    fn decimals_from_text() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert_eq!(d("-123.45"), Decimal { unscaled: -12345, scale: 2 });
        assert_eq!(d("+7"), Decimal { unscaled: 7, scale: 0 });
        assert_eq!(d(".5"), Decimal { unscaled: 5, scale: 1 });
        assert_eq!(d("12.").to_string(), "12");
        assert_eq!(d("0.0050").to_string(), "0.0050");
        for bad in ["", ".", "-", "1e5", "1.2.3", "abc", "12345678901234567890123456789012"] {
            assert!(bad.parse::<Decimal>().is_err(), "{bad}");
        }
    }

    #[test]
    fn decimal_display() {
        assert_eq!(Decimal { unscaled: -5, scale: 3 }.to_string(), "-0.005");
        assert_eq!(Decimal { unscaled: 100, scale: 0 }.to_string(), "100");
        assert_eq!(Decimal { unscaled: 12345, scale: 2 }.to_string(), "123.45");
    }
}
