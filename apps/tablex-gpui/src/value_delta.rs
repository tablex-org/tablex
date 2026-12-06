//! How far apart two values are: two numbers (`Right − Left = +12.5 (+3.2%)`), two points in time
//! (`Right is 3 h 12 m 5 s later`) or two times of day, for the Compare tab; and the span of the date-times of a
//! grid selection, for the footer. Pure: the grid's own date-time reading (`time_zone`) and exact decimals
//! (`selection_stats`) do the parsing, so nothing here knows a format of its own except a time of day.
//!
//! Only a short single-line scalar is ever read (see [`MAX_VALUE_LEN`]); anything else has no delta.

use crate::selection_stats::{format_number, parse_numeric, Decimal};
use crate::time_zone::{self, Reading, Resolved, Shape};
use jiff::Timestamp;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Write as _;

/// A longer value is not a number or a date: it is never parsed.
pub const MAX_VALUE_LEN: usize = 256;

const NANOS_PER_SECOND: u128 = 1_000_000_000;
const NANOS_PER_MINUTE: u128 = 60 * NANOS_PER_SECOND;
const NANOS_PER_HOUR: u128 = 60 * NANOS_PER_MINUTE;
const NANOS_PER_DAY: u128 = 24 * NANOS_PER_HOUR;

/// One side of a compare.
#[derive(Clone, Copy)]
pub struct Side<'a> {
    pub text: &'a str,
    /// How the grid reads the column the value came from; `None` for a value that is not from a column that is
    /// converted (the clipboard, a plain cell): an integer there is a number, never a date.
    pub time: Option<&'a Resolved>,
    /// The column is a binary float: the result is approximate.
    pub float: bool,
}

/// What the chip of the Compare tab shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueDelta {
    /// The chip: `Right is 3 h 12 m 5 s later`.
    pub text: String,
    pub tooltip: String,
    /// What a click copies: the duration as ISO 8601, the number as plain decimal (signed, `Right − Left`).
    pub copy: String,
}

enum Parsed<'a> {
    /// How it reads, and how the column it came from reads such values.
    Time(Reading, Option<&'a Resolved>),
    /// Nanoseconds since midnight.
    Clock(u128),
    Number,
}

/// What the two sides are called in the chip and its tooltip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Names {
    /// `Right is 3 h later`, `Right − Left`: a compare tab, whose sides are columns.
    LeftRight,
    /// `B is 3 h later`, `B − A`: the Value panel, whose cards are A and B.
    AB,
}

impl Names {
    fn labels(self) -> [Cow<'static, str>; 2] {
        match self {
            Names::LeftRight => [t!("delta.left"), t!("delta.right")],
            Names::AB => ["A".into(), "B".into()],
        }
    }

    fn utc_labels(self) -> [Cow<'static, str>; 2] {
        match self {
            Names::LeftRight => [t!("delta.left_utc"), t!("delta.right_utc")],
            Names::AB => ["A (UTC)".into(), "B (UTC)".into()],
        }
    }
}

/// The delta of `right` over `left`, `None` when they are not two scalars of the same kind. `display` reads a
/// date-time that has no zone when the other side names one and the value is not from a converted column; `names`
/// is what the sides are called.
pub fn between(left: &Side, right: &Side, display: &Resolved, names: Names) -> Option<ValueDelta> {
    let (l, r) = (parse(left, display)?, parse(right, display)?);
    match (l, r) {
        (Parsed::Time(a, a_column), Parsed::Time(b, b_column)) => time_delta(left, right, (a, a_column), (b, b_column), display, names),
        (Parsed::Clock(a), Parsed::Clock(b)) => {
            let span = Span::of(b as i128 - a as i128, false);
            let [l, r] = names.labels();
            Some(span.delta([(l, left.text.trim()), (r, right.text.trim())], None, names))
        }
        (Parsed::Number, Parsed::Number) => number_delta(left, right, names),
        _ => None,
    }
}

fn parse<'a>(side: &Side<'a>, display: &Resolved) -> Option<Parsed<'a>> {
    let text = side.text.trim();
    if text.is_empty() || text.len() > MAX_VALUE_LEN || text.contains('\n') {
        return None;
    }
    // A bare integer is a date only in a column the grid shows as one.
    let reader = match side.time {
        Some(time) => Some(time),
        None => (time_zone::shape(text) != Shape::Epoch).then_some(display),
    };
    if let Some(Ok(reading)) = reader.map(|reader| reader.reading(text)) {
        return Some(Parsed::Time(reading, side.time));
    }
    if let Some(nanos) = parse_clock(text) {
        return Some(Parsed::Clock(nanos));
    }
    parse_numeric(text).map(|_| Parsed::Number)
}

