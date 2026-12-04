//! The generators of the test data: what a column's generator and its parameter text make, one value (as the text a cell
//! holds) per row. The text goes through the same converter a file import uses, so a generator never has to know a column's
//! SQL type beyond its limits (`limits`: the largest whole number, the digits of a decimal, the length of a `varchar`).

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};

use super::rng::Rng;
use super::words;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Not in the INSERT at all (identity and generated columns).
    Skip,
    /// Not in the INSERT: the column's default fills it.
    ServerDefault,
    Null,
    /// A key picked from the rows of the parent table of a foreign key.
    Reference,
    FirstName,
    LastName,
    FullName,
    Email,
    Phone,
    City,
    Country,
    Url,
    Lorem,
    Integer,
    Decimal,
    Float,
    Boolean,
    Date,
    DateTime,
    Time,
    Uuid,
    Sequence,
    Enum,
    PickList,
    Pattern,
    Json,
    Binary,
    Constant,
}

impl Kind {
    pub const ALL: [Kind; 28] = [
        Self::Skip,
        Self::ServerDefault,
        Self::Null,
        Self::Reference,
        Self::FirstName,
        Self::LastName,
        Self::FullName,
        Self::Email,
        Self::Phone,
        Self::City,
        Self::Country,
        Self::Url,
        Self::Lorem,
        Self::Integer,
        Self::Decimal,
        Self::Float,
        Self::Boolean,
        Self::Date,
        Self::DateTime,
        Self::Time,
        Self::Uuid,
        Self::Sequence,
        Self::Enum,
        Self::PickList,
        Self::Pattern,
        Self::Json,
        Self::Binary,
        Self::Constant,
    ];

    /// The column is left out of the INSERT.
    pub fn omitted(self) -> bool {
        matches!(self, Self::Skip | Self::ServerDefault)
    }

    /// Generators whose values can be told apart from each other often enough for a column that must be unique.
    pub fn can_be_unique(self) -> bool {
        matches!(self, Self::Sequence | Self::Uuid | Self::Email | Self::Integer | Self::Decimal | Self::Date | Self::DateTime | Self::Pattern | Self::Reference | Self::Skip | Self::ServerDefault)
    }
}

/// What a column's type allows, read from its type name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Characters of a `varchar(n)`.
    pub max_len: Option<usize>,
    /// The smallest and largest whole number the type holds (`tinyint` -128..=127, unsigned ones from 0).
    pub int: (i64, i64),
    /// Precision and scale of a `decimal(p, s)`.
    pub digits: Option<(u32, u32)>,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_len: None, int: (i64::MIN, i64::MAX), digits: None }
    }
}

/// The limits of the type named `data_type` (`varchar(40)`, `int unsigned`, `numeric(10,2)`).
pub fn limits(data_type: &str) -> Limits {
    // ClickHouse wraps a type: `Nullable(Int16)`, `LowCardinality(String)`.
    let mut data_type = data_type.trim();
    while let Some(inner) = ["Nullable(", "LowCardinality("].iter().find_map(|wrapper| data_type.strip_prefix(wrapper)) {
        data_type = inner.strip_suffix(')').unwrap_or(inner).trim();
    }
    let lower = data_type.to_ascii_lowercase();
    let args: Vec<u32> = lower.split_once('(').and_then(|(_, rest)| rest.split_once(')')).map(|(inside, _)| inside.split(',').filter_map(|part| part.trim().parse().ok()).collect()).unwrap_or_default();
    let head = lower.split(['(', ' ']).next().unwrap_or("");
    let unsigned = lower.contains("unsigned") || head.starts_with("uint");
    // `int8` is PostgreSQL's bigint; ClickHouse spells its one-byte integer `Int8`.
    let bits = match head {
        "tinyint" | "int1" => 8,
        _ if data_type.trim_start().starts_with("Int8") => 8,
        "smallint" | "int2" | "smallserial" | "serial2" | "int16" => 16,
        "mediumint" => 24,
        "int" | "integer" | "int4" | "serial" | "serial4" | "int32" => 32,
        "uint8" => 8,
        "uint16" => 16,
        "uint32" => 32,
        _ => 64,
    };
    let int = match (unsigned, bits) {
        (_, 64) if unsigned => (0, i64::MAX),
        (_, 64) => (i64::MIN, i64::MAX),
        (true, bits) => (0, (1i64 << bits) - 1),
        (false, bits) => (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1),
    };
    let text = head.contains("char") || head == "string" || head == "bpchar";
    let max_len = if text { args.first().map(|&n| n as usize).filter(|&n| n > 0) } else { None };
    let digits = matches!(head, "decimal" | "numeric" | "dec" | "fixed" | "number").then(|| (args.first().copied().unwrap_or(10), args.get(1).copied().unwrap_or(0))).filter(|(precision, _)| *precision > 0);
    Limits { max_len, int, digits }
}

