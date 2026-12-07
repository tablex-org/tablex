//! Time zone conversion of date-time values, for display only: the "Date/time → time zone"
//! convert preview of the cell details, the per-column format ("Show as Date-Time…" / "Time
//! Zone…") and the "Show date-times in" setting all go through [`Resolved::convert`].
//!
//! A value is read as an instant (an epoch integer in a [`Unit`], a date-time with an offset, or
//! one without that is read in a chosen zone), then written in a target zone with a [`Pattern`].
//! Zones come from `jiff` (IANA names, daylight saving rules; the database is bundled on Windows).
//! A [`Resolved`] holds the parsed zones, so formatting a cell never looks a zone up by name and
//! allocates nothing but the text it returns.

use jiff::civil::DateTime;
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::sync::OnceLock;

/// How an integer is read as an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// 10 digits are seconds, 13 are milliseconds; any other length needs a choice.
    #[default]
    Auto,
    Seconds,
    Millis,
    Micros,
    /// Saved as `"nanos"`: a build older than this one cannot read a format that holds it, so it
    /// leaves the column-time document as it is.
    Nanos,
}

impl Unit {
    pub const ALL: [Unit; 5] = [Self::Auto, Self::Seconds, Self::Millis, Self::Micros, Self::Nanos];
}

/// How the result is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pattern {
    /// `2025-07-09T10:56:19.687+07:00` (`Z` for UTC).
    #[default]
    Iso,
    /// `2025-07-09 10:56:19`
    DateTime,
    /// `2025-07-09 10:56:19.687`
    DateTimeMillis,
    /// `2025-07-09 10:56:19+07:00`
    DateTimeOffset,
    /// `2025-07-09 10:56:19+07:00 Asia/Bangkok`
    DateTimeZone,
    /// The value's own fraction digits, with an offset where it has one (settings only).
    Source,
}

impl Pattern {
    /// The patterns the convert preview and the column dialog offer.
    pub const CHOICES: [Pattern; 5] =
        [Self::Iso, Self::DateTime, Self::DateTimeMillis, Self::DateTimeOffset, Self::DateTimeZone];
}

/// A zone as the user names it. Stored as text: empty = keep the value's own, `UTC`, `local`
/// (this computer's zone) or an IANA name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Zone {
    /// The value's own offset (a value without one stays as it is). Settings only.
    Keep,
    #[default]
    Utc,
    Local,
    Named(String),
}

impl From<String> for Zone {
    fn from(text: String) -> Self {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            Self::Keep
        } else if ["utc", "z", "etc/utc"].iter().any(|utc| trimmed.eq_ignore_ascii_case(utc)) {
            Self::Utc
        } else if trimmed.eq_ignore_ascii_case("local") {
            Self::Local
        } else {
            Self::Named(trimmed.to_owned())
        }
    }
}

impl From<Zone> for String {
    fn from(zone: Zone) -> Self {
        zone.text().into_owned()
    }
}

impl Zone {
    /// The stored text.
    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Keep => "".into(),
            Self::Utc => "UTC".into(),
            Self::Local => "local".into(),
            Self::Named(name) => name.as_str().into(),
        }
    }

    fn time_zone(&self) -> Result<Option<TimeZone>, TimeError> {
        Ok(Some(match self {
            Self::Keep => return Ok(None),
            Self::Utc => TimeZone::UTC,
            Self::Local => system_zone().clone(),
            Self::Named(name) => match parse_offset(name) {
                // A fixed offset (`+07:00`), the form a MySQL session reports its zone in.
                Some(seconds) => TimeZone::fixed(Offset::from_seconds(seconds).map_err(|_| TimeError::UnknownZone(name.clone()))?),
                None => TimeZone::get(name).map_err(|_| TimeError::UnknownZone(name.clone()))?,
            },
        }))
    }

    /// The name a pattern with the zone name writes.
    fn label(&self) -> String {
        match self {
            Self::Keep | Self::Utc => "UTC".into(),
            Self::Local => local_zone_name(),
            Self::Named(name) => name.clone(),
        }
    }
}

/// What a column or the preview does with a date-time: how to read it, where to show it, how to
/// write it. The saved form of a column's format (unknown keys are ignored, missing ones default).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeFormat {
    /// How an integer is read.
    pub unit: Unit,
    /// The zone of a value that has no offset.
    pub read_as: Zone,
    pub target: Zone,
    pub pattern: Pattern,
}

impl Default for TimeFormat {
    fn default() -> Self {
        Self { unit: Unit::Auto, read_as: Zone::Utc, target: Zone::Local, pattern: Pattern::Iso }
    }
}

/// Why a value was not converted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeError {
    NotATime,
    /// An integer whose digits are neither 10 nor 13 and no unit was chosen.
    NeedsUnit,
    OutOfRange,
    /// The wall-clock time was skipped by a clock change in this zone.
    Gap(String),
    UnknownZone(String),
}

/// The result of a conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Converted {
    pub text: String,
    /// A wall-clock time that happened twice (a clock change turned the clocks back): the later
    /// reading, `text` being the earlier one.
    pub later: Option<String>,
}

/// What a date-time text stands for before any zone is applied to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    /// An epoch integer (`offset` `None`) or a date-time that names its offset (seconds east of UTC).
    Instant { at: Timestamp, offset: Option<i32> },
    /// A wall clock with no zone; `date_only`: no time of day was written.
    Wall { civil: DateTime, date_only: bool },
}

impl Reading {
    /// The wall clock as if it were UTC: the distance between two wall clocks is the same in any zone that does
    /// not change its clocks between them.
    pub fn as_utc(self) -> Option<Timestamp> {
        match self {
            Self::Instant { at, .. } => Some(at),
            Self::Wall { civil, .. } => Offset::UTC.to_timestamp(civil).ok(),
        }
    }
}

