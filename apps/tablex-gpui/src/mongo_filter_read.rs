//! Reads a FILTER text back into the rules of the query builder, so the builder shows what the find bar says.
//!
//! The rules are only used when the filter they make says the same as the text: both are brought to one normal form and compared.
//! A text the rules cannot say (an operator the builder lacks, a value it would retype) gives none, and stays as it is typed.

use bson::{Bson, Document};
use engine_mongo_script::shell_value::{self, NumberTyping};

use crate::mongo_result::{
    build_mongo_filter_condition, build_mongo_filter_group, MongoFilterMode as Mode, MongoFilterRule, MongoFilterValueType as Kind,
    MAX_GROUP_DEPTH,
};

/// One condition of a filter; a filter is a list of them that all hold.
#[derive(Debug, Clone, PartialEq)]
enum Condition {
    Test { field: String, operator: &'static str, value: Bson },
    Elements { field: String, all: Vec<Condition> },
    Any(Vec<Vec<Condition>>),
}

/// The rules (without ids) of a FILTER text, and whether any of them is enough. Blank is no rule; `None` is a text they cannot say.
pub fn filter_rules_in(text: &str) -> Option<(bool, Vec<MongoFilterRule>)> {
    if text.trim().is_empty() {
        return Some((false, Vec::new()));
    }
    let wanted = conditions(&shell_value::parse_document(text.trim(), NumberTyping::Filter).ok()?)?;
    let (any, rules) = match wanted.as_slice() {
        [Condition::Any(branches)] => (true, branches.iter().map(|branch| branch_rule(branch, 1)).collect::<Option<Vec<_>>>()?),
        all => (false, all.iter().map(|condition| rule_of(condition, 1)).collect::<Option<Vec<_>>>()?),
    };
    let said = match build_mongo_filter_group(&rules, any).ok()? {
        None => Vec::new(),
        Some(filter) => match Bson::try_from(filter).ok()? {
            Bson::Document(document) => conditions(&document)?,
            _ => return None,
        },
    };
    (sorted(said) == sorted(wanted)).then_some((any, rules))
}

/// The order of conditions that all must hold (or any of them) says nothing.
fn sorted(mut all: Vec<Condition>) -> Vec<Condition> {
    for condition in &mut all {
        match condition {
            Condition::Test { .. } => {}
            Condition::Elements { all, .. } => *all = sorted(std::mem::take(all)),
            Condition::Any(branches) => {
                *branches = std::mem::take(branches).into_iter().map(sorted).collect();
                branches.sort_by_cached_key(|branch| format!("{branch:?}"));
            }
        }
    }
    all.sort_by_cached_key(|condition| format!("{condition:?}"));
    all
}

fn conditions(filter: &Document) -> Option<Vec<Condition>> {
    let mut all = Vec::new();
    for (key, value) in filter {
        match (key.as_str(), value) {
            ("$and", Bson::Array(parts)) => {
                for part in parts {
                    all.extend(conditions(part.as_document()?)?);
                }
            }
            ("$or", Bson::Array(parts)) => {
                let mut branches = parts.iter().map(|part| conditions(part.as_document()?)).collect::<Option<Vec<_>>>()?;
                match branches.len() {
                    0 => return None,
                    1 => all.extend(branches.remove(0)),
                    _ => all.push(Condition::Any(branches)),
                }
            }
            (operator, _) if operator.starts_with('$') => return None,
            (field, value) => field_conditions(field, value, &mut all)?,
        }
    }
    Some(all)
}

fn field_conditions(field: &str, value: &Bson, all: &mut Vec<Condition>) -> Option<()> {
    let test = |operator, value| Condition::Test { field: field.to_owned(), operator, value };
    let operators = match value {
        Bson::RegularExpression(_) => {
            all.push(test("$regex", pattern(value, None)?));
            return Some(());
        }
        Bson::Document(document) if document.keys().next().is_some_and(|key| key.starts_with('$')) => document,
        value => {
            all.push(test("$eq", value.clone()));
            return Some(());
        }
    };
    for (operator, value) in operators {
        all.push(match (operator.as_str(), value) {
            ("$regex", value) => test("$regex", pattern(value, operators.get("$options"))?),
            ("$options", _) if operators.contains_key("$regex") => continue,
            ("$not", Bson::RegularExpression(_)) => test("$not", pattern(value, None)?),
            ("$not", Bson::Document(inner)) if inner.keys().all(|key| key == "$regex" || key == "$options") => {
                test("$not", pattern(inner.get("$regex")?, inner.get("$options"))?)
            }
            ("$exists", value) => test("$exists", Bson::Boolean(truth(value)?)),
            ("$size", value) => test("$size", Bson::Int64(whole(value)?)),
            ("$elemMatch", Bson::Document(inner)) => {
                let inner = conditions(inner)?;
                Condition::Elements { field: field.to_owned(), all: inner }
            }
            (operator, value) => test(OPERATORS.iter().map(|(name, _)| *name).find(|name| *name == operator)?, value.clone()),
        });
    }
    Some(())
}

/// The operators that take a value or a list of them, as they are.
const OPERATORS: [(&str, Mode); 9] = [
    ("$eq", Mode::Equals),
    ("$ne", Mode::NotEquals),
    ("$gt", Mode::GreaterThan),
    ("$gte", Mode::GreaterThanOrEqual),
    ("$lt", Mode::LessThan),
    ("$lte", Mode::LessThanOrEqual),
    ("$in", Mode::In),
    ("$nin", Mode::NotIn),
    ("$all", Mode::ArrayAll),
];

/// A pattern and its options as one value: `/a/i` and `{$regex: "a", $options: "i"}` are the same.
fn pattern(value: &Bson, options: Option<&Bson>) -> Option<Bson> {
    let (text, own) = match value {
        Bson::String(text) => (text.clone(), String::new()),
        Bson::RegularExpression(regex) => (regex.pattern.to_string(), regex.options.to_string()),
        _ => return None,
    };
    let options = match options {
        Some(options) => options.as_str()?.to_owned(),
        None => own,
    };
    Some(Bson::Array(vec![text.into(), options.into()]))
}

fn truth(value: &Bson) -> Option<bool> {
    value.as_bool().or_else(|| whole(value).map(|number| number != 0))
}

fn whole(value: &Bson) -> Option<i64> {
    match value {
        Bson::Int32(value) => Some(i64::from(*value)),
        Bson::Int64(value) => Some(*value),
        Bson::Double(value) if value.fract() == 0.0 => Some(*value as i64),
        _ => None,
    }
}

/// What one branch of an "any of" says: a rule, or a group of the rules that must hold together.
fn branch_rule(branch: &[Condition], depth: usize) -> Option<MongoFilterRule> {
    match branch {
        [] => None,
        [condition] => rule_of(condition, depth),
        all => group(false, all.iter().map(|condition| rule_of(condition, depth + 1)), depth),
    }
}

/// A group in a list that is `depth` deep (the root list is 1), when the builder nests that deep.
fn group(any: bool, rules: impl Iterator<Item = Option<MongoFilterRule>>, depth: usize) -> Option<MongoFilterRule> {
    if depth >= MAX_GROUP_DEPTH {
        return None;
    }
    Some(MongoFilterRule { children: rules.collect::<Option<_>>()?, ..MongoFilterRule::group(0, any) })
}

fn rule_of(condition: &Condition, depth: usize) -> Option<MongoFilterRule> {
    let (field, operator, value) = match condition {
        Condition::Any(branches) => return group(true, branches.iter().map(|branch| branch_rule(branch, depth + 1)), depth),
        Condition::Elements { field, all } => {
            let children = all.iter().map(|condition| rule_of(condition, depth + 1)).collect::<Option<Vec<_>>>()?;
            return (!children.is_empty()).then(|| MongoFilterRule { mode: Mode::ElemMatch, children, ..MongoFilterRule::new(field) });
        }
        Condition::Test { field, operator, value } => (field, *operator, value),
    };
    let rule = |mode, value_type, value: String| MongoFilterRule { mode, value_type, value, ..MongoFilterRule::new(field) };
    let candidates = match (operator, value) {
        ("$regex" | "$not", Bson::Array(parts)) => {
            let (text, options) = (parts.first()?.as_str()?, parts.get(1)?.as_str()?);
            let ignore_case = match options {
                "" => false,
                "i" => true,
                _ => return None,
            };
            let (mode, kind, text) =
                if operator == "$regex" { (Mode::Regex, Kind::Auto, text.to_owned()) } else { (Mode::NotContains, Kind::String, unescaped(text)?) };
            vec![MongoFilterRule { ignore_case, ..rule(mode, kind, text) }]
        }
        ("$exists", value) => vec![rule(if value.as_bool()? { Mode::Exists } else { Mode::NotExists }, Kind::Auto, String::new())],
        ("$size", value) => vec![rule(Mode::ArraySize, Kind::Auto, value.as_i64()?.to_string())],
        ("$eq", Bson::Null) => vec![rule(Mode::IsNull, Kind::Auto, String::new())],
        ("$ne", Bson::Null) => vec![rule(Mode::IsNotNull, Kind::Auto, String::new())],
        (operator, value) => {
            let mode = OPERATORS.iter().find(|(name, _)| *name == operator)?.1;
            let texts = match value {
                Bson::Array(items) if mode.is_list() => list_texts(items),
                _ if mode.is_list() => return None,
                value => value_texts(value),
            };
            texts.into_iter().map(|(kind, text)| rule(mode, kind, text)).collect()
        }
    };
    let single = [condition.clone()];
    candidates.into_iter().find(|rule| {
        let said = build_mongo_filter_condition(rule).ok().and_then(|filter| Bson::try_from(filter).ok());
        matches!(said, Some(Bson::Document(said)) if conditions(&said).as_deref() == Some(&single[..]))
    })
}

/// The ways to write `value` in the box of a rule, the plainest first; the first one that reads back as it is taken.
fn value_texts(value: &Bson) -> Vec<(Kind, String)> {
    let shell = shell_value::to_shell(value, false);
    match value {
        Bson::String(text) => vec![(Kind::Auto, text.clone()), (Kind::String, text.clone()), (Kind::String, quoted(text))],
        Bson::ObjectId(id) => vec![(Kind::ObjectId, id.to_hex())],
        Bson::DateTime(date) => date.try_to_rfc3339_string().map(|text| (Kind::Date, text)).into_iter().chain([(Kind::Auto, shell)]).collect(),
        Bson::Document(_) | Bson::Array(_) => vec![(Kind::Json, shell)],
        _ => vec![(Kind::Auto, shell)],
    }
}

fn list_texts(items: &[Bson]) -> Vec<(Kind, String)> {
    let joined = |text: &dyn Fn(&Bson) -> String| items.iter().map(text).collect::<Vec<_>>().join(", ");
    let plain = |item: &Bson| item.as_str().map_or_else(|| shell_value::to_shell(item, false), str::to_owned);
    let mut texts = vec![(Kind::Auto, joined(&plain)), (Kind::Auto, joined(&|item| item.as_str().map_or_else(|| plain(item), quoted)))];
    if items.iter().all(|item| matches!(item, Bson::ObjectId(_))) {
        texts.insert(0, (Kind::ObjectId, joined(&|item| item.as_object_id().map(|id| id.to_hex()).unwrap_or_default())));
    }
    texts
}

fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// The text a pattern stands for when it is only escaped text; the check of the rule refuses any other.
fn unescaped(pattern: &str) -> Option<String> {
    let mut text = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        text.push(if ch == '\\' { chars.next()? } else { ch });
    }
    Some(text)
}