/// Everything a generator needs to know about its column.
#[derive(Debug, Clone)]
pub struct ColumnSpec {
    pub name: String,
    pub kind: Kind,
    /// The text of the parameters: its form depends on the generator (see [`default_params`]).
    pub params: String,
    pub null_percent: f64,
    pub limits: Limits,
    /// Values of the column must be told apart (an email then carries the row's number).
    pub unique: bool,
}

/// Why a generator cannot be built or cannot go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The parameters are not `low..high` (whole numbers or decimals).
    Range,
    /// The parameter is not a whole number.
    Number,
    /// A bound is not a date (`2024-01-31`, or with `12:30:00`).
    Date,
    /// A pick list or an enum with nothing in it.
    EmptyList,
    /// The values of a unique column ran out: every draw was a repeat.
    Exhausted,
    /// The parent of a foreign key has no rows, and the column does not take NULL.
    NoParent(String),
}

/// A problem in a column (or, for [`Problem::Exhausted`], in the columns of a unique key, joined with commas).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenError {
    pub column: String,
    pub problem: Problem,
}

/// The parameter text a generator starts with.
pub fn default_params(kind: Kind, limits: &Limits) -> String {
    let now = Utc::now();
    match kind {
        Kind::Integer => {
            let (low, high) = (1.max(limits.int.0), 1_000_000.min(limits.int.1));
            format!("{low}..{high}")
        }
        Kind::Decimal => {
            let high = decimal_ceiling(limits).min(10_000.0);
            format!("0..{high}")
        }
        Kind::Float => "0..1000".to_owned(),
        Kind::Boolean => "50".to_owned(),
        Kind::Date => format!("{}..{}", (now - Duration::days(365)).format("%Y-%m-%d"), now.format("%Y-%m-%d")),
        Kind::DateTime => format!("{}..{}", (now - Duration::days(365)).format("%Y-%m-%d %H:%M:%S"), now.format("%Y-%m-%d %H:%M:%S")),
        Kind::Sequence => "1,1".to_owned(),
        Kind::Lorem => "3..8".to_owned(),
        Kind::Pattern => "???-####".to_owned(),
        Kind::Binary => "16".to_owned(),
        Kind::Constant => "x".to_owned(),
        _ => String::new(),
    }
}

/// The largest number a decimal column holds, as a float.
fn decimal_ceiling(limits: &Limits) -> f64 {
    match limits.digits {
        Some((precision, scale)) => 10f64.powi(precision.saturating_sub(scale).min(15) as i32) - 1.0,
        None => 1e9,
    }
}

enum Plan {
    Omit,
    Null,
    Reference,
    Name(Kind),
    Lorem(i64, i64),
    Int(i64, i64),
    Decimal(f64, f64, usize),
    Float(f64, f64),
    Bool(f64),
    Date(i64, i64),
    DateTime(i64, i64),
    Time,
    Uuid,
    Sequence(i64, i64),
    Pick(Vec<String>),
    Pattern(Vec<char>),
    Json,
    Binary(usize),
    Constant(String),
}

fn split_range(params: &str) -> Option<(&str, &str)> {
    let (low, high) = params.split_once("..")?;
    Some((low.trim(), high.trim()))
}

fn number_range(params: &str, default: (f64, f64)) -> Result<(f64, f64), Problem> {
    if params.trim().is_empty() {
        return Ok(default);
    }
    let (low, high) = split_range(params).ok_or(Problem::Range)?;
    let (low, high) = (low.parse::<f64>().map_err(|_| Problem::Range)?, high.parse::<f64>().map_err(|_| Problem::Range)?);
    if !low.is_finite() || !high.is_finite() {
        return Err(Problem::Range);
    }
    Ok(if low <= high { (low, high) } else { (high, low) })
}