/// A [`TimeFormat`] with its zones looked up.
#[derive(Debug, Clone)]
pub struct Resolved {
    unit: Unit,
    /// `None`: read as UTC.
    read_as: Option<TimeZone>,
    read_label: String,
    /// `None`: keep the value's own offset.
    target: Option<TimeZone>,
    target_label: String,
    pattern: Pattern,
}

impl TimeFormat {
    pub fn resolve(&self) -> Result<Resolved, TimeError> {
        Ok(Resolved {
            unit: self.unit,
            read_as: self.read_as.time_zone()?.filter(|_| self.read_as != Zone::Utc),
            read_label: self.read_as.label(),
            target: self.target.time_zone()?,
            target_label: self.target.label(),
            pattern: self.pattern,
        })
    }

    /// Whether this format changes nothing for a date-time (the settings default).
    pub fn is_identity(&self) -> bool {
        self.target == Zone::Keep && self.pattern == Pattern::Source
    }
}

impl Resolved {
    /// Whether both read and show a value the same way (the zones are told apart by their names).
    pub fn same_as(&self, other: &Self) -> bool {
        self.unit == other.unit
            && self.pattern == other.pattern
            && self.read_label == other.read_label
            && self.target_label == other.target_label
    }

    /// Reads a wall clock as UTC and shows instants in UTC: what a value is read and written in when nothing says otherwise.
    pub fn utc() -> Self {
        Self {
            unit: Unit::Auto,
            read_as: None,
            read_label: "UTC".into(),
            target: Some(TimeZone::UTC),
            target_label: "UTC".into(),
            pattern: Pattern::DateTime,
        }
    }

    /// The zone this format moves a date-time to, `None` when it keeps the value's own.
    pub fn shown_in(&self) -> Option<&str> {
        self.target.as_ref().map(|_| self.target_label.as_str())
    }

    /// The text of a cell converted, `None` where the value is not a time (the cell then shows
    /// what it holds).
    pub fn display(&self, text: &str) -> Option<String> {
        self.convert(text).ok().map(|converted| converted.text)
    }

    pub fn convert(&self, text: &str) -> Result<Converted, TimeError> {
        let text = text.trim();
        let (civil, offset, source_digits) = match parse_epoch(text, self.unit)? {
            Some(timestamp) => {
                // An integer is an instant; with nothing chosen to keep, it is shown in UTC.
                return Ok(Converted {
                    text: self.write(self.target.as_ref().unwrap_or(&TimeZone::UTC), Some(&self.target_label), timestamp, 9),
                    later: None,
                });
            }
            None => parse_wall(text).ok_or(TimeError::NotATime)?,
        };
        if let Some(offset) = offset {
            // The value names its offset: an instant.
            let timestamp = Offset::from_seconds(offset)
                .and_then(|offset| offset.to_timestamp(civil))
                .map_err(|_| TimeError::OutOfRange)?;
            return Ok(Converted {
                text: match &self.target {
                    Some(zone) => self.write(zone, Some(&self.target_label), timestamp, source_digits),
                    None => self.write_wall(civil, Some(offset), source_digits),
                },
                later: None,
            });
        }
        let Some(target) = &self.target else {
            // No offset and nothing to convert to: the wall clock as it is.
            return Ok(Converted { text: self.write_wall(civil, None, source_digits), later: None });
        };
        let (timestamp, later) = self.locate_wall(civil)?;
        Ok(Converted {
            text: self.write(target, Some(&self.target_label), timestamp, source_digits),
            later: later.map(|later| self.write(target, Some(&self.target_label), later, source_digits)),
        })
    }

    /// The instant of a wall clock that names no offset, read in the zone this format reads such values in
    /// (UTC when it has none); a wall clock that happened twice gives the earlier instant and, as the second
    /// value, the later one.
    fn locate_wall(&self, civil: DateTime) -> Result<(Timestamp, Option<Timestamp>), TimeError> {
        Ok(match &self.read_as {
            None => (Offset::UTC.to_timestamp(civil).map_err(|_| TimeError::OutOfRange)?, None),
            Some(zone) => match zone.to_ambiguous_timestamp(civil).offset() {
                AmbiguousOffset::Unambiguous { offset } => {
                    (offset.to_timestamp(civil).map_err(|_| TimeError::OutOfRange)?, None)
                }
                AmbiguousOffset::Gap { .. } => {
                    return Err(TimeError::Gap(self.read_label.clone()));
                }
                AmbiguousOffset::Fold { before, after } => (
                    before.to_timestamp(civil).map_err(|_| TimeError::OutOfRange)?,
                    after.to_timestamp(civil).ok(),
                ),
            },
        })
    }

    /// How `text` reads, without placing a wall clock in a zone (an epoch integer is read by this format's
    /// unit).
    pub fn reading(&self, text: &str) -> Result<Reading, TimeError> {
        let text = time_text(text);
        if let Some(at) = parse_epoch(text, self.unit)? {
            return Ok(Reading::Instant { at, offset: None });
        }
        let (civil, offset, _) = parse_wall(text).ok_or(TimeError::NotATime)?;
        match offset {
            Some(offset) => {
                let at = Offset::from_seconds(offset)
                    .and_then(|offset| offset.to_timestamp(civil))
                    .map_err(|_| TimeError::OutOfRange)?;
                Ok(Reading::Instant { at, offset: Some(offset) })
            }
            None => Ok(Reading::Wall { civil, date_only: text.len() == 10 }),
        }
    }

