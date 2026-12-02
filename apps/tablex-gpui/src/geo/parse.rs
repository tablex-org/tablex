//! Readers for the forms a database hands out a geometry in. Each reads straight into a
//! [`GeoBuilder`] (no intermediate tree) and never panics: every length is checked against what is
//! left, counts are checked before they are looped over, and nesting is capped.
//!
//! | Form | Where | Notes |
//! | --- | --- | --- |
//! | WKB / EWKB, both byte orders | PostgreSQL / PostGIS (as hex text), DuckDB, files | Z / M kept out of the drawing, SRID read |
//! | 4-byte little-endian SRID, then WKB | MySQL, MariaDB (internal form) | |
//! | `geometry` / `geography` serialization | SQL Server | points, line strings, polygons, their multi forms, collections; curves are not drawn |
//! | WKT / EWKT text | MySQL and MariaDB (the driver prints WKT), anything else | `SRID=n;` prefix, Z / M / ZM, `EMPTY` |
//! | `(x,y)`, `((x,y),...)`, `[(x,y),...]`, `<(x,y),r>` | PostgreSQL's own `point`, `polygon`, `path`, `box`, `lseg`, `circle` | a circle is drawn as its centre; no SRID |
//!
//! SQL Server stores a `geography` point as latitude then longitude and a `geometry` point as x then y;
//! the serialization does not say which a value is. A column is told by its declared type when the driver
//! names it ([`Hint::Geometry`]: x, y; [`Hint::SqlServerGeography`]: latitude first); otherwise a
//! geographic SRID (EPSG 4000 to 4999) is taken for `geography`, unless that reading puts a vertex past
//! latitude 90 (then it was a `geometry`).

use super::{GeoBuilder, Kind};
use std::fmt;

/// What the caller knows about where a value came from; tries that form first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Hint {
    #[default]
    Auto,
    /// 4-byte SRID, then WKB.
    MySql,
    /// SQL Server's serialization, order of coordinates by SRID.
    SqlServer,
    /// SQL Server's serialization of a `geometry` (x, y order).
    SqlServerGeometry,
    /// A column declared `geometry` (PostGIS, MySQL, SQL Server, ...): WKB, MySQL's form, or SQL Server's
    /// serialization of a `geometry` (x, y order whatever the SRID).
    Geometry,
    /// SQL Server's serialization of a `geography` (latitude, longitude order).
    SqlServerGeography,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// The bytes or text end before the value does.
    Truncated,
    /// Not a geometry in any supported form.
    Invalid(&'static str),
    /// A real geometry the map does not draw (curves, surfaces).
    Unsupported(&'static str),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("the value ends too early"),
            Self::Invalid(why) => write!(f, "not a geometry value: {why}"),
            Self::Unsupported(what) => write!(f, "unsupported shape: {what}"),
        }
    }
}

type Result<T> = std::result::Result<T, ParseError>;

/// Nesting of geometry collections read before the value is refused.
const MAX_DEPTH: u32 = 16;

/// Reads values; keeps one scratch buffer for hex text so a column of them allocates once.
#[derive(Debug, Default)]
pub struct Parser {
    scratch: Vec<u8>,
}

impl Parser {
    /// A text value: hex of a binary form (`\x…` and `0x…` accepted), `WKB(0x…)`, or WKT / EWKT.
    pub fn text(&mut self, b: &mut GeoBuilder, text: &str, hint: Hint) -> Result<usize> {
        let text = text.trim();
        if let Some(inner) = text.strip_prefix("WKB(").and_then(|rest| rest.strip_suffix(')')) {
            // The MySQL driver's form of a shape it does not print as WKT: the whole internal value.
            return if decode_hex(inner, &mut self.scratch) {
                let bytes = std::mem::take(&mut self.scratch);
                let result = self.bytes(b, &bytes, Hint::MySql);
                self.scratch = bytes;
                result
            } else {
                Err(ParseError::Invalid("hex"))
            };
        }
        if looks_like_hex(text) {
            if !decode_hex(text, &mut self.scratch) {
                return Err(ParseError::Invalid("hex"));
            }
            let bytes = std::mem::take(&mut self.scratch);
            let result = self.bytes(b, &bytes, hint);
            self.scratch = bytes;
            return result;
        }
        // Text that opens with a bracket is PostgreSQL's own geometric form: WKT starts with a word.
        if text.starts_with(['(', '[', '<']) {
            return pg_geometric(b, text);
        }
        wkt(b, text)
    }

