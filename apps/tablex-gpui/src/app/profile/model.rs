//! What a profile is made of (no GPUI, no driver): the numbers of a column, the histogram, and the text of the report that is copied.

use super::sql::{Field, Kind, StatsPlan, BUCKETS};
use crate::chart_data::{format_number, format_time};

/// What was read of the table.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Scope {
    /// The rows of the table, exactly, when it was counted (a table of at most `SAMPLE_ABOVE` rows).
    pub(in crate::app) total: Option<u64>,
    /// What the server's catalog says of the rows, when it was asked and answered.
    pub(in crate::app) estimate: Option<u64>,
    /// The rows of the sample; `None`: the whole table was read.
    pub(in crate::app) sample: Option<u64>,
    /// The table has more rows than were read exactly, and the distinct counts may be approximate.
    pub(in crate::app) approximate: bool,
    /// The sample is drawn by page (`TABLESAMPLE`), with this percentage.
    pub(in crate::app) percent: Option<f64>,
}

/// One column's numbers.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct ColumnProfile {
    pub(in crate::app) name: String,
    pub(in crate::app) data_type: String,
    pub(in crate::app) kind: Kind,
    /// The rows read.
    pub(in crate::app) rows: u64,
    pub(in crate::app) non_null: u64,
    pub(in crate::app) distinct: Option<u64>,
    /// The distinct count is the engine's approximation.
    pub(in crate::app) approximate: bool,
    pub(in crate::app) min: Option<String>,
    pub(in crate::app) max: Option<String>,
    pub(in crate::app) avg: Option<String>,
    pub(in crate::app) median: Option<String>,
    pub(in crate::app) len_min: Option<u64>,
    pub(in crate::app) len_max: Option<u64>,
    pub(in crate::app) len_avg: Option<f64>,
    /// The most frequent values and their counts, the most frequent first.
    pub(in crate::app) top: Vec<(String, u64)>,
    /// What went wrong reading it (the numbers it has are the ones that were read before).
    pub(in crate::app) error: Option<String>,
}

fn parse_count(text: &str) -> Option<u64> {
    let text = text.trim();
    text.parse::<u64>().ok().or_else(|| text.parse::<f64>().ok().filter(|value| value.is_finite() && *value >= 0.0).map(|value| value.round() as u64))
}

fn parse_float(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|value| value.is_finite())
}