    /// The instant `text` stands for as the grid reads it: an epoch by the unit, an offset as written, a wall
    /// clock in the zone this format reads such values in. `date_only`: the text is a date alone.
    pub fn instant(&self, text: &str) -> Result<(Timestamp, bool), TimeError> {
        match self.reading(text)? {
            Reading::Instant { at, .. } => Ok((at, false)),
            Reading::Wall { civil, date_only } => Ok((self.locate_wall(civil)?.0, date_only)),
        }
    }

    /// The zone a wall clock is read in (`UTC` when the format has none).
    pub fn read_zone(&self) -> &str {
        if self.read_as.is_some() {
            &self.read_label
        } else {
            "UTC"
        }
    }

    /// `at` written the way this format shows a date-time, in the zone it shows (UTC when it keeps the value's
    /// own); a fraction only as long as it needs to be.
    pub fn show_instant(&self, at: Timestamp) -> String {
        let nanos = at.subsec_nanosecond();
        let digits = if nanos == 0 { 0 } else { (1..=9u8).find(|digits| nanos % 10_i32.pow(u32::from(9 - digits)) == 0).unwrap_or(9) };
        self.write(self.target.as_ref().unwrap_or(&TimeZone::UTC), Some(&self.target_label), at, digits)
    }

    /// `timestamp` as the wall clock of `zone`.
    fn write(
        &self,
        zone: &TimeZone,
        label: Option<&str>,
        timestamp: Timestamp,
        source_digits: u8,
    ) -> String {
        let civil = zone.to_datetime(timestamp);
        let offset = zone.to_offset(timestamp).seconds();
        self.write_with(civil, Some(offset), source_digits, label)
    }

    fn write_wall(&self, civil: DateTime, offset: Option<i32>, source_digits: u8) -> String {
        self.write_with(civil, offset, source_digits, None)
    }

    /// `label`: the zone's name for [`Pattern::DateTimeZone`]; `None`: the offset again (a wall clock with
    /// an offset has no name).
    fn write_with(&self, civil: DateTime, offset: Option<i32>, source_digits: u8, label: Option<&str>) -> String {
        let nanos = civil.subsec_nanosecond();
        let mut out = String::with_capacity(40);
        let separator = if self.pattern == Pattern::Iso { 'T' } else { ' ' };
        let _ = write!(
            out,
            "{:04}-{:02}-{:02}{separator}{:02}:{:02}:{:02}",
            civil.year(),
            civil.month(),
            civil.day(),
            civil.hour(),
            civil.minute(),
            civil.second()
        );
        match self.pattern {
            Pattern::Iso => {
                if nanos != 0 {
                    // 3, 6 or 9 digits: as many as the value needs.
                    let digits = if nanos % 1_000_000 == 0 {
                        3
                    } else if nanos % 1000 == 0 {
                        6
                    } else {
                        9
                    };
                    write_fraction(&mut out, nanos, digits);
                }
            }
            Pattern::DateTime | Pattern::DateTimeOffset | Pattern::DateTimeZone => {}
            Pattern::DateTimeMillis => write_fraction(&mut out, nanos, 3),
            Pattern::Source => {
                if source_digits > 0 {
                    write_fraction(&mut out, nanos, source_digits.min(9));
                }
            }
        }
        if let Some(offset) = offset {
            match self.pattern {
                Pattern::Iso if offset == 0 => out.push('Z'),
                Pattern::Iso | Pattern::DateTimeOffset | Pattern::Source => write_offset(&mut out, offset),
                Pattern::DateTimeZone => {
                    write_offset(&mut out, offset);
                    out.push(' ');
                    match label {
                        Some(label) => out.push_str(label),
                        None => write_offset(&mut out, offset),
                    }
                }
                Pattern::DateTime | Pattern::DateTimeMillis => {}
            }
        }
        out
    }
}

/// `+07:00` (`+07:06:48` for an offset of a historic clock, with `seconds`).
fn write_offset(out: &mut String, offset: i32) {
    let magnitude = offset.unsigned_abs();
    let sign = if offset < 0 { '-' } else { '+' };
    let _ = write!(out, "{sign}{:02}:{:02}", magnitude / 3600, magnitude % 3600 / 60);
    if !magnitude.is_multiple_of(60) {
        let _ = write!(out, ":{:02}", magnitude % 60);
    }
}

fn write_fraction(out: &mut String, nanos: i32, digits: u8) {
    let divisor = 10_i32.pow(u32::from(9 - digits.min(9)));
    let _ = write!(out, ".{:0width$}", nanos / divisor, width = usize::from(digits));
}

/// An integer as an instant. `Ok(None)`: the text is not an integer at all.
fn parse_epoch(text: &str, unit: Unit) -> Result<Option<Timestamp>, TimeError> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || digits.len() > 19 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(None);
    }
    // 19 digits are nanoseconds (or an `i64` that overflows as seconds, milliseconds or microseconds).
    let value: i128 = text.parse().map_err(|_| TimeError::NotATime)?;
    let unit = match unit {
        Unit::Auto => match digits.len() {
            10 => Unit::Seconds,
            13 => Unit::Millis,
            _ => return Err(TimeError::NeedsUnit),
        },
        chosen => chosen,
    };
    let small = i64::try_from(value).map_err(|_| TimeError::OutOfRange);
    match unit {
        Unit::Seconds | Unit::Auto => Timestamp::from_second(small?),
        Unit::Millis => Timestamp::from_millisecond(small?),
        Unit::Micros => Timestamp::from_microsecond(small?),
        Unit::Nanos => Timestamp::from_nanosecond(value),
    }
    .map(Some)
    .map_err(|_| TimeError::OutOfRange)
}