    /// A binary value: WKB / EWKB, MySQL's SRID + WKB, or SQL Server's serialization.
    pub fn bytes(&mut self, b: &mut GeoBuilder, bytes: &[u8], hint: Hint) -> Result<usize> {
        // The first form that reads the whole value wins; the order follows what the caller knows.
        let order: [Hint; 3] = match hint {
            Hint::MySql => [Hint::MySql, Hint::Auto, Hint::SqlServer],
            Hint::Geometry => [Hint::Auto, Hint::MySql, Hint::SqlServerGeometry],
            Hint::SqlServer | Hint::SqlServerGeometry | Hint::SqlServerGeography => [hint, Hint::Auto, Hint::MySql],
            Hint::Auto => [Hint::Auto, Hint::MySql, Hint::SqlServer],
        };
        // A form that fails, whatever the reason, only means the value is not in that form: the next one gets its turn. A form can
        // read a value of another form as a shape it does not draw (SQL Server's point `SRID 01 0C x y` is, as MySQL's SRID + WKB, a
        // type-12 value whenever the low three bytes of x are zero: `POINT(100 200)`), so even `Unsupported` is no final answer.
        // None of the forms is a valid reading of a value of another one in practice: SQL Server's version byte (1 or 2) and
        // properties byte land where WKB keeps its byte order and type, and only a SRID of 0 leaves a big-endian WKB header
        // (`00 00 00 01`, a point) that then has one byte too many; MySQL's point `SRID 01 01 00 00 00 x y` is, as SQL Server's, a
        // general value (properties 0x01) whose counts are the bytes of x and that the length cannot hold. The tests sweep both.
        let mut first_error = None;
        let mut first_unsupported = None;
        for form in order {
            let at = b.checkpoint();
            let result = match form {
                Hint::Auto | Hint::Geometry => wkb_whole(b, bytes, false),
                Hint::MySql => wkb_whole(b, bytes, true),
                Hint::SqlServer | Hint::SqlServerGeometry | Hint::SqlServerGeography => sql_server(b, bytes, form),
            };
            match result {
                Ok(added) => return Ok(added),
                Err(error) => {
                    b.rollback(at);
                    if matches!(error, ParseError::Unsupported(_)) {
                        first_unsupported.get_or_insert(error);
                    }
                    first_error.get_or_insert(error);
                }
            }
        }
        // No form read it. A shape the map does not draw is still what the value is when a form says so; otherwise the first form's
        // error is the answer (the form the caller expected).
        Err(first_unsupported.or(first_error).unwrap_or(ParseError::Invalid("unknown form")))
    }
}

// ---- detection ------------------------------------------------------------------------------------

/// Whether a text value is geometry, judged from its start: WKT, EWKT, `WKB(0x…)`, or hex whose
/// first bytes are a WKB header.
pub fn text_looks_like_geometry(text: &str) -> bool {
    let text = text.trim();
    if text.starts_with("WKB(0x") {
        return true;
    }
    let hex = text
        .strip_prefix("\\x")
        .or_else(|| text.strip_prefix("0x"))
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if hex.len() >= 10 && hex.bytes().take(10).all(|b| b.is_ascii_hexdigit()) {
        return hex_header_ok(hex);
    }
    let body = match text.get(..5) {
        Some(head) if head.eq_ignore_ascii_case("SRID=") => text.split_once(';').map_or("", |(_, rest)| rest.trim_start()),
        _ => text,
    };
    let word_end = body.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(body.len());
    // `POINTZ`, `POINT Z (…)`, `POINT EMPTY`: none of the type words ends in Z or M.
    let word = body[..word_end].trim_end_matches(['Z', 'z', 'M', 'm']);
    const WORDS: [&str; 7] =
        ["POINT", "LINESTRING", "POLYGON", "MULTIPOINT", "MULTILINESTRING", "MULTIPOLYGON", "GEOMETRYCOLLECTION"];
    if !WORDS.iter().any(|candidate| word.eq_ignore_ascii_case(candidate)) {
        return false;
    }
    let mut rest = body[word_end..].trim_start();
    // A dimension word apart from the type word: `POINT ZM (`.
    let dimension = rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len());
    if dimension > 0 && dimension <= 2 && rest[..dimension].bytes().all(|c| matches!(c, b'Z' | b'z' | b'M' | b'm')) {
        rest = rest[dimension..].trim_start();
    }
    rest.starts_with('(') || rest.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("EMPTY"))
}

