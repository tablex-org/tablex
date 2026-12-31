//! The generator a column starts with, from its type and its name, and the generators it may be given.

use crate::mock_data::generators::{default_params, limits, Kind, Limits};

use super::super::results::column_type::{base_type_head, value_kind, ValueKind};

/// What the wizard knows of a column.
#[derive(Debug, Clone)]
pub(in crate::app) struct ColumnInfo {
    pub(in crate::app) name: String,
    pub(in crate::app) data_type: String,
    pub(in crate::app) nullable: bool,
    /// The column has a default the server can fill in.
    pub(in crate::app) has_default: bool,
    /// Identity, serial, auto-increment or generated: the server makes the value.
    pub(in crate::app) automatic: bool,
    /// A primary key or unique index of this column alone.
    pub(in crate::app) unique: bool,
    /// The foreign key (by position in the table's list) the column belongs to.
    pub(in crate::app) reference: Option<usize>,
    pub(in crate::app) limits: Limits,
    /// The labels of an enum type.
    pub(in crate::app) enum_values: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Text,
    Uuid,
    Integer,
    Decimal,
    Float,
    Boolean,
    Date,
    Time,
    DateTime,
    Binary,
    Json,
    /// A type the generators cannot write as text (network addresses, ranges, arrays, ...).
    Other,
}

fn classify(data_type: &str) -> Class {
    let head = base_type_head(data_type);
    // MySQL's flag.
    if data_type.to_ascii_lowercase().replace(' ', "").starts_with("tinyint(1)") {
        return Class::Boolean;
    }
    match value_kind(data_type) {
        ValueKind::Integer => Class::Integer,
        ValueKind::Decimal => Class::Decimal,
        ValueKind::Float => Class::Float,
        ValueKind::Boolean => Class::Boolean,
        ValueKind::Binary => Class::Binary,
        ValueKind::Json => Class::Json,
        ValueKind::Temporal => match head.as_str() {
            "date" | "date32" => Class::Date,
            "time" | "timetz" => Class::Time,
            _ => Class::DateTime,
        },
        ValueKind::Text => match head.as_str() {
            "uuid" | "uniqueidentifier" => Class::Uuid,
            "year" => Class::Integer,
            "bytea" => Class::Binary,
            // `ARRAY<..>`, `STRUCT<..>`, `RANGE<..>`: whatever they hold, no generator writes them.
            _ if head.contains('<') => Class::Other,
            _ if head.contains("char") || head.contains("text") || head.contains("string") || head.contains("clob") || matches!(head.as_str(), "citext" | "name" | "bpchar" | "enum" | "enum8" | "enum16" | "set") => Class::Text,
            _ => Class::Other,
        },
    }
}

/// The labels of `enum('a','b')` (MySQL, MariaDB), `set(...)` and `Enum8('a' = 1, 'b' = 2)` (ClickHouse): the quoted words, in order.
pub(in crate::app) fn enum_values_of(data_type: &str) -> Option<Vec<String>> {
    let lower = data_type.to_ascii_lowercase();
    let start = ["enum(", "enum8(", "enum16(", "set("].iter().filter_map(|head| lower.find(head).map(|at| at + head.len())).min()?;
    let mut values = Vec::new();
    let mut chars = data_type[start..].chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut value = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\\' => value.extend(chars.next()),
                '\'' if chars.peek() == Some(&'\'') => {
                    chars.next();
                    value.push('\'');
                }
                '\'' => break,
                other => value.push(other),
            }
        }
        values.push(value);
    }
    (!values.is_empty()).then_some(values)
}