/// `YYYY-MM-DD[T| ]HH:MM[:SS[.fraction]]` with an optional `Z`, `UTC` or `±HH[:MM[:SS]]` (a space
/// before it allowed), or a date alone (midnight). Returns the wall clock, the offset in seconds
/// if the text has one and the digits of the fraction.
fn parse_wall(text: &str) -> Option<(DateTime, Option<i32>, u8)> {
    let bytes = text.as_bytes();
    let number = |from: usize, len: usize| -> Option<i32> {
        let part = bytes.get(from..from + len)?;
        part.iter().all(u8::is_ascii_digit).then(|| part.iter().fold(0, |sum, digit| sum * 10 + i32::from(digit - b'0')))
    };
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 2)?, number(8, 2)?);
    let (mut hour, mut minute, mut second, mut nanos, mut digits) = (0, 0, 0, 0, 0u8);
    let mut at = 10;
    if matches!(bytes.get(at), Some(b'T' | b't' | b' ')) && bytes.get(at + 1).is_some_and(u8::is_ascii_digit) {
        hour = number(at + 1, 2)?;
        if bytes.get(at + 3) != Some(&b':') {
            return None;
        }
        minute = number(at + 4, 2)?;
        at += 6;
        if bytes.get(at) == Some(&b':') {
            second = number(at + 1, 2)?;
            at += 3;
            if bytes.get(at) == Some(&b'.') || bytes.get(at) == Some(&b',') {
                let start = at + 1;
                let end = bytes[start..].iter().position(|byte| !byte.is_ascii_digit()).map_or(bytes.len(), |n| start + n);
                if end == start {
                    return None;
                }
                digits = (end - start).min(9) as u8;
                nanos = bytes[start..start + usize::from(digits)]
                    .iter()
                    .fold(0, |sum, digit| sum * 10 + i32::from(digit - b'0'))
                    * 10_i32.pow(u32::from(9 - digits));
                at = end;
            }
        }
    }
    let rest = text[at..].trim_start();
    let offset = match rest.as_bytes() {
        [] => None,
        [b'Z' | b'z'] => Some(0),
        _ if rest.eq_ignore_ascii_case("utc") => Some(0),
        [sign @ (b'+' | b'-'), tail @ ..] => {
            let tail = std::str::from_utf8(tail).ok()?;
            let (hours, minutes, seconds) = parse_offset_tail(tail)?;
            let total = hours * 3600 + minutes * 60 + seconds;
            Some(if *sign == b'-' { -total } else { total })
        }
        _ => return None,
    };
    let civil =
        DateTime::new(year as i16, month as i8, day as i8, hour as i8, minute as i8, second as i8, nanos).ok()?;
    Some((civil, offset, digits))
}

/// `HH`, `HHMM`, `HH:MM` or `HH:MM:SS` after the sign of an offset.
fn parse_offset_tail(tail: &str) -> Option<(i32, i32, i32)> {
    // Digits and colons only: the split below is by byte.
    if !tail.bytes().all(|byte| byte.is_ascii_digit() || byte == b':') {
        return None;
    }
    let two = |text: &str| -> Option<i32> {
        (text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_digit())).then(|| text.parse().ok())?
    };
    let parts: Vec<&str> = if tail.contains(':') {
        tail.split(':').collect()
    } else if tail.len() == 4 {
        vec![&tail[..2], &tail[2..]]
    } else {
        vec![tail]
    };
    match parts.as_slice() {
        [hours] => Some((two(hours)?, 0, 0)),
        [hours, minutes] => Some((two(hours)?, two(minutes)?, 0)),
        [hours, minutes, seconds] => Some((two(hours)?, two(minutes)?, two(seconds)?)),
        _ => None,
    }
    .filter(|(hours, minutes, seconds)| *hours < 26 && *minutes < 60 && *seconds < 60)
}

/// The zones a picker lists, in the order the user sees them: (optionally "as the database returns
/// them",) UTC, this computer's zone, then every IANA zone. `labels[i]` is the text of `zones[i]`.
pub struct ZoneChoices {
    pub labels: Vec<gpui::SharedString>,
    pub zones: Vec<Zone>,
}

impl ZoneChoices {
    pub fn new(with_keep: bool) -> Self {
        let mut labels = Vec::with_capacity(zone_names().len() + 3);
        let mut zones = Vec::with_capacity(labels.capacity());
        if with_keep {
            labels.push(gpui::SharedString::from(t!("time_zone.as_returned").to_string()));
            zones.push(Zone::Keep);
        }
        labels.push("UTC".into());
        zones.push(Zone::Utc);
        labels.push(gpui::SharedString::from(t!("time_zone.this_computer", zone = local_zone_name()).to_string()));
        zones.push(Zone::Local);
        for name in zone_names().iter().filter(|name| name.as_str() != "UTC") {
            labels.push(name.clone().into());
            zones.push(Zone::Named(name.clone()));
        }
        Self { labels, zones }
    }

    pub fn index_of(&self, zone: &Zone) -> Option<usize> {
        self.zones.iter().position(|candidate| candidate == zone)
    }

    pub fn zone_of(&self, label: &str) -> Option<&Zone> {
        self.labels.iter().position(|candidate| candidate.as_ref() == label).map(|index| &self.zones[index])
    }
}

/// The date-time inside a Mongo shell wrapper (`ISODate('…')`, `new Date('…')`), else `value`.
pub fn time_text(value: &str) -> &str {
    let value = value.trim();
    for prefix in ["ISODate('", "new Date('", "ISODate(\"", "new Date(\""] {
        if let Some(inner) = value.strip_prefix(prefix) {
            return inner.get(..inner.len().saturating_sub(2)).unwrap_or(inner);
        }
    }
    value
}

/// The conversion of every column of one grid page, by source column; `None` for a column that
/// shows its values as they are.
#[derive(Debug, Default)]
pub struct TimeColumns {
    columns: Vec<Option<Resolved>>,
}