/// Whether `bytes` start like SQL Server's `geometry` / `geography` serialization: a 4-byte SRID, a version
/// (1 or 2), a properties byte, then a body whose size fits the flags (one point, one segment, or a count
/// of points the bytes can hold). Weak on its own (any four bytes can be an SRID), so it is asked only of
/// a column that can hold one (the CLR type column, `udt`).
pub fn bytes_look_like_sql_server(bytes: &[u8]) -> bool {
    let (Some(&version), Some(&props)) = (bytes.get(4), bytes.get(5)) else { return false };
    if !matches!(version, 1 | 2) || props & 0xC0 != 0 {
        return false;
    }
    let extra = 8 * usize::from(props & 1 != 0) + 8 * usize::from(props & 2 != 0);
    if props & 0x08 != 0 {
        return bytes.len() == 6 + 16 + extra;
    }
    if props & 0x10 != 0 {
        return bytes.len() == 6 + 32 + 2 * extra;
    }
    let Some(count) = bytes.get(6..10).and_then(|n| <[u8; 4]>::try_from(n).ok()).map(u32::from_le_bytes) else {
        return false;
    };
    10usize.checked_add(count as usize * (16 + extra)).is_some_and(|needed| needed <= bytes.len())
}

/// The first bytes of `hex` read as a WKB or EWKB header, or MySQL's SRID + WKB header.
fn hex_header_ok(hex: &str) -> bool {
    let mut head = [0u8; 9];
    let digits = hex.as_bytes();
    if digits.len() < 2 * 5 || !digits.len().is_multiple_of(2) {
        return false;
    }
    let wanted = digits.len().min(18) / 2;
    for (i, byte) in head.iter_mut().enumerate().take(wanted) {
        match (hex_digit(digits[2 * i]), hex_digit(digits[2 * i + 1])) {
            (Some(hi), Some(lo)) => *byte = hi << 4 | lo,
            _ => return false,
        }
    }
    bytes_header_ok(&head[..wanted])
}

/// Whether `bytes` start like a WKB / EWKB value or like MySQL's SRID + WKB. Only the header is read.
pub fn bytes_look_like_geometry(bytes: &[u8]) -> bool {
    bytes_header_ok(bytes)
}

fn bytes_header_ok(bytes: &[u8]) -> bool {
    let header = |at: &[u8]| -> bool {
        let Some((&order, rest)) = at.split_first() else { return false };
        let Some(raw) = rest.first_chunk::<4>() else { return false };
        let raw = match order {
            0 => u32::from_be_bytes(*raw),
            1 => u32::from_le_bytes(*raw),
            _ => return false,
        };
        type_code(raw).is_ok_and(|(code, ..)| code <= 7)
    };
    header(bytes) || (bytes.len() > 4 && header(&bytes[4..]))
}

/// A text of hex digits, long enough to be a geometry (an optional `\x` or `0x` first).
fn looks_like_hex(text: &str) -> bool {
    let digits = text.strip_prefix("\\x").or_else(|| text.strip_prefix("0x")).or_else(|| text.strip_prefix("0X")).unwrap_or(text);
    digits.len() >= 10 && digits.len().is_multiple_of(2) && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Hex text to bytes in `out` (replaced); false when it is not an even run of hex digits.
fn decode_hex(text: &str, out: &mut Vec<u8>) -> bool {
    let digits = text
        .trim()
        .strip_prefix("\\x")
        .or_else(|| text.trim().strip_prefix("0x"))
        .or_else(|| text.trim().strip_prefix("0X"))
        .unwrap_or_else(|| text.trim());
    out.clear();
    if !digits.len().is_multiple_of(2) {
        return false;
    }
    out.reserve(digits.len() / 2);
    for pair in digits.as_bytes().as_chunks::<2>().0 {
        match (hex_digit(pair[0]), hex_digit(pair[1])) {
            (Some(hi), Some(lo)) => out.push(hi << 4 | lo),
            _ => return false,
        }
    }
    true
}

// ---- WKB / EWKB / MySQL ----------------------------------------------------------------------------

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn left(&self) -> usize {
        self.bytes.len() - self.pos
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let end = self.pos.checked_add(N).ok_or(ParseError::Truncated)?;
        let chunk = self.bytes.get(self.pos..end).ok_or(ParseError::Truncated)?;
        self.pos = end;
        <[u8; N]>::try_from(chunk).map_err(|_| ParseError::Truncated)
    }

    fn skip(&mut self, count: usize) -> Result<()> {
        if count > self.left() {
            return Err(ParseError::Truncated);
        }
        self.pos += count;
        Ok(())
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take::<1>()?[0])
    }

    fn u32(&mut self, little: bool) -> Result<u32> {
        let raw = self.take::<4>()?;
        Ok(if little { u32::from_le_bytes(raw) } else { u32::from_be_bytes(raw) })
    }

    fn f64(&mut self, little: bool) -> Result<f64> {
        let raw = self.take::<8>()?;
        Ok(if little { f64::from_le_bytes(raw) } else { f64::from_be_bytes(raw) })
    }

    /// A count of items that take at least `item` bytes each; refused when the rest cannot hold them
    /// (a corrupt count never drives a long loop or an allocation).
    fn count(&mut self, little: bool, item: usize) -> Result<usize> {
        let count = self.u32(little)? as usize;
        if count.checked_mul(item).is_none_or(|bytes| bytes > self.left()) {
            return Err(ParseError::Truncated);
        }
        Ok(count)
    }
}