/// The generator to start with, and its parameters.
pub(in crate::app) fn infer(info: &ColumnInfo) -> (Kind, String) {
    let params_of = |kind: Kind| (kind, default_params(kind, &info.limits));
    if info.automatic {
        return (Kind::Skip, String::new());
    }
    if info.reference.is_some() {
        return (Kind::Reference, String::new());
    }
    if let Some(values) = &info.enum_values {
        return (Kind::Enum, values.join(", "));
    }
    let class = classify(&info.data_type);
    let name = info.name.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| name.contains(word));
    if info.unique {
        return match class {
            Class::Integer | Class::Decimal | Class::Float => params_of(Kind::Sequence),
            Class::Uuid => params_of(Kind::Uuid),
            Class::Text if has(&["email", "mail"]) => params_of(Kind::Email),
            Class::Text => match info.limits.max_len {
                Some(len) if len < 36 => (Kind::Pattern, "?".repeat(len.min(10))),
                _ => params_of(Kind::Uuid),
            },
            Class::Date | Class::DateTime => params_of(Kind::DateTime),
            _ => unsupported(info),
        };
    }
    match class {
        Class::Text => params_of(if has(&["email", "mail"]) {
            Kind::Email
        } else if has(&["first_name", "firstname", "given_name", "fname"]) {
            Kind::FirstName
        } else if has(&["last_name", "lastname", "surname", "family_name", "lname"]) {
            Kind::LastName
        } else if name == "name" || name.ends_with("_name") || name.ends_with("name") && name.len() <= 12 {
            Kind::FullName
        } else if has(&["phone", "mobile", "tel"]) {
            Kind::Phone
        } else if has(&["city", "town"]) {
            Kind::City
        } else if has(&["country"]) {
            Kind::Country
        } else if has(&["url", "website", "link", "avatar", "homepage", "uri"]) {
            Kind::Url
        } else if has(&["uuid", "guid"]) {
            Kind::Uuid
        } else {
            Kind::Lorem
        }),
        Class::Uuid => params_of(Kind::Uuid),
        Class::Integer if has(&["age"]) && !has(&["page", "image", "usage", "message", "stage"]) => (Kind::Integer, "18..90".into()),
        Class::Integer if name.contains("year") => (Kind::Integer, "1990..2025".into()),
        Class::Integer if has(&["quantity", "qty", "count"]) => (Kind::Integer, "1..100".into()),
        Class::Integer => params_of(Kind::Integer),
        Class::Decimal => params_of(Kind::Decimal),
        Class::Float => params_of(Kind::Float),
        Class::Boolean => params_of(Kind::Boolean),
        Class::Date => params_of(Kind::Date),
        Class::Time => params_of(Kind::Time),
        Class::DateTime => params_of(Kind::DateTime),
        Class::Binary => params_of(Kind::Binary),
        Class::Json => params_of(Kind::Json),
        Class::Other => unsupported(info),
    }
}

/// A type the generators cannot make: the default fills it, else NULL when it may be, else text for the server to read.
fn unsupported(info: &ColumnInfo) -> (Kind, String) {
    if info.has_default {
        (Kind::ServerDefault, String::new())
    } else if info.nullable {
        (Kind::Null, String::new())
    } else {
        (Kind::Lorem, default_params(Kind::Lorem, &info.limits))
    }
}

/// The generators the column's Select offers: a foreign key only on a column of one, a default only on a column that has one, NULL only
/// on a column that takes it, and on a unique column only the generators that can tell their values apart.
pub(in crate::app) fn offered(info: &ColumnInfo) -> Vec<Kind> {
    Kind::ALL
        .into_iter()
        .filter(|kind| match kind {
            Kind::Reference => info.reference.is_some(),
            Kind::ServerDefault => info.has_default,
            Kind::Null => info.nullable,
            Kind::Enum => info.enum_values.is_some(),
            kind => !info.unique || kind.can_be_unique(),
        })
        .collect()
}