fn int_range(params: &str, default: (i64, i64)) -> Result<(i64, i64), Problem> {
    if params.trim().is_empty() {
        return Ok(default);
    }
    let (low, high) = split_range(params).ok_or(Problem::Range)?;
    let (low, high) = (low.parse::<i64>().map_err(|_| Problem::Range)?, high.parse::<i64>().map_err(|_| Problem::Range)?);
    Ok(if low <= high { (low, high) } else { (high, low) })
}

/// Seconds since the epoch of `2024-01-31` or `2024-01-31 12:30:00` (also with a `T`).
fn instant(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0).map(|moment| moment.and_utc().timestamp());
    }
    ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M"].iter().find_map(|format| NaiveDateTime::parse_from_str(text, format).ok()).map(|moment| moment.and_utc().timestamp())
}

fn instant_range(params: &str, kind: Kind, limits: &Limits) -> Result<(i64, i64), Problem> {
    let params = if params.trim().is_empty() { default_params(kind, limits) } else { params.to_owned() };
    let (low, high) = split_range(&params).ok_or(Problem::Range)?;
    let (low, high) = (instant(low).ok_or(Problem::Date)?, instant(high).ok_or(Problem::Date)?);
    Ok(if low <= high { (low, high) } else { (high, low) })
}

fn compile(spec: &ColumnSpec) -> Result<Plan, Problem> {
    let limits = &spec.limits;
    Ok(match spec.kind {
        Kind::Skip | Kind::ServerDefault => Plan::Omit,
        Kind::Null => Plan::Null,
        Kind::Reference => Plan::Reference,
        Kind::FirstName | Kind::LastName | Kind::FullName | Kind::Email | Kind::Phone | Kind::City | Kind::Country | Kind::Url => Plan::Name(spec.kind),
        Kind::Lorem => {
            let (low, high) = int_range(&spec.params, (3, 8))?;
            Plan::Lorem(low.max(1), high.max(1))
        }
        Kind::Integer => {
            let fallback = (1.max(limits.int.0), 1_000_000.min(limits.int.1));
            let (low, high) = int_range(&spec.params, fallback)?;
            // Clamped to the type: a `tinyint` never gets 1,000.
            let (low, high) = (low.clamp(limits.int.0, limits.int.1), high.clamp(limits.int.0, limits.int.1));
            Plan::Int(low, high)
        }
        Kind::Decimal => {
            let ceiling = decimal_ceiling(limits);
            let (low, high) = number_range(&spec.params, (0.0, ceiling.min(10_000.0)))?;
            Plan::Decimal(low.clamp(-ceiling, ceiling), high.clamp(-ceiling, ceiling), limits.digits.map_or(2, |(_, scale)| scale as usize))
        }
        Kind::Float => {
            let (low, high) = number_range(&spec.params, (0.0, 1000.0))?;
            Plan::Float(low, high)
        }
        Kind::Boolean => {
            let percent = if spec.params.trim().is_empty() { 50.0 } else { spec.params.trim().trim_end_matches('%').parse::<f64>().map_err(|_| Problem::Number)? };
            Plan::Bool(percent.clamp(0.0, 100.0))
        }
        Kind::Date => {
            let (low, high) = instant_range(&spec.params, Kind::Date, limits)?;
            Plan::Date(low.div_euclid(86_400), high.div_euclid(86_400))
        }
        Kind::DateTime => {
            let (low, high) = instant_range(&spec.params, Kind::DateTime, limits)?;
            Plan::DateTime(low, high)
        }
        Kind::Time => Plan::Time,
        Kind::Uuid => Plan::Uuid,
        Kind::Sequence => {
            let params = if spec.params.trim().is_empty() { "1,1" } else { spec.params.as_str() };
            let (start, step) = params.split_once(',').unwrap_or((params, "1"));
            Plan::Sequence(start.trim().parse().map_err(|_| Problem::Number)?, step.trim().parse().map_err(|_| Problem::Number)?)
        }
        Kind::Enum | Kind::PickList => {
            let values: Vec<String> = spec.params.split(',').map(|value| value.trim().to_owned()).filter(|value| !value.is_empty()).collect();
            if values.is_empty() {
                return Err(Problem::EmptyList);
            }
            Plan::Pick(values)
        }
        Kind::Pattern => Plan::Pattern(spec.params.chars().collect()),
        Kind::Json => Plan::Json,
        Kind::Binary => Plan::Binary(if spec.params.trim().is_empty() { 16 } else { spec.params.trim().parse::<usize>().map_err(|_| Problem::Number)?.min(1 << 20) }),
        Kind::Constant => Plan::Constant(spec.params.clone()),
    })
}