/// `(geometry code 1..=7, has Z, has M, has SRID)` of an EWKB or ISO type word.
fn type_code(raw: u32) -> Result<(u32, bool, bool, bool)> {
    let has_srid = raw & 0x2000_0000 != 0;
    let (mut z, mut m) = (raw & 0x8000_0000 != 0, raw & 0x4000_0000 != 0);
    let base = raw & 0x1FFF_FFFF;
    let (code, iso_z, iso_m) = match base {
        0..=999 => (base, false, false),
        1000..=1999 => (base - 1000, true, false),
        2000..=2999 => (base - 2000, false, true),
        3000..=3999 => (base - 3000, true, true),
        _ => return Err(ParseError::Invalid("geometry type")),
    };
    z |= iso_z;
    m |= iso_m;
    match code {
        1..=7 => Ok((code, z, m, has_srid)),
        8..=17 => Ok((code + 100, z, m, has_srid)),
        _ => Err(ParseError::Invalid("geometry type")),
    }
}

/// The whole of `bytes` as one WKB value (after a 4-byte SRID when `srid_first`).
fn wkb_whole(b: &mut GeoBuilder, bytes: &[u8], srid_first: bool) -> Result<usize> {
    let mut reader = Reader::new(bytes);
    let mut srid = None;
    if srid_first {
        srid = Some(reader.u32(true)?);
    }
    let added = wkb(&mut reader, b, 0, &mut srid)?;
    if reader.left() != 0 {
        return Err(ParseError::Invalid("bytes after the value"));
    }
    if let Some(srid) = srid.filter(|srid| *srid != 0) {
        b.note_srid(srid);
    }
    Ok(added)
}

fn wkb(r: &mut Reader<'_>, b: &mut GeoBuilder, depth: u32, srid: &mut Option<u32>) -> Result<usize> {
    if depth > MAX_DEPTH {
        return Err(ParseError::Invalid("nested too deep"));
    }
    let little = match r.u8()? {
        0 => false,
        1 => true,
        _ => return Err(ParseError::Invalid("byte order")),
    };
    let raw = r.u32(little)?;
    let (code, z, m, has_srid) = type_code(raw)?;
    if has_srid {
        let value = r.u32(little)?;
        srid.get_or_insert(value);
    }
    let stride = 2 + usize::from(z) + usize::from(m);
    let mut added = 0;
    match code {
        1 => {
            let (x, y) = xy(r, little, stride)?;
            // PostGIS writes an empty point as NaN, NaN.
            if x.is_finite() && y.is_finite() {
                b.begin(Kind::Point);
                b.coord(x, y);
                b.end_part();
                added += usize::from(b.end());
            }
        }
        2 => {
            let n = r.count(little, 8 * stride)?;
            b.begin(Kind::Line);
            for _ in 0..n {
                let (x, y) = xy(r, little, stride)?;
                b.coord(x, y);
            }
            b.end_part();
            added += usize::from(b.end());
        }
        3 => {
            let rings = r.count(little, 4)?;
            b.begin(Kind::Polygon);
            for _ in 0..rings {
                let n = r.count(little, 8 * stride)?;
                for _ in 0..n {
                    let (x, y) = xy(r, little, stride)?;
                    b.coord(x, y);
                }
                b.end_part();
            }
            added += usize::from(b.end());
        }
        4..=7 => {
            let n = r.count(little, 5)?;
            for _ in 0..n {
                added += wkb(r, b, depth + 1, srid)?;
            }
        }
        108 => return Err(ParseError::Unsupported("circular string")),
        109 => return Err(ParseError::Unsupported("compound curve")),
        110 => return Err(ParseError::Unsupported("curve polygon")),
        111..=114 => return Err(ParseError::Unsupported("curve or surface collection")),
        115 => return Err(ParseError::Unsupported("polyhedral surface")),
        116 => return Err(ParseError::Unsupported("triangulated surface")),
        _ => return Err(ParseError::Unsupported("triangle")),
    }
    Ok(added)
}