pub(in crate::app) fn column_info(column: &crate::catalog::CatalogColumn) -> ColumnInfo {
    let default = column.default_expression.as_deref().map(str::to_ascii_lowercase);
    let automatic = column.is_generated == Some(true) || column.auto_increment == Some(true) || default.as_deref().is_some_and(|text| text.contains("nextval(") || text.contains("identity"));
    ColumnInfo {
        name: column.name.clone(),
        data_type: column.data_type.clone(),
        nullable: column.nullable,
        has_default: column.default_expression.is_some(),
        automatic,
        unique: false,
        reference: None,
        limits: limits(&column.data_type),
        enum_values: enum_values_of(&column.data_type),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, data_type: &str) -> ColumnInfo {
        ColumnInfo { name: name.into(), data_type: data_type.into(), nullable: true, has_default: false, automatic: false, unique: false, reference: None, limits: limits(data_type), enum_values: enum_values_of(data_type) }
    }

    #[test]
    fn enum_labels_are_read_from_mysql_and_clickhouse_types() {
        assert_eq!(enum_values_of("enum('a','b c','it''s')"), Some(vec!["a".into(), "b c".into(), "it's".into()]));
        assert_eq!(enum_values_of("ENUM('x')"), Some(vec!["x".into()]));
        assert_eq!(enum_values_of("Enum8('low' = 1, 'high' = 2)"), Some(vec!["low".into(), "high".into()]));
        assert_eq!(enum_values_of("Nullable(Enum16('a' = 1))"), Some(vec!["a".into()]));
        assert_eq!(enum_values_of("varchar(10)"), None);
        assert_eq!(enum_values_of("int"), None);
    }

    /// BigQuery's nested types: a field of one may be a `STRING`, but the column takes no generated text.
    #[test]
    fn a_nested_type_is_not_taken_for_what_it_holds() {
        for data_type in ["ARRAY<STRING>", "STRUCT<a STRING>", "RANGE<DATE>"] {
            assert_eq!(classify(data_type), Class::Other, "{data_type}");
        }
        assert_eq!(classify("BIGNUMERIC"), Class::Decimal);
    }

    #[test]
    fn a_column_starts_with_the_generator_its_type_and_name_suggest() {
        let kind = |name: &str, data_type: &str| infer(&info(name, data_type)).0;
        assert_eq!(kind("email", "varchar(100)"), Kind::Email);
        assert_eq!(kind("first_name", "text"), Kind::FirstName);
        assert_eq!(kind("surname", "text"), Kind::LastName);
        assert_eq!(kind("notes", "text"), Kind::Lorem);
        assert_eq!(kind("created_at", "timestamp with time zone"), Kind::DateTime);
        assert_eq!(kind("born", "date"), Kind::Date);
        assert_eq!(kind("active", "boolean"), Kind::Boolean);
        assert_eq!(kind("price", "numeric(10,2)"), Kind::Decimal);
        assert_eq!(kind("payload", "jsonb"), Kind::Json);
        assert_eq!(kind("token", "uuid"), Kind::Uuid);
        assert_eq!(kind("flags", "tinyint(1)"), Kind::Boolean);
        assert_eq!(kind("level", "tinyint(4)"), Kind::Integer);
        assert_eq!(kind("addr", "inet"), Kind::Null);
    }

    #[test]
    fn automatic_columns_are_skipped_and_keys_are_unique() {
        let mut id = info("id", "integer");
        id.automatic = true;
        assert_eq!(infer(&id).0, Kind::Skip);
        id.automatic = false;
        id.unique = true;
        assert_eq!(infer(&id), (Kind::Sequence, "1,1".into()));
        let mut code = info("code", "varchar(8)");
        code.unique = true;
        assert_eq!(infer(&code), (Kind::Pattern, "????????".into()));
        let mut mail = info("email", "varchar(100)");
        mail.unique = true;
        assert_eq!(infer(&mail).0, Kind::Email);
        assert!(!offered(&mail).contains(&Kind::Lorem) && offered(&mail).contains(&Kind::Sequence));
    }

    #[test]
    fn the_select_offers_only_what_fits() {
        let mut plain = info("x", "int");
        plain.nullable = false;
        let kinds = offered(&plain);
        assert!(!kinds.contains(&Kind::Reference) && !kinds.contains(&Kind::ServerDefault) && !kinds.contains(&Kind::Null) && !kinds.contains(&Kind::Enum));
        plain.has_default = true;
        plain.reference = Some(0);
        let kinds = offered(&plain);
        assert!(kinds.contains(&Kind::Reference) && kinds.contains(&Kind::ServerDefault));
    }
}