/// A count with a comma between the thousands (`1,234,567`).
pub(in crate::app) fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// An average as it is shown: four decimals at most.
fn round_text(value: f64) -> String {
    let text = format!("{value:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// `secs` since 1970 as a date (alone at midnight) or a timestamp.
pub(in crate::app) fn time_text(secs: f64) -> String {
    format_time((secs * 1_000_000.0).round() as i64)
}

impl ColumnProfile {
    pub(in crate::app) fn new(name: &str, data_type: &str, kind: Kind) -> Self {
        Self {
            name: name.to_owned(),
            data_type: data_type.to_owned(),
            kind,
            rows: 0,
            non_null: 0,
            distinct: None,
            approximate: false,
            min: None,
            max: None,
            avg: None,
            median: None,
            len_min: None,
            len_max: None,
            len_avg: None,
            top: Vec::new(),
            error: None,
        }
    }

    /// Takes the cells of the row `plan` asked for.
    pub(in crate::app) fn apply_stats(&mut self, plan: &StatsPlan, row: &[Option<String>]) {
        for (field, cell) in plan.fields.iter().zip(row) {
            let Some(text) = cell.as_deref() else { continue };
            match field {
                Field::Rows => self.rows = parse_count(text).unwrap_or(0),
                Field::NonNull => self.non_null = parse_count(text).unwrap_or(0),
                Field::Distinct => {
                    self.distinct = parse_count(text);
                    self.approximate = plan.approximate;
                }
                Field::Min => self.min = Some(text.to_owned()),
                Field::Max => self.max = Some(text.to_owned()),
                Field::Avg => {
                    self.avg = parse_float(text).map(|value| if self.kind == Kind::Date { time_text(value) } else { round_text(value) });
                }
                Field::LenMin => self.len_min = parse_count(text),
                Field::LenMax => self.len_max = parse_count(text),
                Field::LenAvg => self.len_avg = parse_float(text),
            }
        }
    }

    /// The `(value, count)` rows of the most frequent values.
    pub(in crate::app) fn apply_top(&mut self, rows: &[Vec<Option<String>>]) {
        self.top = rows
            .iter()
            .filter_map(|row| {
                let value = row.first()?.clone().unwrap_or_default();
                Some((value, parse_count(row.get(1)?.as_deref()?)?))
            })
            .collect();
    }

    pub(in crate::app) fn nulls(&self) -> u64 {
        self.rows.saturating_sub(self.non_null)
    }

    /// The share of the rows that are NULL, 0 to 100.
    pub(in crate::app) fn null_percent(&self) -> f64 {
        if self.rows == 0 {
            0.0
        } else {
            100.0 * self.nulls() as f64 / self.rows as f64
        }
    }

    /// The lengths as `min / avg / max`.
    pub(in crate::app) fn length_text(&self) -> Option<String> {
        Some(format!("{} / {} / {}", self.len_min?, round_text(self.len_avg?), self.len_max?))
    }

    /// The smallest, the largest and the middle value: the numbers of a histogram's range, when the column has them.
    pub(in crate::app) fn has_histogram(&self) -> bool {
        matches!(self.kind, Kind::Number | Kind::Date) && self.non_null > 0
    }
}

// ---- the histogram ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Bucket {
    /// The bar's name on the axis.
    pub(in crate::app) axis: String,
    /// The range, as the tooltip says it.
    pub(in crate::app) label: String,
    pub(in crate::app) count: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Histogram {
    pub(in crate::app) buckets: Vec<Bucket>,
}

/// How a range is cut into bars.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::app) struct BucketPlan {
    pub(in crate::app) low: f64,
    pub(in crate::app) width: f64,
    pub(in crate::app) count: u64,
}

/// `BUCKETS` equal bars over `low..=high`, fewer for integers with fewer values than that. `None`: the range is a point (one bar,
/// no statement needed) or not a range at all.
pub(in crate::app) fn bucket_plan(low: f64, high: f64, integer: bool) -> Option<BucketPlan> {
    if !(low.is_finite() && high.is_finite()) || high <= low {
        return None;
    }
    if integer {
        let span = high - low + 1.0;
        let count = (span.min(BUCKETS as f64)) as u64;
        Some(BucketPlan { low, width: span / count as f64, count })
    } else {
        Some(BucketPlan { low, width: (high - low) / BUCKETS as f64, count: BUCKETS })
    }
}

fn value_text(kind: Kind, value: f64) -> String {
    if kind == Kind::Date {
        time_text(value)
    } else if value.abs() >= 100.0 {
        format_number(value.round())
    } else {
        format_number((value * 1000.0).round() / 1000.0)
    }
}

/// The bars of `plan` with the counts the server answered (`(bucket, rows)`; a bucket past the last, which the largest value falls
/// in for a float range, goes to the last one).
pub(in crate::app) fn histogram(kind: Kind, integer: bool, plan: BucketPlan, answered: &[(f64, u64)]) -> Histogram {
    let mut counts = vec![0u64; plan.count as usize];
    for (bucket, rows) in answered {
        if bucket.is_finite() {
            let at = (*bucket as i64).clamp(0, plan.count as i64 - 1) as usize;
            counts[at] += rows;
        }
    }
    let buckets = counts
        .into_iter()
        .enumerate()
        .map(|(at, count)| {
            let from = plan.low + at as f64 * plan.width;
            let to = from + plan.width;
            // A day or more apart: the date alone is what the axis can hold.
            let axis = if kind == Kind::Date && plan.width >= 86_400.0 { value_text(kind, from).chars().take(10).collect() } else { value_text(kind, from) };
            let label = if integer && plan.width <= 1.0 {
                axis.clone()
            } else if integer {
                format!("{axis} – {}", value_text(kind, (to - 1.0).max(from)))
            } else {
                format!("{axis} – {}", value_text(kind, to))
            };
            Bucket { axis, label, count }
        })
        .collect();
    Histogram { buckets }
}

/// The bar of a column whose values are all one: a single bar with every row.
pub(in crate::app) fn single_bar(kind: Kind, value: f64, rows: u64) -> Histogram {
    let text = value_text(kind, value);
    Histogram { buckets: vec![Bucket { axis: text.clone(), label: text, count: rows }] }
}

// ---- the text that is copied -----------------------------------------------------------------------------

const HEADERS: [&str; 12] = ["Column", "Type", "Rows", "NULL", "NULL %", "Distinct", "Min", "Max", "Average", "Median", "Length (min / avg / max)", "Top values"];

fn cells(column: &ColumnProfile) -> [String; 12] {
    let distinct = column.distinct.map(|count| if column.approximate { format!("~{count}") } else { count.to_string() }).unwrap_or_default();
    let top = column.top.iter().map(|(value, count)| format!("{} ({count})", one_line(value))).collect::<Vec<_>>().join("; ");
    [
        column.name.clone(),
        column.data_type.clone(),
        column.rows.to_string(),
        column.nulls().to_string(),
        format!("{:.1}", column.null_percent()),
        distinct,
        column.min.as_deref().map(one_line).unwrap_or_default(),
        column.max.as_deref().map(one_line).unwrap_or_default(),
        column.avg.clone().unwrap_or_default(),
        column.median.as_deref().map(one_line).unwrap_or_default(),
        column.length_text().unwrap_or_default(),
        top,
    ]
}

fn one_line(text: &str) -> String {
    text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect()
}

/// The profile as a Markdown table, under a heading that says what it is of.
pub(in crate::app) fn markdown(title: &str, note: &str, columns: &[ColumnProfile]) -> String {
    let escape = |text: &str| text.replace('|', "\\|");
    let mut out = format!("# {title}\n\n");
    if !note.is_empty() {
        out.push_str(note);
        out.push_str("\n\n");
    }
    out.push_str(&format!("| {} |\n", HEADERS.join(" | ")));
    out.push_str(&format!("|{}\n", " --- |".repeat(HEADERS.len())));
    for column in columns {
        let row: Vec<String> = cells(column).iter().map(|cell| escape(cell)).collect();
        out.push_str(&format!("| {} |\n", row.join(" | ")));
    }
    out
}

/// The profile as CSV (RFC 4180: a field with a comma, a quote or a line break is quoted).
pub(in crate::app) fn csv(columns: &[ColumnProfile]) -> String {
    let field = |text: &str| {
        if text.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", text.replace('"', "\"\""))
        } else {
            text.to_owned()
        }
    };
    let mut out = HEADERS.iter().map(|header| field(header)).collect::<Vec<_>>().join(",");
    out.push_str("\r\n");
    for column in columns {
        out.push_str(&cells(column).iter().map(|cell| field(cell)).collect::<Vec<_>>().join(","));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::profile::sql::{Source, Sample};
    use crate::connections::ConnectionKind;

    fn plan(kind: Kind) -> StatsPlan {
        Source::new(ConnectionKind::Postgres, "\"t\"".into(), Sample::Whole, false).stats("c", kind).unwrap()
    }

    fn row(cells: &[Option<&str>]) -> Vec<Option<String>> {
        cells.iter().map(|cell| cell.map(str::to_owned)).collect()
    }

    #[test]
    fn the_cells_of_a_numbers_row_land_in_its_fields() {
        let mut column = ColumnProfile::new("qty", "integer", Kind::Number);
        column.apply_stats(&plan(Kind::Number), &row(&[Some("200"), Some("150"), Some("12"), Some("1"), Some("99"), Some("33.333333333")]));
        assert_eq!((column.rows, column.non_null, column.nulls(), column.distinct), (200, 150, 50, Some(12)));
        assert_eq!((column.min.as_deref(), column.max.as_deref(), column.avg.as_deref()), (Some("1"), Some("99"), Some("33.3333")));
        assert_eq!(column.null_percent(), 25.0);
        assert!(!column.approximate);
        assert!(column.has_histogram());
    }

    #[test]
    fn a_date_average_is_a_date_and_a_text_has_lengths() {
        let mut date = ColumnProfile::new("at", "timestamp", Kind::Date);
        date.apply_stats(&plan(Kind::Date), &row(&[Some("2"), Some("2"), Some("2"), Some("2024-01-01"), Some("2024-01-03"), Some("1704196800")]));
        assert_eq!(date.avg.as_deref(), Some("2024-01-02 12:00:00"));
        let mut text = ColumnProfile::new("name", "text", Kind::Text);
        text.apply_stats(&plan(Kind::Text), &row(&[Some("3"), Some("3"), Some("3"), Some("a"), Some("ccc"), Some("1"), Some("3"), Some("2.0")]));
        assert_eq!(text.length_text().as_deref(), Some("1 / 2 / 3"));
        assert!(!text.has_histogram());
        // A NULL aggregate (an empty column) leaves the field empty; a count that arrives as a float is a count.
        let mut empty = ColumnProfile::new("qty", "integer", Kind::Number);
        empty.apply_stats(&plan(Kind::Number), &row(&[Some("0"), Some("0"), Some("0"), None, None, None]));
        assert_eq!((empty.rows, empty.min.as_deref(), empty.avg.as_deref(), empty.null_percent()), (0, None, None, 0.0));
        assert_eq!(parse_count("12.0"), Some(12));
        assert_eq!((grouped(0), grouped(999), grouped(1_000), grouped(1_234_567)), ("0".to_owned(), "999".to_owned(), "1,000".to_owned(), "1,234,567".to_owned()));
    }

    #[test]
    fn the_top_values_keep_their_order_and_a_null_value_is_empty() {
        let mut column = ColumnProfile::new("status", "text", Kind::Text);
        column.apply_top(&[row(&[Some("paid"), Some("7")]), row(&[Some("open"), Some("3")]), row(&[None, Some("1")]), row(&[Some("bad"), None])]);
        assert_eq!(column.top, [("paid".to_owned(), 7), ("open".to_owned(), 3), (String::new(), 1)]);
    }

    #[test]
    fn a_range_is_cut_into_twenty_bars_or_one_per_integer() {
        let float = bucket_plan(0.0, 10.0, false).unwrap();
        assert_eq!((float.count, float.width), (20, 0.5));
        let ints = bucket_plan(1.0, 5.0, true).unwrap();
        assert_eq!((ints.count, ints.width), (5, 1.0));
        let many = bucket_plan(0.0, 999.0, true).unwrap();
        assert_eq!((many.count, many.width), (20, 50.0));
        assert_eq!(bucket_plan(3.0, 3.0, true), None);
        assert_eq!(bucket_plan(f64::NEG_INFINITY, 3.0, false), None);
    }

    #[test]
    fn the_histogram_counts_land_in_their_bars_and_the_largest_value_in_the_last() {
        let plan = bucket_plan(0.0, 10.0, false).unwrap();
        let shown = histogram(Kind::Number, false, plan, &[(0.0, 4), (3.0, 2), (20.0, 5), (f64::NAN, 9), (-1.0, 1)]);
        let counts: Vec<u64> = shown.buckets.iter().map(|bucket| bucket.count).collect();
        assert_eq!(counts.len(), 20);
        assert_eq!((counts[0], counts[3], counts[19]), (5, 2, 5), "a bucket past the end goes to the last, one before the start to the first");
        assert_eq!(shown.buckets[1].label, "0.5 – 1");
        let ints = histogram(Kind::Number, true, bucket_plan(1.0, 5.0, true).unwrap(), &[(0.0, 1), (4.0, 2)]);
        assert_eq!(ints.buckets.iter().map(|bucket| bucket.label.as_str()).collect::<Vec<_>>(), ["1", "2", "3", "4", "5"]);
        let wide = histogram(Kind::Number, true, bucket_plan(0.0, 999.0, true).unwrap(), &[]);
        assert_eq!(wide.buckets[1].label, "50 – 99");
        // Dates are written as dates.
        let days = histogram(Kind::Date, false, bucket_plan(1_704_067_200.0, 1_704_067_200.0 + 20.0 * 86_400.0, false).unwrap(), &[(0.0, 1)]);
        assert_eq!(days.buckets[0].label, "2024-01-01 – 2024-01-02");
        assert_eq!(single_bar(Kind::Number, 7.0, 3).buckets[0].label, "7");
    }

    #[test]
    fn the_report_is_a_markdown_table_and_csv_with_the_awkward_cells_escaped() {
        let mut column = ColumnProfile::new("note", "text", Kind::Text);
        column.rows = 10;
        column.non_null = 8;
        column.distinct = Some(5);
        column.approximate = true;
        column.min = Some("a|b".to_owned());
        column.max = Some("line\nbreak, \"quoted\"".to_owned());
        column.top = vec![("x".to_owned(), 4), ("y;z".to_owned(), 2)];
        let md = markdown("Profile of orders", "Sample of 100 rows", &[column.clone()]);
        assert!(md.starts_with("# Profile of orders\n\nSample of 100 rows\n\n| Column | Type | Rows |"), "{md}");
        assert!(md.contains("| note | text | 10 | 2 | 20.0 | ~5 | a\\|b | line break, \"quoted\" |  |  |  | x (4); y;z (2) |"), "{md}");
        let csv = csv(&[column]);
        let mut lines = csv.split("\r\n");
        assert!(lines.next().unwrap().starts_with("Column,Type,Rows,NULL,NULL %,Distinct,Min,Max,Average,Median,Length (min / avg / max),Top values"));
        assert_eq!(lines.next().unwrap(), "note,text,10,2,20.0,~5,a|b,\"line break, \"\"quoted\"\"\",,,,x (4); y;z (2)");
    }
}