/// One vertex of `stride` numbers: x, y, and the Z / M values it carries (not drawn).
fn xy(r: &mut Reader<'_>, little: bool, stride: usize) -> Result<(f64, f64)> {
    let x = r.f64(little)?;
    let y = r.f64(little)?;
    r.skip(8 * (stride - 2))?;
    Ok((x, y))
}

// ---- SQL Server -------------------------------------------------------------------------------------

/// SQL Server's serialization of `geometry` / `geography` ([MS-SSCLRT]): a 4-byte SRID, a version,
/// a properties byte, then either one point (flag 0x08), one line segment (flag 0x10), or the
/// general form: the points (x, y each, then the Z array, then the M array), the figures (an
/// attribute and the first point of each), the shapes (parent, first figure and OGC type each).
/// A shape owns the figures from its own first figure up to the next shape's.
fn sql_server(b: &mut GeoBuilder, bytes: &[u8], hint: Hint) -> Result<usize> {
    let mut r = Reader::new(bytes);
    let srid = r.u32(true)?;
    let version = r.u8()?;
    if !matches!(version, 1 | 2) {
        return Err(ParseError::Invalid("version"));
    }
    let props = r.u8()?;
    if props & 0xC0 != 0 {
        return Err(ParseError::Invalid("properties"));
    }
    let (has_z, has_m) = (props & 0x01 != 0, props & 0x02 != 0);
    // Only a value nobody named is guessed from its SRID, and then checked: see the end.
    let guessed = !matches!(hint, Hint::SqlServerGeography | Hint::SqlServerGeometry) && (4000..5000).contains(&srid);
    let geography = guessed || hint == Hint::SqlServerGeography;
    let start = b.checkpoint();
    // Where the x and y of the point at `at` are in the byte string; geography stores latitude first.
    let vertex = |at: usize| -> Option<(f64, f64)> {
        let first = f64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?);
        let second = f64::from_le_bytes(bytes.get(at + 8..at + 16)?.try_into().ok()?);
        Some(if geography { (second, first) } else { (first, second) })
    };
    let mut added = 0;
    if props & 0x08 != 0 {
        let at = r.pos;
        r.skip(16 + 8 * usize::from(has_z) + 8 * usize::from(has_m))?;
        let (x, y) = vertex(at).ok_or(ParseError::Truncated)?;
        if x.is_finite() && y.is_finite() {
            b.begin(Kind::Point);
            b.coord(x, y);
            b.end_part();
            added += usize::from(b.end());
        }
    } else if props & 0x10 != 0 {
        let at = r.pos;
        r.skip(32 + 16 * usize::from(has_z) + 16 * usize::from(has_m))?;
        b.begin(Kind::Line);
        for i in 0..2 {
            let (x, y) = vertex(at + 16 * i).ok_or(ParseError::Truncated)?;
            b.coord(x, y);
        }
        b.end_part();
        added += usize::from(b.end());
    } else {
        let points = r.count(true, 16)?;
        let points_at = r.pos;
        r.skip(16 * points)?;
        if has_z {
            r.skip(8 * points)?;
        }
        if has_m {
            r.skip(8 * points)?;
        }
        if r.left() > 0 {
            let figures = r.count(true, 5)?;
            let figures_at = r.pos;
            r.skip(5 * figures)?;
            let shapes = r.count(true, 9)?;
            let shapes_at = r.pos;
            r.skip(9 * shapes)?;
            // A version 1 value ends here; version 2 may go on with curve segments.
            if version == 1 && r.left() != 0 {
                return Err(ParseError::Invalid("bytes after the value"));
            }
            let u32_at = |at: usize| -> Option<u32> { Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?)) };
            let figure_start = |figure: usize| -> Option<usize> {
                if figure >= figures {
                    Some(points)
                } else {
                    Some(u32_at(figures_at + 5 * figure + 1)? as usize)
                }
            };
            let shape_type = |shape: usize| bytes.get(shapes_at + 9 * shape + 8).copied();
            // An empty shape has no figures: its first figure is -1, and it owns none.
            let shape_figure = |shape: usize| -> Option<usize> {
                if shape >= shapes {
                    Some(figures)
                } else {
                    Some(u32_at(shapes_at + 9 * shape + 4)? as usize)
                }
            };
            // Where the figures of `shape` end: at the first figure of the next shape that has any.
            // `later` is how far the search has gone (shapes only ever look forward, so it is one pass).
            let mut later = 0;
            let mut later_figure = figures;
            let mut end_of = |shape: usize| -> Option<usize> {
                if later <= shape {
                    later = shape + 1;
                    loop {
                        later_figure = shape_figure(later)?;
                        if later >= shapes || later_figure != u32::MAX as usize {
                            break;
                        }
                        later += 1;
                    }
                }
                Some(later_figure.min(figures))
            };
            // Offsets of a sound value only ever move forward, so each figure and each point is visited once.
            // A corrupt one could send every shape over all of them: the work is capped instead.
            let mut figure_budget = figures + shapes;
            let mut point_budget = 2 * points + 16;
            for shape in 0..shapes {
                let kind = shape_type(shape).ok_or(ParseError::Truncated)?;
                let first = shape_figure(shape).ok_or(ParseError::Truncated)?;
                let end = end_of(shape).ok_or(ParseError::Truncated)?;
                match kind {
                    1..=3 => {
                        let kind = match kind {
                            1 => Kind::Point,
                            2 => Kind::Line,
                            _ => Kind::Polygon,
                        };
                        b.begin(kind);
                        for figure in first..end {
                            figure_budget = figure_budget.checked_sub(1).ok_or(ParseError::Invalid("figure"))?;
                            let from = figure_start(figure).ok_or(ParseError::Truncated)?;
                            let to = figure_start(figure + 1).ok_or(ParseError::Truncated)?;
                            if from > to || to > points {
                                return Err(ParseError::Invalid("figure"));
                            }
                            for point in from..to {
                                point_budget = point_budget.checked_sub(1).ok_or(ParseError::Invalid("figure"))?;
                                let (x, y) = vertex(points_at + 16 * point).ok_or(ParseError::Truncated)?;
                                b.coord(x, y);
                                if kind == Kind::Point {
                                    break;
                                }
                            }
                            b.end_part();
                            if kind == Kind::Point {
                                break;
                            }
                        }
                        added += usize::from(b.end());
                    }
                    4..=7 => {}
                    8..=10 => return Err(ParseError::Unsupported("curve")),
                    11 => return Err(ParseError::Unsupported("full globe")),
                    _ => return Err(ParseError::Invalid("shape type")),
                }
            }
        } else if points != 0 {
            return Err(ParseError::Truncated);
        }
    }
    if props & 0x18 != 0 && version == 1 && r.left() != 0 {
        return Err(ParseError::Invalid("bytes after the value"));
    }
    // A latitude past 90 degrees: the SRID said `geography` but the value is a `geometry` (x, y) that
    // happens to carry a geographic SRID. Read again as one.
    if guessed && b.latitude_past_90_since(start) {
        b.rollback(start);
        return sql_server(b, bytes, Hint::SqlServerGeometry);
    }
    if srid != 0 {
        b.note_srid(srid);
    }
    Ok(added)
}