/// `HH:MM`, `HH:MM:SS` or `HH:MM:SS.fraction` (up to 9 digits): nanoseconds since midnight.
fn parse_clock(text: &str) -> Option<u128> {
    let mut parts = text.split(':');
    let two = |part: &str| (part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_digit())).then(|| part.parse::<u128>().ok()).flatten();
    let hours = two(parts.next()?).filter(|hours| *hours < 24)?;
    let minutes = two(parts.next()?).filter(|minutes| *minutes < 60)?;
    let mut nanos = (hours * 60 + minutes) * NANOS_PER_MINUTE;
    if let Some(seconds) = parts.next() {
        let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
        nanos += two(whole).filter(|seconds| *seconds < 60)? * NANOS_PER_SECOND;
        if !fraction.is_empty() {
            if fraction.len() > 9 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            nanos += fraction.parse::<u128>().ok()? * 10u128.pow(9 - fraction.len() as u32);
        }
    }
    parts.next().is_none().then_some(nanos)
}

/// A signed distance in nanoseconds and how it reads.
struct Span {
    nanos: i128,
    days_only: bool,
}

impl Span {
    fn of(nanos: i128, days_only: bool) -> Self {
        Self { nanos, days_only }
    }

    fn text(&self, names: Names) -> String {
        if self.nanos == 0 {
            return t!("delta.same_time").into_owned();
        }
        let span = duration_text(self.nanos.unsigned_abs(), self.days_only);
        match (names, self.nanos > 0) {
            (Names::LeftRight, true) => t!("delta.later", span = span),
            (Names::LeftRight, false) => t!("delta.earlier", span = span),
            (Names::AB, true) => t!("delta.b_later", span = span),
            (Names::AB, false) => t!("delta.b_earlier", span = span),
        }
        .into_owned()
    }