impl TimeColumns {
    pub fn new(columns: Vec<Option<Resolved>>) -> Self {
        Self { columns }
    }

    pub fn get(&self, column: usize) -> Option<&Resolved> {
        self.columns.get(column)?.as_ref()
    }

    pub fn any(&self) -> bool {
        self.columns.iter().any(Option::is_some)
    }
}

/// What a value is, for the controls it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// An integer: the unit matters.
    Epoch,
    /// A date-time that names its offset: it is an instant already.
    Instant,
    /// A date-time without an offset: the zone it is read in matters.
    Naive,
    Other,
}

pub fn shape(value: &str) -> Shape {
    let text = time_text(value);
    let digits = text.strip_prefix('-').unwrap_or(text);
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Shape::Epoch;
    }
    match parse_wall(text) {
        Some((_, Some(_), _)) => Shape::Instant,
        Some((_, None, _)) => Shape::Naive,
        None => Shape::Other,
    }
}

/// Why a value could not be converted, in the interface language.
pub fn error_text(error: &TimeError) -> String {
    match error {
        TimeError::NotATime => t!("time_zone.error_not_a_time").to_string(),
        TimeError::NeedsUnit => t!("time_zone.error_needs_unit").to_string(),
        TimeError::OutOfRange => t!("time_zone.error_out_of_range").to_string(),
        TimeError::Gap(zone) => t!("time_zone.error_gap", zone = zone).to_string(),
        TimeError::UnknownZone(zone) => t!("time_zone.error_unknown_zone", zone = zone).to_string(),
    }
}

/// Whether the date/time → time zone conversion applies to a cell's text: a date-time, or an
/// integer long enough to be an epoch (the unit is then the user's to choose).
pub fn offered(value: &str) -> bool {
    let text = time_text(value);
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return (9..=19).contains(&digits.len());
    }
    // A date alone has no time of day to move.
    text.len() > 10 && parse_wall(text).is_some()
}

fn system_zone() -> &'static TimeZone {
    static SYSTEM: OnceLock<TimeZone> = OnceLock::new();
    SYSTEM.get_or_init(TimeZone::system)
}

/// This computer's zone as an IANA name (`UTC` when the system gives none).
pub fn local_zone_name() -> String {
    system_zone().iana_name().unwrap_or("UTC").to_owned()
}

/// Every IANA zone name, sorted.
pub fn zone_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<String> = jiff::tz::db().available().map(|name| name.as_str().to_owned()).collect();
        names.sort_unstable();
        names.dedup();
        names
    })
}

/// Whether `name` is a zone this build knows.
pub fn is_zone_name(name: &str) -> bool {
    TimeZone::get(name).is_ok()
}

/// The seconds east of UTC of an offset written `+07:00`, `-05:30` or `+0700`; `None` for anything else.
pub fn parse_offset(text: &str) -> Option<i32> {
    let text = text.trim();
    let (sign, tail) = match text.as_bytes().first()? {
        b'+' => (1, &text[1..]),
        b'-' => (-1, &text[1..]),
        _ => return None,
    };
    let (hours, minutes, seconds) = parse_offset_tail(tail)?;
    Some(sign * (hours * 3600 + minutes * 60 + seconds))
}

/// `+07:00` for 25200 seconds east of UTC (whole minutes).
fn offset_text(seconds: i64) -> String {
    let minutes = (seconds as f64 / 60.0).round() as i64;
    let sign = if minutes < 0 { '-' } else { '+' };
    format!("{sign}{:02}:{:02}", minutes.abs() / 60, minutes.abs() % 60)
}

/// The zone a MySQL or MariaDB session renders its `TIMESTAMP` values in, from what the server says:
/// `@@session.time_zone` (a zone name, an offset, or `SYSTEM`) and the session's distance from UTC in
/// seconds at a few instants (now, mid-January, mid-July). `SYSTEM`, or a name this build does not
/// know, falls back to that distance when it is the same at every instant; a zone that changes its
/// clocks gives none (its `TIMESTAMP` values are then shown as stored, never an hour off).
pub fn session_zone(time_zone: &str, offsets: &[Option<i64>]) -> Option<Zone> {
    let named = time_zone.trim();
    let fixed = || {
        let first = (*offsets.first()?)?;
        offsets
            .iter()
            .all(|offset| *offset == Some(first))
            .then_some(first)
            .filter(|seconds| seconds.abs() < 26 * 3600)
            .map(|seconds| match seconds {
                0 => Zone::Utc,
                seconds => Zone::Named(offset_text(seconds)),
            })
    };
    if named.is_empty() || named.eq_ignore_ascii_case("system") {
        return fixed();
    }
    if let Some(seconds) = parse_offset(named) {
        return Some(match seconds {
            0 => Zone::Utc,
            seconds => Zone::Named(offset_text(i64::from(seconds))),
        });
    }
    match Zone::from(named.to_owned()) {
        Zone::Utc => Some(Zone::Utc),
        Zone::Named(name) if is_zone_name(&name) => Some(Zone::Named(name)),
        _ => fixed(),
    }
}

/// What kind of date-time a column holds, from its types: an instant carries its offset (or is one),
/// a naive value is only a wall clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeKind {
    Naive,
    Instant,
}