// ---- WKT ---------------------------------------------------------------------------------------------

struct Lexer<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(|c| c.is_ascii_whitespace()) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.skip_space();
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, c: u8) -> Result<()> {
        if self.eat(c) {
            Ok(())
        } else if self.pos >= self.text.len() {
            Err(ParseError::Truncated)
        } else {
            Err(ParseError::Invalid("WKT syntax"))
        }
    }

    fn word(&mut self) -> &'a str {
        self.skip_space();
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            self.pos += 1;
        }
        &self.text[start..self.pos]
    }

    fn number(&mut self) -> Result<f64> {
        self.skip_space();
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.' | b'e' | b'E')) {
            self.pos += 1;
        }
        if start == self.pos {
            return Err(if self.pos >= self.text.len() { ParseError::Truncated } else { ParseError::Invalid("WKT number") });
        }
        self.text[start..self.pos].parse().map_err(|_| ParseError::Invalid("WKT number"))
    }

    /// Whether a number starts here (a coordinate), not `(`, `,`, `)` or a word.
    fn at_number(&mut self) -> bool {
        self.skip_space();
        self.peek().is_some_and(|c| c.is_ascii_digit() || matches!(c, b'+' | b'-' | b'.'))
    }
}

fn wkt(b: &mut GeoBuilder, text: &str) -> Result<usize> {
    let mut lexer = Lexer { text, pos: 0 };
    lexer.skip_space();
    if text.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("SRID=")) {
        lexer.pos = 5;
        let start = lexer.pos;
        while lexer.peek().is_some_and(|c| c.is_ascii_digit()) {
            lexer.pos += 1;
        }
        let srid: u32 = text[start..lexer.pos].parse().map_err(|_| ParseError::Invalid("SRID"))?;
        lexer.expect(b';')?;
        if srid != 0 {
            b.note_srid(srid);
        }
    }
    let added = wkt_geometry(&mut lexer, b, 0)?;
    lexer.skip_space();
    if lexer.pos != text.len() {
        return Err(ParseError::Invalid("text after the value"));
    }
    Ok(added)
}