    /// The chip. `sides`: the two values as the tooltip lists them (their labels and their text).
    fn delta(&self, sides: [(Cow<'static, str>, &str); 2], note: Option<String>, names: Names) -> ValueDelta {
        let mut tooltip = String::new();
        for (label, value) in sides {
            let _ = writeln!(tooltip, "{label}: {value}");
        }
        let _ = write!(tooltip, "{}", exact_span(self.nanos));
        if let Some(note) = note {
            let _ = write!(tooltip, "\n{note}");
        }
        ValueDelta { text: self.text(names), tooltip, copy: iso_duration(self.nanos, self.days_only) }
    }
}

fn time_delta(left: &Side, right: &Side, (a, a_column): (Reading, Option<&Resolved>), (b, b_column): (Reading, Option<&Resolved>), display: &Resolved, names: Names) -> Option<ValueDelta> {
    let zone_note = |reader: &Resolved| Some(t!("delta.note_zone", zone = reader.read_zone()).into_owned());
    let (note, at) = match (a, b) {
        (Reading::Wall { .. }, Reading::Wall { .. }) => (None, (a.as_utc()?, b.as_utc()?)),
        (Reading::Instant { at: x, offset: ox }, Reading::Instant { at: y, offset: oy }) => ((ox != oy).then(|| t!("delta.note_utc").into_owned()), (x, y)),
        // One side names its zone, the other does not: the one that does not is read in the zone its column
        // reads such values in, else the zone the app shows date-times in.
        (Reading::Wall { .. }, Reading::Instant { at: y, .. }) => {
            let reader = a_column.unwrap_or(display);
            (zone_note(reader), (reader.instant(left.text).ok()?.0, y))
        }
        (Reading::Instant { at: x, .. }, Reading::Wall { .. }) => {
            let reader = b_column.unwrap_or(display);
            (zone_note(reader), (x, reader.instant(right.text).ok()?.0))
        }
    };
    let date_only = |reading: Reading| matches!(reading, Reading::Wall { date_only: true, .. });
    let span = Span::of(at.1.as_nanosecond() - at.0.as_nanosecond(), date_only(a) && date_only(b));
    let shown = |at: Timestamp, reading: Reading| {
        let text = at.to_string();
        if date_only(reading) { text[..10].to_owned() } else { text }
    };
    let [l, r] = names.utc_labels();
    Some(span.delta([(l, &shown(at.0, a)), (r, &shown(at.1, b))], note, names))
}

fn number_delta(left: &Side, right: &Side, names: Names) -> Option<ValueDelta> {
    let (l, r) = (left.text.trim(), right.text.trim());
    let approximate = left.float || right.float;
    let [left_label, right_label] = names.labels();
    let sides = |tooltip: String| format!("{left_label}: {l}\n{right_label}: {r}\n{tooltip}");
    let exact = Decimal::parse(l).zip(Decimal::parse(r)).and_then(|(a, b)| {
        let (a, b, scale) = a.aligned(b)?;
        Some((a, b, scale, b.checked_sub(a)?))
    });
    let (difference, percent, ordering) = match exact {
        Some((a, b, scale, diff)) => (Decimal { mantissa: diff, scale }.text(), percent_exact(a, diff), b.cmp(&a)),
        None => {
            // An exponent or more digits than an exact decimal holds: the floats' own difference.
            let (a, b) = (parse_numeric(l)?, parse_numeric(r)?);
            let diff = b - a;
            (format_number(diff), (a != 0.0).then(|| format!("{:+.1}%", diff / a.abs() * 100.0)), b.partial_cmp(&a).unwrap_or(Ordering::Equal))
        }
    };
    let mark = if approximate { "≈" } else { "" };
    if ordering == Ordering::Equal {
        let text = if l == r { t!("delta.equal") } else { t!("delta.equal_numbers") };
        return Some(ValueDelta { text: text.into_owned(), tooltip: sides(format!("{mark}0")), copy: "0".to_owned() });
    }
    let signed = if ordering == Ordering::Greater { format!("+{difference}") } else { difference.clone() };
    let percent = percent.map(|percent| format!(" ({percent})")).unwrap_or_default();
    Some(ValueDelta {
        text: match names {
            Names::LeftRight => t!("delta.number", diff = format!("{mark}{signed}"), percent = percent),
            Names::AB => t!("delta.b_number", diff = format!("{mark}{signed}"), percent = percent),
        }
        .into_owned(),
        tooltip: sides(format!("{}: {mark}{signed}", t!("delta.exact_difference"))),
        copy: difference,
    })
}

/// `+3.2%`: `diff` over `|left|` to one decimal, rounded half away from zero; `None` when left is 0 (or it does not fit).
fn percent_exact(left: i128, diff: i128) -> Option<String> {
    let denominator = left.checked_abs().filter(|left| *left != 0)?;
    let numerator = diff.checked_mul(1000)?;
    let (mut tenths, remainder) = (numerator / denominator, numerator % denominator);
    if remainder.unsigned_abs().checked_mul(2)? >= denominator.unsigned_abs() {
        tenths += numerator.signum();
    }
    let sign = if diff < 0 { '-' } else { '+' };
    Some(format!("{sign}{}.{}%", tenths.unsigned_abs() / 10, tenths.unsigned_abs() % 10))
}

/// `3 h 12 m 5 s`: the largest non-zero units, at most three, and `15 days` from a day up (a month or a year is not a
/// fixed length). A distance under a second is one unit with its fraction (`250 ms`, `1.5 µs`); seconds keep theirs
/// (`5.25 s`). `days_only`: whole days, for two dates.
pub fn duration_text(nanos: u128, days_only: bool) -> String {
    let days = |days: u128| t!("delta.days", n = days, s = crate::i18n::inflect(days, "", "s")).into_owned();
    if days_only {
        return days(nanos / NANOS_PER_DAY);
    }
    if nanos < NANOS_PER_SECOND {
        let (scaled, unit) = match nanos {
            0 => return "0 s".to_owned(),
            1..=999 => return format!("{nanos} ns"),
            1_000..=999_999 => (1_000, "µs"),
            _ => (1_000_000, "ms"),
        };
        return format!("{} {unit}", decimal(nanos, scaled));
    }
    let (d, h, m) = (nanos / NANOS_PER_DAY, nanos % NANOS_PER_DAY / NANOS_PER_HOUR, nanos % NANOS_PER_HOUR / NANOS_PER_MINUTE);
    let seconds = nanos % NANOS_PER_MINUTE;
    let parts = [
        (d != 0).then(|| days(d)),
        (h != 0).then(|| t!("delta.hours", n = h).into_owned()),
        (m != 0).then(|| t!("delta.minutes", n = m).into_owned()),
        (seconds != 0).then(|| t!("delta.seconds", n = decimal(seconds, NANOS_PER_SECOND)).into_owned()),
    ];
    parts.into_iter().flatten().take(3).collect::<Vec<_>>().join(" ")
}

/// `value / unit` as plain decimal digits without trailing zeros.
fn decimal(value: u128, unit: u128) -> String {
    let (whole, fraction) = (value / unit, value % unit);
    if fraction == 0 {
        return whole.to_string();
    }
    let width = unit.ilog10() as usize;
    format!("{whole}.{}", format!("{fraction:0width$}").trim_end_matches('0'))
}

/// `PT3H12M5.25S`, `P15D`, `-PT250S`: the ISO 8601 duration of a signed distance; whole days as `D`, no months or years.
pub fn iso_duration(nanos: i128, days_only: bool) -> String {
    let magnitude = nanos.unsigned_abs();
    let sign = if nanos < 0 { "-" } else { "" };
    let (d, h, m, s) = (magnitude / NANOS_PER_DAY, magnitude % NANOS_PER_DAY / NANOS_PER_HOUR, magnitude % NANOS_PER_HOUR / NANOS_PER_MINUTE, magnitude % NANOS_PER_MINUTE);
    let mut out = format!("{sign}P");
    if d != 0 || days_only {
        let _ = write!(out, "{d}D");
    }
    if !days_only && (h != 0 || m != 0 || s != 0 || d == 0) {
        out.push('T');
        for (value, unit) in [(h, 'H'), (m, 'M')] {
            if value != 0 {
                let _ = write!(out, "{value}{unit}");
            }
        }
        if s != 0 || (h == 0 && m == 0) {
            let _ = write!(out, "{}S", decimal(s, NANOS_PER_SECOND));
        }
    }
    out
}

/// `Exact span: 11525.25 s (PT3H12M5.25S)`.
fn exact_span(nanos: i128) -> String {
    let sign = if nanos < 0 { "-" } else { "" };
    t!("delta.exact_span", seconds = format!("{sign}{}", decimal(nanos.unsigned_abs(), NANOS_PER_SECOND)), iso = iso_duration(nanos, false)).into_owned()
}

/// The footer's `Span 3 h 12 m` (`Gap` for exactly two cells) from the earliest and the latest of `count` date-times.
pub fn span_label(earliest: i128, latest: i128, count: usize, days_only: bool) -> String {
    let span = duration_text((latest - earliest).unsigned_abs(), days_only);
    if count == 2 { t!("delta.gap", span = span) } else { t!("delta.span", span = span) }.into_owned()
}

/// The tooltip of the footer's span: both ends as `show` writes them (the display zone) and the exact span.
pub fn span_tooltip(earliest: i128, latest: i128, show: impl Fn(Timestamp) -> String) -> String {
    let at = |nanos: i128| Timestamp::from_nanosecond(nanos).map(&show).unwrap_or_default();
    format!("{}: {}\n{}: {}\n{}", t!("delta.earliest"), at(earliest), t!("delta.latest"), at(latest), exact_span(latest - earliest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time_zone::{Pattern, TimeFormat, Unit, Zone};

    fn utc() -> Resolved {
        TimeFormat { unit: Unit::Auto, read_as: Zone::Utc, target: Zone::Utc, pattern: Pattern::DateTime }.resolve().unwrap()
    }

    fn zone(name: &str) -> Resolved {
        TimeFormat { unit: Unit::Auto, read_as: Zone::Named(name.into()), target: Zone::Named(name.into()), pattern: Pattern::DateTime }.resolve().unwrap()
    }

    fn side(text: &str) -> Side<'_> {
        Side { text, time: None, float: false }
    }

    /// The delta as a compare tab calls the sides.
    fn lr(left: &Side, right: &Side, display: &Resolved) -> Option<ValueDelta> {
        between(left, right, display, Names::LeftRight)
    }

    fn chip(left: &str, right: &str) -> Option<String> {
        lr(&side(left), &side(right), &utc()).map(|delta| delta.text)
    }

    #[test]
    fn durations_keep_the_largest_units_and_the_fraction() {
        let s = NANOS_PER_SECOND;
        assert_eq!(duration_text(0, false), "0 s");
        assert_eq!(duration_text(12, false), "12 ns");
        assert_eq!(duration_text(1_500, false), "1.5 µs");
        assert_eq!(duration_text(250_000_000, false), "250 ms");
        assert_eq!(duration_text(999_999_999, false), "999.999999 ms");
        assert_eq!(duration_text(s, false), "1 s");
        assert_eq!(duration_text(3 * 3600 * s + 12 * 60 * s + 5 * s, false), "3 h 12 m 5 s");
        assert_eq!(duration_text(3 * 3600 * s + 5 * s, false), "3 h 5 s", "a zero unit is left out");
        assert_eq!(duration_text(5 * s + s / 4, false), "5.25 s");
        assert_eq!(duration_text(60 * s + s / 2, false), "1 m 0.5 s");
        // Three units at most, the smallest dropped (not rounded).
        assert_eq!(duration_text(86_400 * s + 3600 * s + 120 * s + 7 * s, false), "1 day 1 h 2 m");
        assert_eq!(duration_text(15 * 86_400 * s, false), "15 days");
        assert_eq!(duration_text(366 * 86_400 * s, false), "366 days", "no months or years");
        assert_eq!(duration_text(15 * 86_400 * s, true), "15 days");
        assert_eq!(duration_text(0, true), "0 days");
    }

    #[test]
    fn iso_durations_are_signed_and_exact() {
        let s = NANOS_PER_SECOND as i128;
        assert_eq!(iso_duration(0, false), "PT0S");
        assert_eq!(iso_duration(11_525 * s + s / 4, false), "PT3H12M5.25S");
        assert_eq!(iso_duration(-(11_525 * s + s / 4), false), "-PT3H12M5.25S");
        assert_eq!(iso_duration(15 * 86_400 * s, false), "P15D");
        assert_eq!(iso_duration(15 * 86_400 * s, true), "P15D");
        assert_eq!(iso_duration(86_400 * s + 3600 * s, false), "P1DT1H");
        assert_eq!(iso_duration(60 * s, false), "PT1M");
        assert_eq!(iso_duration(250_000_000, false), "PT0.25S");
        assert_eq!(iso_duration(1_500, false), "PT0.0000015S");
    }

    #[test]
    fn timestamps_say_which_is_later() {
        assert_eq!(chip("2026-12-04 10:15:30", "2026-12-04 13:27:35").as_deref(), Some("Right is 3 h 12 m 5 s later"));
        assert_eq!(chip("2026-12-04 13:27:35", "2026-12-04 10:15:30").as_deref(), Some("Right is 3 h 12 m 5 s earlier"));
        assert_eq!(chip("2026-12-04 10:15:30", "2026-12-04T10:15:30").as_deref(), Some("Same time"));
        assert_eq!(chip("2026-12-04 10:15:30.000", "2026-12-04 10:15:30.250").as_deref(), Some("Right is 250 ms later"));
        assert_eq!(chip("2026-12-04 10:15:30.000000", "2026-12-04 10:15:30.000001500").as_deref(), Some("Right is 1.5 µs later"));
    }

    #[test]
    fn dates_compare_in_days_across_a_leap_day() {
        assert_eq!(chip("2026-12-20", "2026-12-05").as_deref(), Some("Right is 15 days earlier"));
        assert_eq!(chip("2026-12-05", "2026-12-06").as_deref(), Some("Right is 1 day later"));
        assert_eq!(chip("2024-02-28", "2024-03-01").as_deref(), Some("Right is 2 days later"), "2024 has a 29th of February");
        assert_eq!(chip("2025-02-28", "2025-03-01").as_deref(), Some("Right is 1 day later"));
        assert_eq!(chip("2026-12-05", "2026-12-05").as_deref(), Some("Same time"));
        // A date and a date-time: a distance in time, not in days only.
        assert_eq!(chip("2026-12-05", "2026-12-05 06:30:00").as_deref(), Some("Right is 6 h 30 m later"));
    }

    #[test]
    fn different_offsets_compare_as_instants() {
        let delta = lr(&side("2026-12-04 10:00:00+07:00"), &side("2026-12-04 10:00:00+00:00"), &utc()).unwrap();
        assert_eq!(delta.text, "Right is 7 h later");
        assert!(delta.tooltip.contains("Left (UTC): 2026-12-04T03:00:00Z"), "{}", delta.tooltip);
        assert!(delta.tooltip.contains("Right (UTC): 2026-12-04T10:00:00Z"), "{}", delta.tooltip);
        assert!(delta.tooltip.contains("in UTC"), "{}", delta.tooltip);
        assert_eq!(delta.copy, "PT7H");
        // The same offset: nothing to explain.
        let same = lr(&side("2026-12-04 10:00:00+07:00"), &side("2026-12-04 11:00:00+07:00"), &utc()).unwrap();
        assert!(!same.tooltip.contains("in UTC"), "{}", same.tooltip);
    }

    #[test]
    fn a_value_without_a_zone_is_read_in_the_display_zone() {
        // Bangkok is +07:00 all year: 10:00 there is 03:00 UTC.
        let bangkok = zone("Asia/Bangkok");
        let delta = lr(&side("2026-12-04 10:00:00"), &side("2026-12-04T03:00:00Z"), &bangkok).unwrap();
        assert_eq!(delta.text, "Same time");
        assert!(delta.tooltip.contains("Asia/Bangkok"), "{}", delta.tooltip);
        let reverse = lr(&side("2026-12-04T03:00:00Z"), &side("2026-12-04 11:00:00"), &bangkok).unwrap();
        assert_eq!(reverse.text, "Right is 1 h later");
        // Two values without a zone never meet a zone: the wall clocks differ by what they differ by.
        assert_eq!(lr(&side("2026-03-08 01:00:00"), &side("2026-03-08 04:00:00"), &zone("America/New_York")).unwrap().text, "Right is 3 h later");
    }

    #[test]
    fn a_zone_that_changes_its_clocks_places_a_value_by_the_rules_of_that_day() {
        // New York: 2026-03-08 02:30 does not exist (clocks jump from 02:00 to 03:00).
        let new_york = zone("America/New_York");
        let delta = lr(&side("2026-03-08 00:00:00"), &side("2026-03-09T04:00:00Z"), &new_york).unwrap();
        assert_eq!(delta.text, "Right is 23 h later", "midnight to midnight on a day with 23 hours");
        assert_eq!(lr(&side("2026-03-08 02:30:00"), &side("2026-03-08T17:00:00Z"), &new_york), None, "a skipped time has no instant");
    }

    #[test]
    fn an_integer_is_a_date_only_in_a_converted_column() {
        let column = utc();
        let epoch = |text| Side { text, time: Some(&column), float: false };
        let delta = lr(&epoch("1752033379"), &epoch("1752044179"), &utc()).unwrap();
        assert_eq!(delta.text, "Right is 3 h later");
        // From the clipboard the same digits are numbers.
        assert_eq!(chip("1752033379", "1752044179").as_deref(), Some("Right − Left = +10800 (+0.0%)"));
        // A date and an integer have no common kind.
        assert_eq!(chip("2026-12-04 10:00:00", "1752044179"), None);
        assert!(lr(&side("2026-12-04 10:00:00"), &epoch("1752044179"), &utc()).is_some(), "a converted column's integer is an instant");
    }

    #[test]
    fn times_of_day_compare_with_each_other() {
        assert_eq!(chip("10:15:30", "13:27:35").as_deref(), Some("Right is 3 h 12 m 5 s later"));
        assert_eq!(chip("23:59:59.5", "00:00:00").as_deref(), Some("Right is 23 h 59 m 59.5 s earlier"));
        assert_eq!(chip("10:15", "10:15:00").as_deref(), Some("Same time"));
        assert_eq!(chip("10:15:30", "2026-12-04 10:15:30"), None);
        assert_eq!(chip("24:00:00", "10:00:00"), None);
        assert_eq!(chip("10:15:30Z", "10:15:30"), None);
    }

    #[test]
    fn numbers_subtract_as_exact_decimals() {
        assert_eq!(chip("100", "112.5").as_deref(), Some("Right − Left = +12.5 (+12.5%)"));
        assert_eq!(chip("112.5", "100").as_deref(), Some("Right − Left = -12.5 (-11.1%)"));
        assert_eq!(chip("0.1", "0.3").as_deref(), Some("Right − Left = +0.2 (+200.0%)"), "no binary float noise");
        assert_eq!(chip("9007199254740993", "9007199254740994").as_deref(), Some("Right − Left = +1 (+0.0%)"));
        assert_eq!(chip("-4", "-2").as_deref(), Some("Right − Left = +2 (+50.0%)"), "the percent is over the size of left");
        assert_eq!(chip("1000", "1032").as_deref(), Some("Right − Left = +32 (+3.2%)"));
    }

    #[test]
    fn a_zero_left_has_no_percent_and_equal_values_say_so() {
        assert_eq!(chip("0", "5").as_deref(), Some("Right − Left = +5"));
        assert_eq!(chip("0.00", "-5").as_deref(), Some("Right − Left = -5"));
        assert_eq!(chip("7", "7").as_deref(), Some("Equal"));
        // The text diff shows a difference here; the numbers do not have one.
        assert_eq!(chip("1.0", "1.00").as_deref(), Some("Equal as numbers"));
        let delta = lr(&side("1.0"), &side("1.00"), &utc()).unwrap();
        assert_eq!(delta.copy, "0");
    }

    #[test]
    fn float_columns_and_exponents_are_approximate() {
        let float = |text| Side { text, time: None, float: true };
        assert_eq!(lr(&float("0.1"), &float("0.3"), &utc()).unwrap().text, "Right − Left = ≈+0.2 (+200.0%)");
        assert_eq!(lr(&float("1.5"), &float("1.5"), &utc()).unwrap().text, "Equal");
    }

    #[test]
    fn the_value_panel_calls_the_sides_a_and_b() {
        let ab = |left: &str, right: &str| between(&side(left), &side(right), &utc(), Names::AB).unwrap();
        let later = ab("2026-12-04 10:15:30", "2026-12-04 13:27:35");
        assert_eq!(later.text, "B is 3 h 12 m 5 s later");
        assert!(later.tooltip.starts_with("A (UTC): 2026-12-04T10:15:30Z\nB (UTC): 2026-12-04T13:27:35Z\n"), "{}", later.tooltip);
        assert_eq!(ab("2026-12-20", "2026-12-05").text, "B is 15 days earlier");
        assert_eq!(ab("10:15:30", "13:27:35").tooltip.lines().take(2).collect::<Vec<_>>(), ["A: 10:15:30", "B: 13:27:35"]);
        let number = ab("100", "112.5");
        assert_eq!(number.text, "B − A = +12.5 (+12.5%)");
        assert!(number.tooltip.starts_with("A: 100\nB: 112.5\n"), "{}", number.tooltip);
        assert_eq!(ab("1.0", "1.00").text, "Equal as numbers");
        assert_eq!(chip("1e2", "1.5e2").as_deref(), Some("Right − Left = +50 (+50.0%)"));
        let huge = "1".repeat(50);
        assert!(chip(&huge, "1").is_some(), "more digits than an exact decimal holds falls back to floats");
    }

    #[test]
    fn what_is_not_a_short_scalar_of_one_kind_has_no_delta() {
        assert_eq!(chip("abc", "abd"), None);
        assert_eq!(chip("5", "abc"), None);
        assert_eq!(chip("", "5"), None);
        assert_eq!(chip("{\"a\":1}", "{\"a\":2}"), None);
        assert_eq!(chip("1\n2", "3"), None);
        assert_eq!(chip("007", "8"), None, "zero-padded digits are an identifier");
        assert_eq!(chip("NaN", "1"), None);
        let long = format!("{}1", "0".repeat(300));
        assert_eq!(chip(&long, "1"), None, "a long value is never parsed");
    }

    #[test]
    fn the_footer_span_names_a_pair_a_gap() {
        let s = NANOS_PER_SECOND as i128;
        assert_eq!(span_label(0, 11_520 * s, 5, false), "Span 3 h 12 m");
        assert_eq!(span_label(0, 11_520 * s, 2, false), "Gap 3 h 12 m");
        assert_eq!(span_label(0, 3 * 86_400 * s, 3, true), "Span 3 days");
        let tip = span_tooltip(0, 11_525 * s, |at| at.to_string());
        assert_eq!(tip, "Earliest: 1970-01-01T00:00:00Z\nLatest: 1970-01-01T03:12:05Z\nExact span: 11525 s (PT3H12M5S)");
    }
}