/// The kind of a date-time column; `None` for every other column (a date alone, a time, text).
/// `column_type` is the grid's logical type, `native` the database's own name. `utc_instants`: the
/// driver delivers every `DateTime` as the UTC instant (ClickHouse: ` UTC` after a named zone, plain
/// text for UTC and for a column with no zone), so each one is an instant.
pub fn time_kind(column_type: Option<&str>, native: Option<&str>, utc_instants: bool) -> Option<TimeKind> {
    if let Some(native) = native {
        let lower = native.to_ascii_lowercase();
        if lower.contains("with time zone")
            || lower.contains("with local time zone")
            || lower.contains("timestamptz")
            || lower.contains("datetimeoffset")
        {
            return Some(TimeKind::Instant);
        }
        if lower.starts_with("timestamp") || lower.starts_with("datetime") || lower == "date_time" {
            return Some(if utc_instants { TimeKind::Instant } else { TimeKind::Naive });
        }
    }
    match column_type {
        // A MongoDB date is an instant.
        Some("date_time") => Some(TimeKind::Instant),
        Some("datetime") => Some(if utc_instants { TimeKind::Instant } else { TimeKind::Naive }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(unit: Unit, read_as: Zone, target: Zone, pattern: Pattern) -> Resolved {
        TimeFormat { unit, read_as, target, pattern }.resolve().unwrap()
    }

    fn named(name: &str) -> Zone {
        Zone::Named(name.into())
    }

    #[test]
    fn integers_read_by_their_digits_or_the_chosen_unit() {
        let bangkok = format(Unit::Auto, Zone::Utc, named("Asia/Bangkok"), Pattern::Iso);
        assert_eq!(bangkok.display("1752033379").as_deref(), Some("2025-07-09T10:56:19+07:00"));
        assert_eq!(bangkok.display("1752033379687").as_deref(), Some("2025-07-09T10:56:19.687+07:00"));
        assert_eq!(bangkok.convert("17520333"), Err(TimeError::NeedsUnit));
        assert_eq!(bangkok.convert("1752033379687123"), Err(TimeError::NeedsUnit));
        let micros = format(Unit::Micros, Zone::Utc, Zone::Utc, Pattern::Iso);
        assert_eq!(micros.display("1752033379687123").as_deref(), Some("2025-07-09T03:56:19.687123Z"));
        let seconds = format(Unit::Seconds, Zone::Utc, Zone::Utc, Pattern::DateTime);
        assert_eq!(seconds.display("86400").as_deref(), Some("1970-01-02 00:00:00"));
        assert_eq!(seconds.display("-86400").as_deref(), Some("1969-12-31 00:00:00"));
        assert_eq!(seconds.convert("hello"), Err(TimeError::NotATime));
        assert_eq!(seconds.convert("99999999999999999"), Err(TimeError::OutOfRange));
        // Nanoseconds: 19 digits, by the chosen unit only.
        let nanos = format(Unit::Nanos, Zone::Utc, Zone::Utc, Pattern::Iso);
        assert_eq!(nanos.display("1752033379687123456").as_deref(), Some("2025-07-09T03:56:19.687123456Z"));
        assert_eq!(nanos.display("-1").as_deref(), Some("1969-12-31T23:59:59.999999999Z"));
        assert_eq!(nanos.display("1752033379000000000").as_deref(), Some("2025-07-09T03:56:19Z"));
        assert_eq!(bangkok.convert("1752033379687123456"), Err(TimeError::NeedsUnit), "auto never guesses nanoseconds");
        assert_eq!(seconds.convert("1752033379687123456"), Err(TimeError::OutOfRange), "19 digits of seconds are no instant");
        assert!(offered("1752033379687123456") && !offered("17520333796871234567"));
        let millis = format(Unit::Millis, Zone::Utc, Zone::Utc, Pattern::DateTimeMillis);
        assert_eq!(millis.display("1752033379000").as_deref(), Some("2025-07-09 03:56:19.000"));
    }

    #[test]
    fn a_value_with_an_offset_keeps_its_instant_and_a_naive_one_is_read_in_the_chosen_zone() {
        let to_utc = format(Unit::Auto, Zone::Utc, Zone::Utc, Pattern::Iso);
        assert_eq!(to_utc.display("2025-07-09T10:56:19+07:00").as_deref(), Some("2025-07-09T03:56:19Z"));
        assert_eq!(to_utc.display("2024-01-02 04:04:05.25+01").as_deref(), Some("2024-01-02T03:04:05.250Z"));
        assert_eq!(to_utc.display("2025-07-09 10:56:19 -0230").as_deref(), Some("2025-07-09T13:26:19Z"));
        assert_eq!(to_utc.display("2025-07-09 03:56:19 UTC").as_deref(), Some("2025-07-09T03:56:19Z"));
        assert_eq!(to_utc.display("2025-07-09").as_deref(), Some("2025-07-09T00:00:00Z"));
        // No offset: read as UTC by default, or in the zone the user names.
        assert_eq!(to_utc.display("2025-07-09 03:56:19.5").as_deref(), Some("2025-07-09T03:56:19.500Z"));
        let from_bangkok = format(Unit::Auto, named("Asia/Bangkok"), Zone::Utc, Pattern::DateTimeOffset);
        assert_eq!(from_bangkok.display("2025-07-09 10:56:19").as_deref(), Some("2025-07-09 03:56:19+00:00"));
        // Not a time.
        assert_eq!(to_utc.convert("2025-13-09 10:56:19"), Err(TimeError::NotATime));
        assert_eq!(to_utc.convert("2025-07-09 10:56:19 junk"), Err(TimeError::NotATime));
        assert_eq!(to_utc.convert("hello world"), Err(TimeError::NotATime));
    }

    #[test]
    fn a_wall_time_a_clock_change_skipped_does_not_exist() {
        let from_new_york = format(Unit::Auto, named("America/New_York"), Zone::Utc, Pattern::Iso);
        // 2024-03-10 02:30 never happened in New York.
        assert_eq!(from_new_york.convert("2024-03-10 02:30:00"), Err(TimeError::Gap("America/New_York".into())));
        assert_eq!(from_new_york.display("2024-03-10 02:30:00"), None, "a cell keeps what it holds");
        assert_eq!(from_new_york.display("2024-03-10 03:30:00").as_deref(), Some("2024-03-10T07:30:00Z"));
    }

    #[test]
    fn a_wall_time_that_happened_twice_shows_the_earlier_and_names_the_later() {
        let from_new_york = format(Unit::Auto, named("America/New_York"), Zone::Utc, Pattern::Iso);
        let converted = from_new_york.convert("2024-11-03 01:30:00").unwrap();
        assert_eq!(converted.text, "2024-11-03T05:30:00Z", "01:30 EDT");
        assert_eq!(converted.later.as_deref(), Some("2024-11-03T06:30:00Z"), "01:30 EST");
        assert_eq!(from_new_york.convert("2024-11-03 00:30:00").unwrap().later, None);
    }

    #[test]
    fn daylight_saving_follows_the_instant() {
        let new_york = format(Unit::Auto, Zone::Utc, named("America/New_York"), Pattern::DateTimeOffset);
        assert_eq!(new_york.display("2025-01-15T12:00:00Z").as_deref(), Some("2025-01-15 07:00:00-05:00"));
        assert_eq!(new_york.display("2025-07-15T12:00:00Z").as_deref(), Some("2025-07-15 08:00:00-04:00"));
    }

    #[test]
    fn patterns() {
        let at = |pattern| format(Unit::Auto, Zone::Utc, named("Asia/Bangkok"), pattern).display("2025-07-09T03:56:19.687123Z");
        assert_eq!(at(Pattern::Iso).as_deref(), Some("2025-07-09T10:56:19.687123+07:00"));
        assert_eq!(at(Pattern::DateTime).as_deref(), Some("2025-07-09 10:56:19"));
        assert_eq!(at(Pattern::DateTimeMillis).as_deref(), Some("2025-07-09 10:56:19.687"));
        assert_eq!(at(Pattern::DateTimeOffset).as_deref(), Some("2025-07-09 10:56:19+07:00"));
        assert_eq!(at(Pattern::DateTimeZone).as_deref(), Some("2025-07-09 10:56:19+07:00 Asia/Bangkok"));
        assert_eq!(at(Pattern::Source).as_deref(), Some("2025-07-09 10:56:19.687123+07:00"));
        let whole = format(Unit::Auto, Zone::Utc, Zone::Utc, Pattern::Iso).display("2025-07-09T03:56:19Z");
        assert_eq!(whole.as_deref(), Some("2025-07-09T03:56:19Z"));
        let nanos = format(Unit::Auto, Zone::Utc, Zone::Utc, Pattern::Iso).display("2025-07-09T03:56:19.123456789Z");
        assert_eq!(nanos.as_deref(), Some("2025-07-09T03:56:19.123456789Z"));
        let utc_name = format(Unit::Auto, Zone::Utc, Zone::Utc, Pattern::DateTimeZone).display("2025-07-09T03:56:19Z");
        assert_eq!(utc_name.as_deref(), Some("2025-07-09 03:56:19+00:00 UTC"));
    }

    #[test]
    fn keeping_the_zone_only_rewrites_the_pattern() {
        // The settings: "As the database returns them" with a pattern.
        let keep = |pattern| format(Unit::Auto, Zone::Utc, Zone::Keep, pattern);
        assert_eq!(keep(Pattern::DateTime).display("2024-01-02 04:04:05.25+01").as_deref(), Some("2024-01-02 04:04:05"));
        assert_eq!(keep(Pattern::DateTimeMillis).display("2024-01-02 04:04:05").as_deref(), Some("2024-01-02 04:04:05.000"));
        assert_eq!(keep(Pattern::DateTimeOffset).display("2024-01-02 04:04:05.25+01").as_deref(), Some("2024-01-02 04:04:05+01:00"));
        assert_eq!(keep(Pattern::DateTimeOffset).display("2024-01-02 04:04:05").as_deref(), Some("2024-01-02 04:04:05"), "a naive value gets no offset");
        assert_eq!(keep(Pattern::Source).display("2024-01-02 04:04:05.25+01").as_deref(), Some("2024-01-02 04:04:05.25+01:00"));
        assert!(TimeFormat { target: Zone::Keep, pattern: Pattern::Source, ..TimeFormat::default() }.is_identity());
    }

    #[test]
    fn zones_are_saved_as_text() {
        let format = TimeFormat { unit: Unit::Millis, read_as: named("Asia/Tokyo"), target: Zone::Local, pattern: Pattern::DateTimeZone };
        let json = serde_json::to_string(&format).unwrap();
        assert_eq!(json, r#"{"unit":"millis","read_as":"Asia/Tokyo","target":"local","pattern":"date_time_zone"}"#);
        assert_eq!(serde_json::from_str::<TimeFormat>(&json).unwrap(), format);
        // Missing and unknown keys: defaults and tolerance.
        let sparse: TimeFormat = serde_json::from_str(r#"{"target":"utc","future":{"x":1}}"#).unwrap();
        assert_eq!(sparse, TimeFormat { target: Zone::Utc, ..TimeFormat::default() });
        assert_eq!(Zone::from(" etc/utc ".to_owned()), Zone::Utc);
        assert_eq!(Zone::from(String::new()), Zone::Keep);
    }

    #[test]
    fn an_unknown_zone_is_refused_at_resolve_time() {
        let bad = TimeFormat { target: named("Mars/Olympus"), ..TimeFormat::default() };
        assert_eq!(bad.resolve().err(), Some(TimeError::UnknownZone("Mars/Olympus".into())));
        assert!(is_zone_name("Europe/Paris"));
        assert!(!is_zone_name("Mars/Olympus"));
    }

    #[test]
    fn a_mysql_session_zone_is_read_from_its_name_its_offset_or_its_distance_from_utc() {
        assert_eq!(session_zone("Asia/Tokyo", &[Some(32_400)]), Some(named("Asia/Tokyo")));
        assert_eq!(session_zone("+07:00", &[]), Some(named("+07:00")));
        assert_eq!(session_zone("-05:30", &[]), Some(named("-05:30")));
        assert_eq!(session_zone("+00:00", &[]), Some(Zone::Utc));
        assert_eq!(session_zone("UTC", &[]), Some(Zone::Utc));
        // SYSTEM (and a name this build does not know): the distance the server reports.
        assert_eq!(session_zone("SYSTEM", &[Some(25_200); 3]), Some(named("+07:00")));
        assert_eq!(session_zone("SYSTEM", &[Some(-18_000); 3]), Some(named("-05:00")));
        assert_eq!(session_zone("SYSTEM", &[Some(0); 3]), Some(Zone::Utc));
        assert_eq!(session_zone("Mars/Olympus", &[Some(3_600); 3]), Some(named("+01:00")));
        assert_eq!(session_zone("SYSTEM", &[None; 3]), None);
        // A system zone that changes its clocks (here New York in winter and summer) is not one offset.
        assert_eq!(session_zone("SYSTEM", &[Some(-18_000), Some(-18_000), Some(-14_400)]), None);
        assert_eq!(session_zone("Mars/Olympus", &[Some(3_600), Some(3_600), Some(7_200)]), None);
        assert_eq!(session_zone("SYSTEM", &[]), None);
        assert_eq!(session_zone("SYSTEM", &[Some(400_000); 3]), None, "not a distance a zone has");
    }

    #[test]
    fn a_value_read_in_a_fixed_offset_moves_to_the_target_zone() {
        let format = TimeFormat { read_as: named("+07:00"), target: named("Asia/Tokyo"), pattern: Pattern::DateTimeOffset, ..TimeFormat::default() };
        assert_eq!(format.resolve().unwrap().display("2026-03-29 12:43:00").as_deref(), Some("2026-03-29 14:43:00+09:00"));
        let format = TimeFormat { read_as: Zone::Utc, target: named("-05:30"), pattern: Pattern::DateTime, ..TimeFormat::default() };
        assert_eq!(format.resolve().unwrap().display("2026-03-29 05:43:00").as_deref(), Some("2026-03-29 00:13:00"));
        assert_eq!((parse_offset("+0700"), parse_offset("Asia/Tokyo"), parse_offset("+27:00")), (Some(25_200), None, None));
    }

    #[test]
    fn text_with_a_wide_character_after_a_sign_is_no_offset_and_no_date() {
        // Four bytes after the sign, split by byte, once fell inside the `€`.
        assert_eq!((parse_offset("+1€"), parse_offset("-€1"), parse_offset("+１２３")), (None, None, None));
        for text in ["2024-05-01 +1€", "2024-05-01 10:00 -2€", "2024-05-01 10:00:00+1€"] {
            assert!(!crate::cell_value::convert_options(text).contains(&crate::cell_value::ConvertKind::TimeZone), "{text}");
        }
    }

    #[test]
    fn the_zone_list_has_the_common_names_and_is_sorted() {
        let names = zone_names();
        assert!(names.len() > 300, "{}", names.len());
        assert!(names.iter().any(|name| name == "Asia/Ho_Chi_Minh"));
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(!local_zone_name().is_empty());
    }

    #[test]
    fn column_kinds_come_from_the_native_type_first() {
        assert_eq!(time_kind(Some("string"), Some("timestamp with time zone"), false), Some(TimeKind::Instant));
        assert_eq!(time_kind(Some("string"), Some("timestamptz"), false), Some(TimeKind::Instant));
        assert_eq!(time_kind(Some("string"), Some("datetimeoffset"), false), Some(TimeKind::Instant));
        assert_eq!(time_kind(Some("string"), Some("TIMESTAMP(6) WITH LOCAL TIME ZONE"), false), Some(TimeKind::Instant));
        assert_eq!(time_kind(Some("string"), Some("timestamp without time zone"), false), Some(TimeKind::Naive));
        assert_eq!(time_kind(Some("string"), Some("datetime"), false), Some(TimeKind::Naive));
        assert_eq!(time_kind(Some("string"), Some("DateTime64(3, 'UTC')"), true), Some(TimeKind::Instant));
        assert_eq!(time_kind(Some("string"), Some("DateTime"), true), Some(TimeKind::Instant), "ClickHouse delivers the UTC instant");
        assert_eq!(time_kind(Some("string"), Some("DateTime"), false), Some(TimeKind::Naive));
        assert_eq!(time_kind(Some("string"), Some("date"), false), None);
        assert_eq!(time_kind(Some("string"), Some("text"), false), None);
        assert_eq!(time_kind(Some("datetime"), None, false), Some(TimeKind::Naive));
        assert_eq!(time_kind(Some("date_time"), None, false), Some(TimeKind::Instant), "a MongoDB date");
        assert_eq!(time_kind(Some("int64"), None, false), None);
    }

    /// 10,000 cells of one column, as one screen of a large result would read them over time.
    #[test]
    fn formatting_ten_thousand_cells_is_far_from_a_frame() {
        let resolved = format(Unit::Auto, Zone::Utc, named("Asia/Bangkok"), Pattern::Iso);
        let started = std::time::Instant::now();
        let mut total = 0;
        for index in 0..10_000_u32 {
            let text = format!("2025-07-09 03:56:{:02}.{:03}+00", index % 60, index % 1000);
            total += resolved.display(&text).map_or(0, |out| out.len());
        }
        assert!(total > 0);
        eprintln!("10,000 cells formatted in {:?}", started.elapsed());
        // Generous (a slow runner): the point is that a screenful, ~500 cells, stays in the noise.
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    }
}