/// The vertices of one `(x y, x y, ...)` list into the current part; true when a list was there.
fn wkt_coords(lexer: &mut Lexer<'_>, b: &mut GeoBuilder) -> Result<()> {
    lexer.expect(b'(')?;
    loop {
        let x = lexer.number()?;
        let y = lexer.number()?;
        // Z and M, not drawn.
        let mut extra = 0;
        while lexer.at_number() && extra < 2 {
            lexer.number()?;
            extra += 1;
        }
        b.coord(x, y);
        if !lexer.eat(b',') {
            break;
        }
    }
    lexer.expect(b')')
}

fn wkt_geometry(lexer: &mut Lexer<'_>, b: &mut GeoBuilder, depth: u32) -> Result<usize> {
    if depth > MAX_DEPTH {
        return Err(ParseError::Invalid("nested too deep"));
    }
    let word = lexer.word();
    if word.is_empty() {
        return Err(if lexer.pos >= lexer.text.len() { ParseError::Truncated } else { ParseError::Invalid("WKT type") });
    }
    // `POINTZ`, `POINT Z`, `POINT ZM`: the dimension word is read and dropped.
    let upper = word.to_ascii_uppercase();
    let name = ["ZM", "Z", "M"]
        .iter()
        .find_map(|suffix| upper.strip_suffix(suffix).filter(|name| is_wkt_type(name)))
        .unwrap_or(upper.as_str())
        .to_string();
    if !is_wkt_type(&name) {
        return Err(match name.as_str() {
            "CIRCULARSTRING" | "COMPOUNDCURVE" | "CURVEPOLYGON" | "MULTICURVE" | "MULTISURFACE" | "TRIANGLE" | "TIN"
            | "POLYHEDRALSURFACE" => ParseError::Unsupported("curve or surface"),
            _ => ParseError::Invalid("WKT type"),
        });
    }
    let save = lexer.pos;
    let dimension = lexer.word();
    if !matches!(dimension.to_ascii_uppercase().as_str(), "Z" | "M" | "ZM") {
        lexer.pos = save;
    }
    let save = lexer.pos;
    if lexer.word().eq_ignore_ascii_case("EMPTY") {
        return Ok(0);
    }
    lexer.pos = save;
    let mut added = 0;
    match name.as_str() {
        "POINT" => {
            lexer.expect(b'(')?;
            let x = lexer.number()?;
            let y = lexer.number()?;
            let mut extra = 0;
            while lexer.at_number() && extra < 2 {
                lexer.number()?;
                extra += 1;
            }
            lexer.expect(b')')?;
            b.begin(Kind::Point);
            b.coord(x, y);
            b.end_part();
            added += usize::from(b.end());
        }
        "LINESTRING" => {
            b.begin(Kind::Line);
            wkt_coords(lexer, b)?;
            b.end_part();
            added += usize::from(b.end());
        }
        "POLYGON" => added += wkt_polygon(lexer, b)?,
        "MULTIPOINT" => {
            lexer.expect(b'(')?;
            loop {
                // `MULTIPOINT ((1 2), (3 4))` and `MULTIPOINT (1 2, 3 4)` are both written.
                let parenthesised = lexer.eat(b'(');
                let x = lexer.number()?;
                let y = lexer.number()?;
                let mut extra = 0;
                while lexer.at_number() && extra < 2 {
                    lexer.number()?;
                    extra += 1;
                }
                if parenthesised {
                    lexer.expect(b')')?;
                }
                b.begin(Kind::Point);
                b.coord(x, y);
                b.end_part();
                added += usize::from(b.end());
                if !lexer.eat(b',') {
                    break;
                }
            }
            lexer.expect(b')')?;
        }
        "MULTILINESTRING" => {
            lexer.expect(b'(')?;
            loop {
                b.begin(Kind::Line);
                wkt_coords(lexer, b)?;
                b.end_part();
                added += usize::from(b.end());
                if !lexer.eat(b',') {
                    break;
                }
            }
            lexer.expect(b')')?;
        }
        "MULTIPOLYGON" => {
            lexer.expect(b'(')?;
            loop {
                added += wkt_polygon(lexer, b)?;
                if !lexer.eat(b',') {
                    break;
                }
            }
            lexer.expect(b')')?;
        }
        _ => {
            lexer.expect(b'(')?;
            loop {
                added += wkt_geometry(lexer, b, depth + 1)?;
                if !lexer.eat(b',') {
                    break;
                }
            }
            lexer.expect(b')')?;
        }
    }
    Ok(added)
}