/// The values of one column.
pub struct ColumnGen {
    plan: Plan,
    rng: Rng,
    nulls: Rng,
    null_percent: f64,
    max_len: Option<usize>,
    unique: bool,
}

impl ColumnGen {
    pub fn new(spec: &ColumnSpec, seed: u64) -> Result<Self, GenError> {
        let plan = compile(spec).map_err(|problem| GenError { column: spec.name.clone(), problem })?;
        Ok(Self {
            plan,
            rng: Rng::for_column(seed, &spec.name),
            nulls: Rng::for_column(seed, &format!("{}\0null", spec.name)),
            null_percent: spec.null_percent.clamp(0.0, 100.0),
            max_len: spec.limits.max_len,
            unique: spec.unique,
        })
    }

    /// The value of row number `row` (0-based); `None` is NULL. A reference gives `Some("")` when it is not NULL (the keys are
    /// the row maker's to pick).
    pub fn next(&mut self, row: u64) -> Option<String> {
        // Drawn first and always, so the NULL percentage never changes the other values.
        let null = self.null_percent > 0.0 && self.nulls.chance(self.null_percent);
        let value = self.value(row);
        if null {
            return None;
        }
        value.map(|text| match self.max_len {
            Some(max) if text.chars().count() > max => text.chars().take(max).collect::<String>().trim_end().to_owned(),
            _ => text,
        })
    }

    fn value(&mut self, row: u64) -> Option<String> {
        let rng = &mut self.rng;
        Some(match &self.plan {
            Plan::Omit | Plan::Null => return None,
            Plan::Reference => String::new(),
            Plan::Name(kind) => name_value(*kind, rng, self.unique.then_some(row)),
            Plan::Lorem(low, high) => {
                let count = rng.range(*low, *high);
                let mut sentence = (0..count).map(|_| *rng.pick(words::LOREM)).collect::<Vec<_>>().join(" ");
                if let Some(first) = sentence.get_mut(..1) {
                    first.make_ascii_uppercase();
                }
                sentence
            }
            Plan::Int(low, high) => rng.range(*low, *high).to_string(),
            Plan::Decimal(low, high, scale) => format!("{:.*}", scale, low + rng.unit() * (high - low)),
            Plan::Float(low, high) => format!("{:.3}", low + rng.unit() * (high - low)),
            Plan::Bool(percent) => if rng.chance(*percent) { "true" } else { "false" }.to_owned(),
            Plan::Date(low, high) => {
                let day = rng.range(*low, *high);
                DateTime::from_timestamp(day * 86_400, 0)?.format("%Y-%m-%d").to_string()
            }
            Plan::DateTime(low, high) => DateTime::from_timestamp(rng.range(*low, *high), 0)?.format("%Y-%m-%d %H:%M:%S").to_string(),
            Plan::Time => {
                let time = NaiveTime::from_num_seconds_from_midnight_opt(rng.below(86_400) as u32, 0)?;
                format!("{:02}:{:02}:{:02}", time.hour(), time.minute(), time.second())
            }
            Plan::Uuid => {
                let mut bytes = [0u8; 16];
                bytes[..8].copy_from_slice(&rng.next_u64().to_be_bytes());
                bytes[8..].copy_from_slice(&rng.next_u64().to_be_bytes());
                let mut builder = uuid::Builder::from_bytes(bytes);
                builder.set_variant(uuid::Variant::RFC4122).set_version(uuid::Version::Random);
                builder.build().to_string()
            }
            Plan::Sequence(start, step) => start.checked_add(step.checked_mul(i64::try_from(row).ok()?)?)?.to_string(),
            Plan::Pick(values) => rng.pick(values).clone(),
            Plan::Pattern(pattern) => pattern
                .iter()
                .map(|&symbol| match symbol {
                    '#' => char::from(b'0' + rng.below(10) as u8),
                    '?' => char::from(b'a' + rng.below(26) as u8),
                    other => other,
                })
                .collect(),
            Plan::Json => serde_json::json!({
                "id": rng.range(1, 100_000),
                "name": name_value(Kind::FullName, rng, None),
                "active": rng.chance(50.0),
            })
            .to_string(),
            Plan::Binary(bytes) => {
                let mut text = String::with_capacity(2 + bytes * 2);
                text.push_str("0x");
                for _ in 0..*bytes {
                    text.push_str(&format!("{:02x}", rng.below(256)));
                }
                text
            }
            Plan::Constant(text) => text.clone(),
        })
    }
}