// ---- PostgreSQL's geometric types ----------------------------------------------------------------------

/// One `(x,y)`.
fn pg_point(lexer: &mut Lexer<'_>) -> Result<(f64, f64)> {
    lexer.expect(b'(')?;
    let x = lexer.number()?;
    lexer.expect(b',')?;
    let y = lexer.number()?;
    lexer.expect(b')')?;
    Ok((x, y))
}

/// `(x,y),(x,y),...` up to the closing bracket `close`, which is eaten.
fn pg_points(lexer: &mut Lexer<'_>, b: &mut GeoBuilder, close: u8) -> Result<usize> {
    let mut count = 0;
    loop {
        let (x, y) = pg_point(lexer)?;
        b.coord(x, y);
        count += 1;
        if !lexer.eat(b',') {
            break;
        }
    }
    lexer.expect(close)?;
    Ok(count)
}

/// The text form of PostgreSQL's `point` `(x,y)`, `lseg` and open `path` `[(x,y),...]`, closed `path` and `polygon`
/// `((x,y),...)`, `box` `(x,y),(x,y)` and `circle` `<(x,y),r>`. A closed shape is a polygon, an open one a line; a
/// circle is its centre. `line` (`{A,B,C}`) has no extent to draw and is not read.
fn pg_geometric(b: &mut GeoBuilder, text: &str) -> Result<usize> {
    let mut lexer = Lexer { text, pos: 0 };
    lexer.skip_space();
    let mut added = 0;
    if lexer.eat(b'<') {
        let (x, y) = pg_point(&mut lexer)?;
        lexer.expect(b',')?;
        lexer.number()?;
        lexer.expect(b'>')?;
        b.begin(Kind::Point);
        b.coord(x, y);
        b.end_part();
        added += usize::from(b.end());
    } else if lexer.eat(b'[') {
        b.begin(Kind::Line);
        pg_points(&mut lexer, b, b']')?;
        b.end_part();
        added += usize::from(b.end());
    } else {
        // `((x,y),...)` is a closed path or a polygon; `(x,y)` a point, `(x,y),(x,y)` a box.
        let save = lexer.pos;
        lexer.expect(b'(')?;
        if lexer.eat(b'(') {
            lexer.pos = save + 1;
            let first = b.checkpoint();
            b.begin(Kind::Polygon);
            let count = pg_points(&mut lexer, b, b')')?;
            b.end_part();
            if count < 3 {
                // Two vertices are a segment, not an area.
                b.rollback(first);
                b.begin(Kind::Line);
                lexer.pos = save + 1;
                pg_points(&mut lexer, b, b')')?;
                b.end_part();
            }
            added += usize::from(b.end());
        } else {
            lexer.pos = save;
            let (x1, y1) = pg_point(&mut lexer)?;
            if lexer.eat(b',') {
                let (x2, y2) = pg_point(&mut lexer)?;
                b.begin(Kind::Polygon);
                for (x, y) in [(x1, y1), (x2, y1), (x2, y2), (x1, y2)] {
                    b.coord(x, y);
                }
                b.end_part();
            } else {
                b.begin(Kind::Point);
                b.coord(x1, y1);
                b.end_part();
            }
            added += usize::from(b.end());
        }
    }
    lexer.skip_space();
    if lexer.pos != text.len() {
        return Err(ParseError::Invalid("text after the value"));
    }
    Ok(added)
}

fn wkt_polygon(lexer: &mut Lexer<'_>, b: &mut GeoBuilder) -> Result<usize> {
    lexer.expect(b'(')?;
    b.begin(Kind::Polygon);
    loop {
        wkt_coords(lexer, b)?;
        b.end_part();
        if !lexer.eat(b',') {
            break;
        }
    }
    lexer.expect(b')')?;
    Ok(usize::from(b.end()))
}

fn is_wkt_type(name: &str) -> bool {
    matches!(
        name,
        "POINT" | "LINESTRING" | "POLYGON" | "MULTIPOINT" | "MULTILINESTRING" | "MULTIPOLYGON" | "GEOMETRYCOLLECTION"
    )
}