fn name_value(kind: Kind, rng: &mut Rng, counter: Option<u64>) -> String {
    match kind {
        Kind::FirstName => (*rng.pick(words::FIRST_NAMES)).to_owned(),
        Kind::LastName => (*rng.pick(words::LAST_NAMES)).to_owned(),
        Kind::FullName => format!("{} {}", rng.pick(words::FIRST_NAMES), rng.pick(words::LAST_NAMES)),
        Kind::Email => {
            let (first, last) = (rng.pick(words::FIRST_NAMES).to_lowercase(), rng.pick(words::LAST_NAMES).to_lowercase());
            let domain = rng.pick(words::DOMAINS);
            // A unique column carries the row's number, so no two rows can share an address.
            match counter {
                Some(row) => format!("{first}.{last}{}@{domain}", row + 1),
                None => format!("{first}.{last}@{domain}"),
            }
        }
        Kind::Phone => format!("+1-555-{:03}-{:04}", rng.below(1000), rng.below(10_000)),
        Kind::City => (*rng.pick(words::CITIES)).to_owned(),
        Kind::Country => (*rng.pick(words::COUNTRIES)).to_owned(),
        _ => format!("https://www.{}/{}", rng.pick(words::DOMAINS), rng.pick(words::LOREM)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(kind: Kind, params: &str, data_type: &str) -> ColumnSpec {
        ColumnSpec { name: "c".into(), kind, params: params.into(), null_percent: 0.0, limits: limits(data_type), unique: false }
    }

    fn take(spec: &ColumnSpec, seed: u64, rows: u64) -> Vec<Option<String>> {
        let mut generator = ColumnGen::new(spec, seed).unwrap();
        (0..rows).map(|row| generator.next(row)).collect()
    }

    #[test]
    fn a_seed_gives_the_same_values_and_another_seed_other_ones() {
        let column = spec(Kind::FullName, "", "text");
        assert_eq!(take(&column, 7, 50), take(&column, 7, 50));
        assert_ne!(take(&column, 7, 50), take(&column, 8, 50));
    }

    #[test]
    fn the_stream_of_a_column_does_not_depend_on_the_others() {
        let a = spec(Kind::Integer, "", "int");
        let mut b = a.clone();
        b.name = "other".into();
        assert_ne!(take(&a, 1, 20), take(&b, 1, 20));
        // The value of a column with the same name and seed is fixed, whatever else the table has.
        assert_eq!(take(&a, 1, 20), take(&a, 1, 20));
    }

    #[test]
    fn whole_numbers_are_clamped_to_the_type() {
        for (data_type, low, high) in [("tinyint", -128, 127), ("tinyint unsigned", 0, 255), ("smallint", -32768, 32767), ("int unsigned", 0, 4_294_967_295)] {
            assert_eq!(limits(data_type).int, (low, high), "{data_type}");
            let values = take(&spec(Kind::Integer, "-1000000..10000000000", data_type), 3, 500);
            assert!(values.iter().flatten().all(|text| (low..=high).contains(&text.parse::<i64>().unwrap())), "{data_type}");
        }
        assert_eq!(limits("bigint").int, (i64::MIN, i64::MAX));
        assert_eq!(limits("int8").int, (i64::MIN, i64::MAX));
        // ClickHouse: sized names, and a type inside `Nullable`.
        for (data_type, low, high) in [("Int8", -128, 127), ("Int16", -32768, 32767), ("Nullable(Int16)", -32768, 32767), ("LowCardinality(Nullable(UInt16))", 0, 65535), ("Int32", i64::from(i32::MIN), i64::from(i32::MAX))] {
            assert_eq!(limits(data_type).int, (low, high), "{data_type}");
        }
        assert_eq!(limits("Nullable(String)").max_len, None);
    }

    #[test]
    fn a_varchar_cuts_the_text_to_its_length() {
        assert_eq!(limits("varchar(5)").max_len, Some(5));
        assert_eq!(limits("character varying(12)").max_len, Some(12));
        assert_eq!(limits("text").max_len, None);
        assert!(take(&spec(Kind::Lorem, "20..30", "varchar(5)"), 1, 100).iter().flatten().all(|text| text.chars().count() <= 5));
    }

    #[test]
    fn decimals_keep_their_scale_and_their_room() {
        assert_eq!(limits("decimal(6,2)").digits, Some((6, 2)));
        let values = take(&spec(Kind::Decimal, "0..99999999", "decimal(6,2)"), 2, 300);
        for text in values.iter().flatten() {
            assert_eq!(text.split_once('.').unwrap().1.len(), 2, "{text}");
            assert!(text.parse::<f64>().unwrap() < 10_000.0, "{text}");
        }
    }

    #[test]
    fn the_null_share_is_close_to_what_was_asked() {
        let mut column = spec(Kind::Integer, "", "int");
        column.null_percent = 20.0;
        let nulls = take(&column, 9, 10_000).iter().filter(|value| value.is_none()).count() as f64 / 100.0;
        assert!((nulls - 20.0).abs() < 2.0, "{nulls}");
    }

    #[test]
    fn the_null_share_does_not_move_the_other_values() {
        let plain = spec(Kind::Integer, "", "int");
        let mut some_null = plain.clone();
        some_null.null_percent = 30.0;
        let (plain, some_null) = (take(&plain, 4, 200), take(&some_null, 4, 200));
        assert!(plain.iter().zip(&some_null).all(|(a, b)| b.is_none() || a == b));
    }

    #[test]
    fn patterns_sequences_and_lists_follow_their_parameters() {
        assert!(take(&spec(Kind::Pattern, "##-??", "text"), 1, 20).iter().flatten().all(|text| {
            let bytes = text.as_bytes();
            bytes.len() == 5 && bytes[..2].iter().all(u8::is_ascii_digit) && bytes[2] == b'-' && bytes[3..].iter().all(u8::is_ascii_lowercase)
        }));
        assert_eq!(take(&spec(Kind::Sequence, "10,5", "int"), 1, 3), [Some("10".into()), Some("15".into()), Some("20".into())]);
        assert!(take(&spec(Kind::PickList, "a, b ,c", "text"), 1, 50).iter().flatten().all(|text| ["a", "b", "c"].contains(&text.as_str())));
    }

    #[test]
    fn emails_use_the_reserved_domains_and_carry_a_counter_when_unique() {
        let mut column = spec(Kind::Email, "", "text");
        assert!(take(&column, 1, 50).iter().flatten().all(|text| ["@example.com", "@example.org", "@example.net"].iter().any(|domain| text.ends_with(domain))));
        column.unique = true;
        let emails = take(&column, 1, 2000);
        assert_eq!(emails.iter().collect::<std::collections::HashSet<_>>().len(), 2000);
    }

    #[test]
    fn dates_stay_inside_their_range_and_parameters_are_checked() {
        let values = take(&spec(Kind::Date, "2024-02-01..2024-02-10", "date"), 1, 200);
        assert!(values.iter().flatten().all(|text| ("2024-02-01"..="2024-02-10").contains(&text.as_str())));
        let bad = ColumnGen::new(&spec(Kind::Date, "yesterday..today", "date"), 1).err().unwrap();
        assert_eq!(bad.problem, Problem::Date);
        assert_eq!(ColumnGen::new(&spec(Kind::Integer, "1-5", "int"), 1).err().unwrap().problem, Problem::Range);
        assert_eq!(ColumnGen::new(&spec(Kind::PickList, " , ", "text"), 1).err().unwrap().problem, Problem::EmptyList);
    }

    #[test]
    fn a_uuid_is_a_version_4_uuid() {
        let values = take(&spec(Kind::Uuid, "", "uuid"), 1, 5);
        for value in values.iter().flatten() {
            let parsed = uuid::Uuid::parse_str(value).unwrap();
            assert_eq!(parsed.get_version_num(), 4);
        }
    }
}
