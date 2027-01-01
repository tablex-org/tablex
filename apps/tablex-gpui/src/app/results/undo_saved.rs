//! Undo of a save: puts back what an Apply (SQL) or a Commit (MongoDB) of the grid stored.
//!
//! When the changes are sent, the opposite of each one is made from the page as it was loaded: an edited cell goes back
//! to its old value, an added row is deleted by its key, a deleted row is inserted again with the key it had. They are
//! kept per tab, the newest save first, and nothing is sent before the user saw them (`open_undo_save`): the dialog
//! shows the statements, the changes that cannot be undone and why, and the rows that no longer hold what was saved.
//!
//! Every kind whose rows are edited in the grid has it. Redis has no save to undo (a value is written at once from the
//! key browser), and a message of Kafka or NATS is never changed.

use super::super::*;
use super::column_type::{value_kind, ValueKind};
use super::copy::{sql_literal, SqlTarget};
use super::editing::{mutation_value_from_cell, mutation_value_to_json_for, SqlApplyError};
use crate::grid::GridSource;
use crate::mongo_result::PendingMongoMutation;
use engine_driver_api::sql::{SqlBatch, SqlRowChange, SqlRowOp, SqlTableIdentity};
use engine_driver_api::MutationRequest;
use serde_json::{Map, Value as Json};
use std::rc::Rc;

/// The most saves a tab keeps, and the most text all of them hold together.
const MAX_SAVES: usize = 20;
const MAX_WEIGHT: usize = 32 * 1024 * 1024;
/// The most rows looked at before the dialog opens, and how long that may take.
const MAX_CHECKED_ROWS: usize = 500;
const CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// The most statements the dialog lists, and the longest one shown whole.
const MAX_LISTED: usize = 100;
const MAX_STATEMENT: usize = 4_000;
/// The most lines of a list of notes (what cannot be undone, what changed since).
const MAX_NOTES: usize = 5;

/// What a row holds now if nobody changed it since the save.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) enum Now {
    /// These columns hold these values.
    Holds(Map<String, Json>),
    /// There is no such row.
    Gone,
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct SqlStep {
    pub(in crate::app) change: SqlRowChange,
    pub(in crate::app) now: Now,
}

#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct MongoStep {
    pub(in crate::app) request: MutationRequest,
    /// The fields the document has now (`None`: it lacks the field), or `None` when there is no document.
    pub(in crate::app) now: Option<Vec<(String, Option<Json>)>>,
}

/// The changes that undo a save, in the order they are sent.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) enum Steps {
    Sql(Vec<SqlStep>),
    Mongo(Vec<MongoStep>),
}

impl Steps {
    fn len(&self) -> usize {
        match self {
            Self::Sql(steps) => steps.len(),
            Self::Mongo(steps) => steps.len(),
        }
    }
}

/// One save of a tab, as what undoes it.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct SavedChanges {
    id: u64,
    connection: String,
    database: String,
    schema: Option<String>,
    table: String,
    pub(in crate::app) steps: Steps,
    /// The changes that cannot be undone, each with the reason.
    pub(in crate::app) blocked: Vec<String>,
    /// A deleted DynamoDB item had an attribute that was NULL, which an insert leaves out.
    nulls_left_out: bool,
}

/// The saves of a tab that can be undone, the newest last.
#[derive(Debug, Default)]
pub(in crate::app) struct SavedStack {
    entries: Vec<Rc<SavedChanges>>,
    next_id: u64,
    /// The rows of the newest save are being looked at: the dialog opens after it.
    checking: bool,
}

fn weight(value: &Json) -> usize {
    match value {
        Json::String(text) => text.len() + 16,
        Json::Array(items) => items.iter().map(weight).sum::<usize>() + 16,
        Json::Object(fields) => object_weight(fields),
        _ => 16,
    }
}

fn object_weight(fields: &Map<String, Json>) -> usize {
    fields.iter().map(|(name, value)| name.len() + weight(value)).sum::<usize>() + 16
}

impl SavedChanges {
    fn weight(&self) -> usize {
        match &self.steps {
            Steps::Sql(steps) => steps
                .iter()
                .map(|step| {
                    let now = match &step.now {
                        Now::Holds(values) => object_weight(values),
                        Now::Gone => 0,
                    };
                    now + object_weight(&step.change.key) + object_weight(&step.change.values) + object_weight(&step.change.original)
                })
                .sum(),
            Steps::Mongo(steps) => steps
                .iter()
                .map(|step| {
                    let now: usize = step.now.iter().flatten().map(|(_, value)| value.as_ref().map_or(16, weight)).sum();
                    now + weight(&step.request.payload) + weight(&step.request.identity)
                })
                .sum(),
        }
    }
}

impl SavedStack {
    /// Keeps `saved` as the newest save. One too big to keep empties the stack: an older save is never offered as the last.
    fn push(&mut self, mut saved: SavedChanges) {
        self.next_id += 1;
        saved.id = self.next_id;
        self.entries.push(Rc::new(saved));
        let mut room = MAX_WEIGHT;
        let kept = self
            .entries
            .iter()
            .rev()
            .take(MAX_SAVES)
            .take_while(|saved| match room.checked_sub(saved.weight()) {
                Some(left) => {
                    room = left;
                    true
                }
                None => false,
            })
            .count();
        self.entries.drain(..self.entries.len() - kept);
    }

    /// Whether the last save was stored is not known: nothing older can be told apart from it.
    fn forget(&mut self) {
        self.entries.clear();
    }

    fn remove(&mut self, id: u64) {
        self.entries.retain(|saved| saved.id != id);
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut SavedChanges> {
        self.entries.iter_mut().find(|saved| saved.id == id).map(Rc::make_mut)
    }
}

/// The opposite of one change of a SQL batch, made before the batch is sent.
#[derive(Debug, Clone)]
pub(in crate::app) enum Opposite {
    Step(Box<SqlStep>),
    /// An added row: deleted by its key, which the server may still have to give.
    DeleteAdded { given: Map<String, Json> },
    Blocked(String),
}

/// What `reverse_of_batch` made, and which columns are the table's key.
#[derive(Debug, Clone)]
pub(in crate::app) struct Reversed {
    pub(in crate::app) opposites: Vec<Opposite>,
    pub(in crate::app) key_columns: Vec<crate::catalog::CatalogColumn>,
    pub(in crate::app) nulls_left_out: bool,
}

/// `column = value, ...` of a key, for a message.
fn key_label(key: &Map<String, Json>) -> String {
    key.iter().map(|(name, value)| format!("{name} = {}", plain(value))).collect::<Vec<_>>().join(", ")
}

/// A value as text for a message, shortened.
fn plain(value: &Json) -> String {
    let text = match value {
        Json::Null => "NULL".to_owned(),
        Json::String(text) => text.clone(),
        other => crate::cell_value::shell_text(other, false).unwrap_or_else(|| other.to_string()),
    };
    match text.char_indices().nth(80) {
        Some((at, _)) => format!("{}\u{2026}", &text[..at]),
        None => text,
    }
}

fn sql_change(op: SqlRowOp) -> SqlRowChange {
    SqlRowChange {
        op,
        key: Map::new(),
        values: Map::new(),
        original: Map::new(),
        original_missing: Vec::new(),
        types: Default::default(),
        keep_identity: false,
        remove: Vec::new(),
    }
}

/// The update that takes back `sent`, a DynamoDB update: it says what it replaced, so its two sides change places.
fn reverse_item_update(sent: &SqlRowChange) -> SqlRowChange {
    let mut change = sql_change(SqlRowOp::Update);
    change.key = sent.key.clone();
    change.values = sent.original.clone();
    change.original = sent.values.clone();
    change.remove = sent.original_missing.clone();
    change.types = sent.types.clone();
    change
}

/// The steps that undo the changes `applied` of a batch, the last change first. `inserted_keys` are what the server
/// reported, one per insert in order (empty: it reported nothing).
pub(in crate::app) fn steps_of(reversed: &Reversed, applied: impl Fn(usize) -> bool, inserted_keys: &[Map<String, Json>]) -> (Vec<SqlStep>, Vec<String>) {
    let mut steps = Vec::new();
    let mut blocked = Vec::new();
    let mut insert = 0;
    // An older driver may report a key per change: matched by position, those would delete other rows.
    let inserts = reversed.opposites.iter().filter(|opposite| matches!(opposite, Opposite::DeleteAdded { .. })).count();
    let inserted_keys = if inserted_keys.len() == inserts { inserted_keys } else { &[] };
    for (index, opposite) in reversed.opposites.iter().enumerate() {
        let reported = matches!(opposite, Opposite::DeleteAdded { .. }).then(|| {
            insert += 1;
            inserted_keys.get(insert - 1)
        });
        if !applied(index) {
            continue;
        }
        match opposite {
            Opposite::Step(step) => steps.push((**step).clone()),
            Opposite::Blocked(reason) => blocked.push(reason.clone()),
            Opposite::DeleteAdded { given } => {
                let mut change = sql_change(SqlRowOp::Delete);
                for column in &reversed.key_columns {
                    let value = reported.flatten().and_then(|keys| keys.get(&column.name)).or_else(|| given.get(&column.name)).filter(|value| !value.is_null());
                    let Some(value) = value else { break };
                    change.key.insert(column.name.clone(), key_value(value, &column.data_type));
                }
                if reversed.key_columns.is_empty() || change.key.len() != reversed.key_columns.len() {
                    blocked.push(t!("grid.undo_save_no_key").into_owned());
                    continue;
                }
                let mut now = given.clone();
                now.extend(change.key.clone());
                steps.push(SqlStep { change, now: Now::Holds(now) });
            }
        }
    }
    steps.reverse();
    (steps, blocked)
}

/// A reported or given key value, encoded like the key of a row on the page.
fn key_value(value: &Json, data_type: &str) -> Json {
    match value {
        Json::String(text) => mutation_value_from_cell(text, data_type).map_or_else(|_| value.clone(), |parsed| mutation_value_to_json_for(&parsed, data_type)),
        _ => value.clone(),
    }
}

/// The requests that undo `committed` (sent in this order), the last one first. `documents` are the documents of the
/// rows they changed, as the page held them; `None` for one that could not be read. `whole` is `false` when the page
/// shows documents through a projection: a field it lacks may well exist.
pub(in crate::app) fn mongo_steps(committed: &[PendingMongoMutation], documents: &HashMap<usize, Map<String, Json>>, whole: bool) -> (Vec<MongoStep>, Vec<String>) {
    let mut held = documents.clone();
    let mut steps: Vec<MongoStep> = Vec::new();
    let mut blocked = Vec::new();
    let request = |of: &MutationRequest, kind: &str, identity: Json, payload: Json| MutationRequest { kind: kind.into(), identity, payload, ..of.clone() };
    for mutation in committed {
        let sent = mutation.request();
        match mutation {
            PendingMongoMutation::Insert { .. } => match sent.payload.get("_id") {
                Some(id) => {
                    let now = sent.payload.as_object().into_iter().flatten().map(|(name, value)| (name.clone(), Some(value.clone()))).collect();
                    steps.push(MongoStep { request: request(sent, "delete", serde_json::json!({ "_id": id }), serde_json::json!({})), now: Some(now) });
                }
                None => blocked.push(t!("grid.undo_save_no_key").into_owned()),
            },
            _ if !whole => blocked.push(t!("grid.undo_save_projection", key = plain(&sent.identity)).into_owned()),
            PendingMongoMutation::Delete { row, .. } => match held.get(row) {
                Some(document) => {
                    // A projection can leave the `_id` out of the page; the change always knows it.
                    let mut whole = Map::new();
                    whole.extend(sent.identity.get("_id").map(|id| ("_id".to_owned(), id.clone())));
                    whole.extend(document.clone());
                    steps.push(MongoStep { request: request(sent, "insert", serde_json::json!({}), Json::Object(whole)), now: None });
                }
                None => blocked.push(t!("grid.undo_save_page_gone", key = plain(&sent.identity)).into_owned()),
            },
            PendingMongoMutation::Update { row, field, .. } | PendingMongoMutation::Unset { row, field, .. } => {
                let Some(document) = held.get_mut(row) else {
                    blocked.push(t!("grid.undo_save_page_gone", key = plain(&sent.identity)).into_owned());
                    continue;
                };
                let after = match mutation {
                    PendingMongoMutation::Update { value, .. } => Some(value.clone()),
                    _ => None,
                };
                let before = match &after {
                    Some(value) => document.insert(field.clone(), value.clone()),
                    None => document.shift_remove(field),
                };
                let payload = match before {
                    Some(value) => serde_json::json!({ "$set": { field.clone(): value } }),
                    None => serde_json::json!({ "$unset": { field.clone(): "" } }),
                };
                steps.push(MongoStep { request: request(sent, "update", sent.identity.clone(), payload), now: Some(vec![(field.clone(), after)]) });
            }
        }
    }
    steps.reverse();
    // Several edits of one document are one update.
    let mut merged: Vec<MongoStep> = Vec::with_capacity(steps.len());
    for step in steps {
        match merged.last_mut() {
            Some(last) if last.request.kind == "update" && step.request.kind == "update" && last.request.identity == step.request.identity => merge_update(last, step),
            _ => merged.push(step),
        }
    }
    (merged, blocked)
}

/// Adds the update `step`, which undoes an earlier edit, to `last`: its values win, what the document holds now is `last`'s.
fn merge_update(last: &mut MongoStep, step: MongoStep) {
    let Json::Object(added) = step.request.payload else { return };
    let Json::Object(payload) = &mut last.request.payload else { return };
    for (operator, fields) in added {
        let Json::Object(fields) = fields else { continue };
        for (field, value) in fields {
            for other in ["$set", "$unset"] {
                let empty = match payload.get_mut(other) {
                    Some(Json::Object(held)) => {
                        held.shift_remove(&field);
                        held.is_empty()
                    }
                    _ => false,
                };
                if empty {
                    payload.shift_remove(other);
                }
            }
            if let Json::Object(target) = payload.entry(operator.clone()).or_insert_with(|| Json::Object(Map::new())) {
                target.insert(field, value);
            }
        }
    }
    let now = last.now.get_or_insert_with(Vec::new);
    for (field, value) in step.now.into_iter().flatten() {
        if !now.iter().any(|(known, _)| *known == field) {
            now.push((field, value));
        }
    }
}

/// Whether `held`, the text of a cell read now, is the saved value `saved`: servers write one value in several ways
/// (`5` and `5.00`, `t` and `true`, JSON with other spaces, a padded `char`).
pub(in crate::app) fn same_value(saved: &str, held: &str, data_type: &str) -> bool {
    let (saved, held) = (saved.trim_end(), held.trim_end());
    if saved.eq_ignore_ascii_case(held) && (saved == held || saved.starts_with("0x")) {
        return true;
    }
    let digits = |text: &str| -> Option<(bool, String, String)> {
        let (negative, text) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let (whole, part) = text.split_once('.').unwrap_or((text, ""));
        let plain = !(whole.is_empty() && part.is_empty()) && whole.bytes().chain(part.bytes()).all(|byte| byte.is_ascii_digit());
        plain.then(|| (negative, whole.trim_start_matches('0').to_owned(), part.trim_end_matches('0').to_owned()))
    };
    if let (Some(saved), Some(held)) = (digits(saved), digits(held)) {
        // `007` and `7` are two texts, and one number.
        return saved == held && value_kind(data_type) != ValueKind::Text;
    }
    let kind = data_type.to_ascii_lowercase();
    if ["float", "double", "real", "number", "decimal", "numeric", "money"].iter().any(|name| kind.contains(name)) {
        return matches!((saved.parse::<f64>(), held.parse::<f64>()), (Ok(saved), Ok(held)) if saved == held || (saved.is_nan() && held.is_nan()));
    }
    if kind.contains("bool") || kind.contains("bit") {
        let truth = |text: &str| match text.to_ascii_lowercase().as_str() {
            "true" | "t" | "1" => Some(true),
            "false" | "f" | "0" => Some(false),
            _ => None,
        };
        return truth(saved).is_some() && truth(saved) == truth(held);
    }
    if kind.contains("json") {
        return matches!((serde_json::from_str::<Json>(saved), serde_json::from_str::<Json>(held)), (Ok(saved), Ok(held)) if saved == held);
    }
    if kind.contains("time") || kind.contains("date") {
        // The zone a time is shown in is the session's: only its plain form is compared.
        if kind.contains("zone") || kind.contains("tz") || kind.contains("offset") {
            return true;
        }
        let shape = |text: &str| text.replace('T', " ").trim_end_matches('Z').to_owned();
        let (saved, held) = (shape(saved), shape(held));
        let (short, long) = if saved.len() <= held.len() { (saved, held) } else { (held, saved) };
        return long.strip_prefix(short.as_str()).is_some_and(|rest| rest.bytes().all(|byte| matches!(byte, b'0' | b':' | b'.' | b' ')));
    }
    if kind.contains("uuid") || kind.contains("uniqueidentifier") {
        return saved.eq_ignore_ascii_case(held);
    }
    false
}

/// What the page `found` (rows read now by the keys of `steps`) says that differs from what was saved.
pub(in crate::app) fn changed_since(steps: &[SqlStep], structure: &[crate::catalog::CatalogColumn], found: &dyn GridSource) -> Vec<String> {
    let column_at = |name: &str| (0..found.column_count()).find(|column| found.column_name(*column) == Some(name));
    let data_type = |name: &str| structure.iter().find(|column| column.name == name).map_or("", |column| column.data_type.as_str());
    let text_of = |value: &Json| match value {
        Json::String(text) => Some(text.clone()),
        Json::Number(number) => Some(number.to_string()),
        Json::Bool(flag) => Some(flag.to_string()),
        _ => None,
    };
    let holds = |row: usize, name: &str, saved: &Json| -> Option<Option<String>> {
        let position = CellPosition { row, column: column_at(name)? };
        let held = (!found.cell_is_null(position)).then(|| match found.cell_bytes(position) {
            Some(bytes) => crate::binary_value::to_hex_form(bytes, crate::binary_value::HexForm::ZeroX),
            None => found.full_cell_text(position).unwrap_or_default(),
        });
        let same = match (text_of(saved), &held) {
            (None, None) => true,
            // Oracle stores an empty text as NULL.
            (Some(saved), None) => saved.is_empty(),
            (Some(saved), Some(held)) => same_value(&saved, held, data_type(name)),
            (None, Some(_)) => false,
        };
        (!same).then_some(held)
    };
    let mut row_of: HashMap<Vec<String>, usize> = HashMap::new();
    let key_columns: Vec<&str> = structure.iter().filter(|column| column.primary_key).map(|column| column.name.as_str()).collect();
    let normal = |text: String| text.trim().parse::<i128>().map_or_else(|_| text.trim().to_ascii_lowercase(), |number| number.to_string());
    for row in 0..found.row_count() {
        let key = key_columns.iter().filter_map(|name| found.full_cell_text(CellPosition { row, column: column_at(name)? })).map(normal).collect();
        row_of.insert(key, row);
    }
    let mut changed = Vec::new();
    for step in steps {
        let key = if step.change.op == SqlRowOp::Insert {
            key_columns.iter().filter_map(|name| Some(((*name).to_owned(), step.change.values.get(*name)?.clone()))).collect()
        } else {
            step.change.key.clone()
        };
        let row = row_of.get(&key_columns.iter().filter_map(|name| text_of(key.get(*name)?)).map(normal).collect::<Vec<_>>());
        match (&step.now, row) {
            (Now::Gone, None) => {}
            (Now::Gone, Some(_)) => changed.push(t!("grid.undo_save_row_exists", key = key_label(&key)).into_owned()),
            (Now::Holds(_), None) => changed.push(t!("grid.undo_save_row_gone", key = key_label(&key)).into_owned()),
            (Now::Holds(values), Some(row)) => {
                for (name, saved) in values {
                    if let Some(held) = holds(*row, name, saved) {
                        let value = plain(&held.map_or(Json::Null, Json::String));
                        changed.push(t!("grid.undo_save_value_changed", key = key_label(&key), column = name, value = value).into_owned());
                    }
                }
            }
        }
    }
    changed
}

/// As [`changed_since`], for the documents `found` by the `_id`s of `steps`.
pub(in crate::app) fn documents_changed_since(steps: &[MongoStep], found: &[Map<String, Json>]) -> Vec<String> {
    let mut changed = Vec::new();
    for step in steps {
        let id = if step.request.kind == "insert" { step.request.payload.get("_id") } else { step.request.identity.get("_id") };
        let Some(id) = id else { continue };
        let key = format!("_id = {}", plain(id));
        let document = found.iter().find(|document| document.get("_id") == Some(id));
        match (&step.now, document) {
            (None, None) => {}
            (None, Some(_)) => changed.push(t!("grid.undo_save_row_exists", key = key).into_owned()),
            (Some(_), None) => changed.push(t!("grid.undo_save_row_gone", key = key).into_owned()),
            (Some(fields), Some(document)) => {
                for (field, saved) in fields {
                    let held = document.get(field);
                    if held != saved.as_ref() {
                        let value = held.map_or_else(|| super::mongo::UNSET_DISPLAY.to_owned(), plain);
                        changed.push(t!("grid.undo_save_value_changed", key = key, column = field, value = value).into_owned());
                    }
                }
            }
        }
    }
    changed
}

/// The statement of `change` in the engine's own SQL, or what it does in words for a store that is not changed by SQL
/// (DynamoDB, Elasticsearch) or when a value has no literal.
pub(in crate::app) fn statement_of(change: &SqlRowChange, target: SqlTarget, table: &str, types: &dyn Fn(&str) -> String) -> String {
    let written = || -> Result<String, String> {
        if target.dialect.partiql || target.dialect.search {
            return Err(String::new());
        }
        let literal = |name: &str, value: &Json| match value {
            Json::Null => Ok("NULL".to_owned()),
            Json::String(text) => sql_literal(Some(text), &types(name), target),
            other => sql_literal(Some(&other.to_string()), &types(name), target),
        };
        let equals = |fields: &Map<String, Json>, glue: &str| -> Result<String, String> {
            Ok(fields.iter().map(|(name, value)| Ok(format!("{} = {}", target.quote(name)?, literal(name, value)?))).collect::<Result<Vec<_>, String>>()?.join(glue))
        };
        Ok(match change.op {
            SqlRowOp::Update => format!("UPDATE {table} SET {} WHERE {};", equals(&change.values, ", ")?, equals(&change.key, " AND ")?),
            SqlRowOp::Delete => format!("DELETE FROM {table} WHERE {};", equals(&change.key, " AND ")?),
            SqlRowOp::Insert => {
                let names = change.values.keys().map(|name| target.quote(name)).collect::<Result<Vec<_>, _>>()?;
                let values = change.values.iter().map(|(name, value)| literal(name, value)).collect::<Result<Vec<_>, _>>()?;
                format!("INSERT INTO {table} ({}) VALUES ({});", names.join(", "), values.join(", "))
            }
        })
    };
    written().unwrap_or_else(|_| match change.op {
        SqlRowOp::Delete => t!("grid.undo_save_does_delete", key = key_label(&change.key)).into_owned(),
        SqlRowOp::Insert => t!("grid.undo_save_does_insert", values = key_label(&change.values)).into_owned(),
        SqlRowOp::Update => {
            let removed = change.remove.iter().map(|name| t!("grid.undo_save_does_remove", column = name).into_owned());
            let set = Some(key_label(&change.values)).filter(|set| !set.is_empty());
            t!("grid.undo_save_does_update", key = key_label(&change.key), values = set.into_iter().chain(removed).collect::<Vec<_>>().join(", ")).into_owned()
        }
    })
}

fn mongo_statement(step: &MongoStep) -> String {
    let shell = |value: &Json| crate::cell_value::shell_text(value, false).unwrap_or_else(|| value.to_string());
    let collection = format!("db.getCollection({})", Json::String(step.request.object.clone().unwrap_or_default()));
    match step.request.kind.as_str() {
        "insert" => format!("{collection}.insertOne({})", shell(&step.request.payload)),
        "delete" => format!("{collection}.deleteOne({})", shell(&step.request.identity)),
        _ => format!("{collection}.updateOne({}, {})", shell(&step.request.identity), shell(&step.request.payload)),
    }
}

/// `notes`, at most [`MAX_NOTES`] of them and then how many more there are.
fn shortened(notes: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = notes.iter().take(MAX_NOTES).cloned().collect();
    if notes.len() > MAX_NOTES {
        lines.push(t!("grid.undo_save_more", count = notes.len() - MAX_NOTES).into_owned());
    }
    lines
}

/// What looking at the rows before the dialog found.
pub(in crate::app) enum Checked {
    /// What differs from what was saved (empty: nothing does).
    Changed(Vec<String>),
    /// The rows were not looked at (too many, no answer in time, a store that is not read by key).
    Not,
    /// The store compares each value itself when the change is sent.
    ByServer,
}

impl AppRoot {
    /// The opposite of every change of `request`, the batch about to be sent for `edits` and `rows`. The page still
    /// holds what was loaded.
    pub(in crate::app) fn reverse_of_batch(
        &self,
        tab: &Tab,
        edits: &[crate::workspace::PendingCellEdit],
        rows: &[crate::workspace::PendingSqlRow],
        request: &MutationRequest,
    ) -> Option<Reversed> {
        use crate::workspace::PendingSqlRow;
        let batch: SqlBatch = serde_json::from_value(request.payload.clone()).ok()?;
        let tab_id = tab.id;
        let structure = &self.workspace.runtime(tab_id)?.structure_columns;
        let grid = self.grid(tab_id);
        let dynamodb = self.tab_connection_kind(tab_id) == Some(ConnectionKind::Dynamodb);
        let (edit_changes, row_changes) = super::editing::batch_change_indexes(edits, rows);
        let mut edits_of: HashMap<usize, Vec<&crate::workspace::PendingCellEdit>> = HashMap::new();
        for (edit, change) in edits.iter().zip(edit_changes) {
            edits_of.entry(change).or_default().push(edit);
        }
        let deleted: std::collections::HashSet<usize> = rows.iter().filter_map(|row| match row {
            PendingSqlRow::Delete { row, .. } => Some(*row),
            PendingSqlRow::Insert { .. } => None,
        }).collect();
        let first_row = row_changes.first().copied().unwrap_or(batch.changes.len());
        let mut nulls_left_out = false;
        let old_value = |edit: &crate::workspace::PendingCellEdit| -> Result<Json, String> {
            let name = &edit.request.column;
            let source = (0..grid.column_count()).find(|column| grid.column_name(*column) == Some(name)).ok_or_else(|| name.clone())?;
            // The row must still be the one the edit was made on.
            if self.sql_row_key(tab_id, edit.row).as_ref() != Ok(&edit.key) {
                return Err(name.clone());
            }
            let position = CellPosition { row: edit.row, column: source };
            if grid.cell_is_null(position) {
                return Ok(Json::Null);
            }
            let text = grid.full_cell_text(position).ok_or_else(|| name.clone())?;
            let value = mutation_value_from_cell(&text, &self.sql_edit_data_type(tab_id, source, edit.row)).map_err(|error| format!("{name}: {error}"))?;
            let data_type = structure.iter().find(|column| column.name == *name).map_or("", |column| column.data_type.as_str());
            Ok(mutation_value_to_json_for(&value, data_type))
        };
        let opposites = batch
            .changes
            .iter()
            .enumerate()
            .map(|(index, sent)| match sent.op {
                SqlRowOp::Update => {
                    let edits = edits_of.get(&index).map(Vec::as_slice).unwrap_or_default();
                    // The row was deleted after it: bringing it back brings the old values too.
                    if edits.iter().any(|edit| deleted.contains(&edit.row)) {
                        let mut nothing = sql_change(SqlRowOp::Update);
                        nothing.key = sent.key.clone();
                        return Opposite::Step(Box::new(SqlStep { change: nothing, now: Now::Gone }));
                    }
                    let now = Now::Holds(sent.values.clone());
                    if dynamodb {
                        return Opposite::Step(Box::new(SqlStep { change: reverse_item_update(sent), now }));
                    }
                    let mut change = sql_change(SqlRowOp::Update);
                    change.key = sent.key.clone();
                    for edit in edits {
                        match old_value(edit) {
                            Ok(value) => change.values.insert(edit.request.column.clone(), value),
                            Err(reason) => return Opposite::Blocked(t!("grid.undo_save_no_old_value", key = key_label(&sent.key), reason = reason).into_owned()),
                        };
                    }
                    Opposite::Step(Box::new(SqlStep { change, now }))
                }
                SqlRowOp::Insert => Opposite::DeleteAdded { given: sent.values.clone() },
                SqlRowOp::Delete => {
                    let Some(PendingSqlRow::Delete { row, .. }) = rows.get(index - first_row) else {
                        return Opposite::Blocked(t!("grid.undo_save_no_key").into_owned());
                    };
                    let refused = |reason: String| Opposite::Blocked(t!("grid.undo_save_no_row", key = key_label(&sent.key), reason = reason).into_owned());
                    if self.sql_row_key(tab_id, *row).as_ref() != Ok(&sent.key) {
                        return refused(super::editing::SqlEditError::StaleRow.to_string());
                    }
                    match self.restored_row(tab, *row) {
                        Ok(change) => {
                            nulls_left_out |= dynamodb && (0..grid.column_count()).any(|column| grid.cell_state(CellPosition { row: *row, column }) == crate::grid::CellState::Null);
                            Opposite::Step(Box::new(SqlStep { change, now: Now::Gone }))
                        }
                        Err(reason) => refused(reason),
                    }
                }
            })
            .collect();
        Some(Reversed { opposites, key_columns: structure.iter().filter(|column| column.primary_key).cloned().collect(), nulls_left_out })
    }

    /// The insert that brings row `row` of the page back as it was, its key and identity value included.
    fn restored_row(&self, tab: &Tab, row: usize) -> Result<SqlRowChange, String> {
        let request = self.copied_sql_row(tab.id, row, true).and_then(|copy| match copy {
            super::mutations::CloneSqlRow::Ready(request) => Ok(request),
            super::mutations::CloneSqlRow::NeedsValues { missing, .. } => Err(missing.join(", ")),
        })?;
        let pending = [crate::workspace::PendingSqlRow::Insert { request, row }];
        let built = self.driver_sql_batch_request(tab, &[], &pending).map_err(|error| error.to_string())?;
        let batch: SqlBatch = serde_json::from_value(built.payload).map_err(|error| error.to_string())?;
        let mut change = batch.changes.into_iter().next().ok_or_else(String::new)?;
        change.keep_identity = self.workspace.runtime(tab.id).is_some_and(|runtime| {
            runtime.structure_columns.iter().any(|column| column.auto_increment == Some(true) && change.values.contains_key(&column.name))
        });
        Ok(change)
    }

    /// Keeps what undoes the batch that just ended with `result`.
    pub(in crate::app) fn keep_saved_batch(&mut self, tab: &Tab, reversed: Option<Reversed>, result: &Result<(), SqlApplyError>, inserted_keys: &[Map<String, Json>]) {
        let applied: Box<dyn Fn(usize) -> bool> = match result {
            Ok(()) => Box::new(|_| true),
            Err(SqlApplyError::PartiallyApplied(partial)) => {
                if !partial.unknown.is_empty() {
                    self.view_mut(tab.id).saved.forget();
                }
                Box::new(|index| partial.applied.contains(&index))
            }
            Err(error) => {
                if error.outcome_unknown() {
                    self.view_mut(tab.id).saved.forget();
                }
                return;
            }
        };
        let Some(reversed) = reversed else {
            self.view_mut(tab.id).saved.forget();
            return;
        };
        let (mut steps, blocked) = steps_of(&reversed, applied, inserted_keys);
        // An update of a row the same save deleted has nothing to send.
        steps.retain(|step| step.change.op != SqlRowOp::Update || !step.change.values.is_empty() || !step.change.remove.is_empty());
        self.keep_saved(tab, Steps::Sql(steps), blocked, reversed.nulls_left_out);
    }

    pub(in crate::app) fn keep_saved(&mut self, tab: &Tab, steps: Steps, blocked: Vec<String>, nulls_left_out: bool) {
        if steps.len() == 0 && blocked.is_empty() {
            return;
        }
        let saved = SavedChanges {
            id: 0,
            connection: tab.connection_id.clone(),
            database: tab.database.clone(),
            schema: tab.schema.clone(),
            table: tab.collection.clone(),
            steps,
            blocked,
            nulls_left_out,
        };
        self.view_mut(tab.id).saved.push(saved);
    }

    /// The newest save of the tab, when it can be undone now: nothing is staged or on its way, and the tab still shows
    /// the table it was made on.
    pub(in crate::app) fn last_save(&self, tab_id: u64) -> Option<&Rc<SavedChanges>> {
        let (tab, runtime) = (self.workspace.tab(tab_id)?, self.workspace.runtime(tab_id)?);
        if runtime.has_staged_changes() || runtime.sql_apply_running || self.mongo_commit_running(tab_id) {
            return None;
        }
        self.view(tab_id).saved.entries.last().filter(|saved| {
            saved.connection == tab.connection_id && saved.database == tab.database && saved.schema == tab.schema && saved.table == tab.collection
        })
    }

    pub(in crate::app) fn open_undo_save_of_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.workspace.active_tab().map(|tab| tab.id) {
            self.open_undo_save(tab_id, window, cx);
        }
    }

    /// "Undo Save": looks at the rows of the newest save, then asks with the statements in view.
    pub(in crate::app) fn open_undo_save(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.view(tab_id).saved.checking || self.refuse_read_only_edit(tab_id, cx) {
            return;
        }
        let Some(saved) = self.last_save(tab_id).cloned() else {
            window.push_notification(t!("grid.undo_save_nothing"), cx);
            return;
        };
        let check = self.look_at_saved_rows(tab_id, &saved, cx);
        self.view_mut(tab_id).saved.checking = true;
        cx.spawn_in(window, async move |this, cx| {
            let checked = check.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.view_mut(tab_id).saved.checking = false;
                // Something was staged, saved or undone meanwhile, or another dialog is open.
                if this.last_save(tab_id).is_some_and(|last| last.id == saved.id) && !window.has_active_dialog(cx) {
                    this.show_undo_save(tab_id, &saved, checked, window, cx);
                }
            });
        })
        .detach();
    }

    /// Reads the rows of `saved` by their keys, to tell what changed since.
    fn look_at_saved_rows(&mut self, tab_id: u64, saved: &Rc<SavedChanges>, cx: &mut Context<Self>) -> gpui::Task<Checked> {
        let not = gpui::Task::ready(Checked::Not);
        let Some(tab) = self.workspace.tab(tab_id).cloned() else { return not };
        let count = saved.steps.len();
        if count == 0 {
            return gpui::Task::ready(Checked::Changed(Vec::new()));
        }
        if count > MAX_CHECKED_ROWS {
            return not;
        }
        let structure = self.workspace.runtime(tab_id).map(|runtime| runtime.structure_columns.clone()).unwrap_or_default();
        let mut query = engine_driver_api::QueryRequest {
            kind: "sql".into(),
            operation_id: crate::mongo_result::STAGED_OPERATION_ID,
            database: Some(tab.database.clone()).filter(|database| !database.is_empty()),
            object: None,
            offset: 0,
            limit: count as u64 + 1,
            payload: Json::Null,
        };
        match &saved.steps {
            Steps::Sql(steps) => {
                let target = self.sql_copy_target(&tab);
                if target.dialect.partiql {
                    return gpui::Task::ready(Checked::ByServer);
                }
                if target.dialect.search {
                    return not;
                }
                let key_columns: Vec<_> = structure.iter().filter(|column| column.primary_key).cloned().collect();
                let mut columns: Vec<String> = key_columns.iter().map(|column| column.name.clone()).collect();
                let mut keys = Vec::with_capacity(count);
                for step in steps {
                    if let Now::Holds(values) = &step.now {
                        for name in values.keys() {
                            if !columns.contains(name) {
                                columns.push(name.clone());
                            }
                        }
                    }
                    keys.push(if step.change.op == SqlRowOp::Insert { step.change.values.clone() } else { step.change.key.clone() });
                }
                let Ok(sql) = super::apply_in_place::rows_by_key_sql(target, tab.schema.as_deref(), &tab.collection, &columns, &key_columns, &keys) else { return not };
                query.payload = serde_json::json!({ "sql": sql });
            }
            Steps::Mongo(steps) => {
                let ids: Vec<&Json> = steps
                    .iter()
                    .filter_map(|step| if step.request.kind == "insert" { step.request.payload.get("_id") } else { step.request.identity.get("_id") })
                    .collect();
                let filter = serde_json::json!({ "_id": { "$in": ids } }).to_string();
                query.kind = "mongo_find".into();
                query.object = Some(tab.collection.clone());
                query.payload = super::mongo::mongo_query_payload(&filter, "", "");
            }
        }
        let Ok(PreparedDriverQuery { session, runner, operation }) = self.begin_driver_query(&tab.connection_id) else { return not };
        query.operation_id = operation.operation_id;
        let Ok(request) = serde_json::to_string(&query) else { return not };
        let saved = Rc::clone(saved);
        let mongo = matches!(saved.steps, Steps::Mongo(_));
        enum Found {
            Rows(arrow_array::RecordBatch),
            Documents(Vec<Map<String, Json>>),
        }
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                if !mongo {
                    return super::apply_in_place::read_rows(&session, &runner, &request).map(Found::Rows);
                }
                let page = runner.open_query(&request)?;
                let documents = (0..page.row_count)
                    .map(|row| runner.inspect_row(page.page_id, row).map(|fields| document_of_fields(fields.fields)))
                    .collect::<Result<Vec<_>, _>>();
                runner.release_page(page.page_id);
                Ok(Found::Documents(documents?))
            })
            .await
        });
        let timer = cx.background_executor().timer(CHECK_TIMEOUT);
        cx.spawn(async move |_, cx| {
            let found = smol::future::or(async { Some(work.await) }, async {
                timer.await;
                None
            })
            .await;
            match (found, &saved.steps) {
                (Some(Ok(Found::Rows(batch))), Steps::Sql(steps)) => {
                    let page = crate::grid_arrow::ArrowGridSource::new(vec![Arc::new(batch)]);
                    Checked::Changed(changed_since(steps, &structure, &page))
                }
                (Some(Ok(Found::Documents(documents))), Steps::Mongo(steps)) => Checked::Changed(documents_changed_since(steps, &documents)),
                (None, _) => {
                    cx.update(|cx| cancel_driver_operation(operation, cx));
                    Checked::Not
                }
                _ => Checked::Not,
            }
        })
    }

    /// The text the dialog shows for `saved`: its statements, and the language they are in.
    pub(in crate::app) fn undo_save_script(&self, tab_id: u64, saved: &SavedChanges) -> (String, &'static str) {
        let Some(tab) = self.workspace.tab(tab_id) else { return (String::new(), "text") };
        let mut lines: Vec<String> = Vec::new();
        let language = match &saved.steps {
            Steps::Mongo(steps) => {
                lines.extend(steps.iter().take(MAX_LISTED).map(mongo_statement));
                "javascript"
            }
            Steps::Sql(steps) => {
                let target = self.sql_copy_target(tab);
                let table = crate::sql_table::qualified_table(target.dialect, tab.schema.as_deref(), &tab.collection).unwrap_or_else(|_| tab.collection.clone());
                let structure = self.workspace.runtime(tab_id).map(|runtime| runtime.structure_columns.as_slice()).unwrap_or_default();
                let types = |name: &str| structure.iter().find(|column| column.name == name).map(|column| column.data_type.clone()).unwrap_or_default();
                lines.extend(steps.iter().take(MAX_LISTED).map(|step| statement_of(&step.change, target, &table, &types)));
                if target.dialect.partiql || target.dialect.search { "text" } else { "sql" }
            }
        };
        let comment = match language {
            "sql" => "-- ",
            "javascript" => "// ",
            _ => "",
        };
        // A cut statement could still be one that runs: a long one is named, not cut.
        for line in &mut lines {
            if line.len() > MAX_STATEMENT {
                let start: String = line.chars().take(60).map(|c| if c.is_control() { ' ' } else { c }).collect();
                *line = format!("{comment}{}", t!("grid.undo_save_long", start = start, size = line.len() / 1024));
            }
        }
        if saved.steps.len() > MAX_LISTED {
            lines.push(format!("{comment}{}", t!("grid.undo_save_more", count = saved.steps.len() - MAX_LISTED)));
        }
        (lines.join("\n"), language)
    }

    pub(in crate::app) fn show_undo_save(&mut self, tab_id: u64, saved: &Rc<SavedChanges>, checked: Checked, window: &mut Window, cx: &mut Context<Self>) {
        let count = saved.steps.len();
        let (script, language) = self.undo_save_script(tab_id, saved);
        let connection = self.connection_subject(&saved.connection, &self.effective_for(&saved.connection));
        let summary = t!("grid.undo_save_summary", count = count, table = saved.table, connection = connection).into_owned();
        let blocked = shortened(&saved.blocked);
        let (changed, note) = match checked {
            Checked::Changed(changed) => (shortened(&changed), None),
            Checked::Not => (Vec::new(), Some(t!("grid.undo_save_not_checked").into_owned())),
            Checked::ByServer => (Vec::new(), Some(t!("grid.undo_save_checked_by_server").into_owned())),
        };
        let mut notes: Vec<String> = note.into_iter().collect();
        if saved.nulls_left_out {
            notes.push(t!("grid.undo_save_nulls").into_owned());
        }
        notes.push(t!("grid.undo_save_triggers").into_owned());
        let id = saved.id;
        let root = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let (enter, click) = (root.clone(), root.clone());
            let list = |selector: &'static str, title: String, lines: &[String], colour: gpui::Hsla| {
                div()
                    .debug_selector(move || selector.into())
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .text_size(px(12.0))
                    .child(div().text_color(colour).child(title))
                    .children(lines.iter().map(|line| div().pl(px(8.0)).text_color(theme::text_muted()).child(line.clone())))
            };
            let code = (!script.is_empty()).then(|| {
                div().h(px(160.0)).mx(px(-8.0)).flex().flex_col().child(super::query_preview_body(
                    "undo-save",
                    tab_id,
                    language,
                    Some(script.clone()),
                    String::new(),
                    t!("grid.copy_query").into(),
                ))
            });
            dialog
                .title(t!("grid.undo_save_title").into_owned())
                .w(px(620.0))
                .child(
                    div()
                        .debug_selector(|| "undo-save-body".into())
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(div().child(summary.clone()))
                        .when(!changed.is_empty(), |body| body.child(list("undo-save-changed", t!("grid.undo_save_changed").into_owned(), &changed, theme::warning().into())))
                        .when(!blocked.is_empty(), |body| body.child(list("undo-save-blocked", t!("grid.undo_save_blocked").into_owned(), &blocked, theme::warning().into())))
                        .children(code)
                        .child(
                            div()
                                .debug_selector(|| "undo-save-notes".into())
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .text_size(px(11.0))
                                .text_color(theme::text_muted())
                                .children(notes.iter().map(|note| div().child(note.clone()))),
                        ),
                )
                .on_ok(move |_, _, cx| {
                    let _ = enter.update(cx, |this, cx| this.undo_save(tab_id, id, cx));
                    true
                })
                .footer(
                    gpui_component::dialog::DialogFooter::new()
                        .child(
                            Button::new("undo-save-cancel")
                                .label(t!("common.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "undo-save-cancel".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("undo-save-confirm")
                                .label(t!("grid.undo_save"))
                                .compact()
                                .primary()
                                .disabled(count == 0)
                                .debug_selector(|| "undo-save-confirm".into())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = click.update(cx, |this, cx| this.undo_save(tab_id, id, cx));
                                }),
                        ),
                )
        });
    }

    /// Sends what undoes the save `id`, the newest one of the tab.
    pub(in crate::app) fn undo_save(&mut self, tab_id: u64, id: u64, cx: &mut Context<Self>) {
        if self.refuse_read_only_edit(tab_id, cx) {
            return;
        }
        let Some(saved) = self.last_save(tab_id).filter(|last| last.id == id && last.steps.len() > 0).cloned() else { return };
        // The running query's result would replace the page this is about to read again.
        if self.workspace.runtime(tab_id).is_some_and(|runtime| !runtime.query.can_run()) {
            self.view_mut(tab_id).detail_ui.error = Some(super::editing::SqlEditError::QueryRunning.to_string());
            self.notify_tab(tab_id, cx);
            return;
        }
        self.view_mut(tab_id).detail_ui.error = None;
        match &saved.steps {
            Steps::Sql(steps) => {
                let batch = SqlBatch { changes: steps.iter().map(|step| step.change.clone()).collect(), report_inserted_keys: false };
                let identity = SqlTableIdentity { schema: saved.schema.clone().filter(|schema| !schema.is_empty()) };
                let (Ok(identity), Ok(payload)) = (serde_json::to_value(identity), serde_json::to_value(batch)) else { return };
                let request = MutationRequest {
                    operation_id: crate::mongo_result::STAGED_OPERATION_ID,
                    kind: "batch".into(),
                    database: Some(saved.database.clone()).filter(|database| !database.is_empty()),
                    object: Some(saved.table.clone()),
                    identity,
                    payload,
                };
                self.send_sql_batch(tab_id, saved.connection.clone(), request, cx, move |this, result, cx| this.finish_undo_batch(tab_id, id, result.map(|_| ()), cx));
            }
            Steps::Mongo(steps) => {
                let requests: Vec<_> = steps.iter().map(|step| step.request.clone()).collect();
                if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                    runtime.mongo.commit_status = crate::mongo_result::MongoCommitStatus::Running;
                }
                self.send_next_mongo_mutation(tab_id, saved.connection.clone(), requests.into_iter(), 0, Box::new(move |this, result, _, cx| this.finish_undo_commit(tab_id, id, result, cx)), cx);
            }
        }
        self.notify_tab(tab_id, cx);
    }

    fn finish_undo_batch(&mut self, tab_id: u64, id: u64, result: Result<(), SqlApplyError>, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.sql_apply_running = false;
        }
        let connection = self.workspace.tab(tab_id).map(|tab| tab.connection_id.clone());
        let mut reload = true;
        let mut message = None;
        let unknown = result.as_ref().is_err_and(SqlApplyError::outcome_unknown);
        match result {
            Ok(()) => self.view_mut(tab_id).saved.remove(id),
            Err(SqlApplyError::Cancelled) => {
                reload = false;
                message = Some(t!("grid.undo_save_cancelled").into_owned());
            }
            Err(SqlApplyError::Failed(error)) => {
                // Refused as a whole: the page is what the server holds.
                reload = unknown;
                self.report_error(Area::Mutation, connection.as_deref(), &error);
                let error = super::query_error::readable(&crate::sessions::redact_secrets(&error));
                message = Some(t!("grid.undo_save_failed", error = error).into_owned());
            }
            Err(SqlApplyError::PartiallyApplied(partial)) => {
                self.report_error(Area::Mutation, connection.as_deref(), &partial.message);
                if let Some(saved) = self.view_mut(tab_id).saved.get_mut(id) {
                    if let Steps::Sql(steps) = &mut saved.steps {
                        let mut index = 0;
                        steps.retain(|_| {
                            index += 1;
                            !partial.applied.contains(&(index - 1))
                        });
                    }
                }
                message = Some(t!("grid.undo_save_partial", count = partial.applied.len(), error = crate::sessions::redact_secrets(&partial.message)).into_owned());
            }
        }
        if reload {
            self.keep_grid_view_for_reload(tab_id);
            self.rerun_shown_result(tab_id, false, cx);
        }
        self.view_mut(tab_id).detail_ui.error = message;
        self.notify_tab(tab_id, cx);
    }

    fn finish_undo_commit(&mut self, tab_id: u64, id: u64, result: Result<usize, (usize, DriverQueryError)>, cx: &mut Context<Self>) {
        let connection = self.workspace.tab(tab_id).map(|tab| tab.connection_id.clone());
        let done = match &result {
            Ok(done) | Err((done, _)) => *done,
        };
        let status = match result {
            Ok(_) => {
                self.view_mut(tab_id).saved.remove(id);
                crate::mongo_result::MongoCommitStatus::Idle
            }
            Err((_, error)) => {
                if let Some(saved) = self.view_mut(tab_id).saved.get_mut(id) {
                    if let Steps::Mongo(steps) = &mut saved.steps {
                        steps.drain(..done.min(steps.len()));
                    }
                }
                self.note_driver_connection_lost(tab_id, &error);
                let text = error.to_string();
                if !error.is_cancelled() {
                    self.report_error(Area::Mutation, connection.as_deref(), &text);
                }
                crate::mongo_result::MongoCommitStatus::Partial { committed: done, error: super::query_error::readable(&crate::sessions::redact_secrets(&text)) }
            }
        };
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.commit_status = status;
        }
        if done > 0 {
            self.run_tab_query(tab_id, cx);
        }
        self.notify_tab(tab_id, cx);
    }

    /// The rows of the page `mutations` change, to read their documents before the page is dropped: `(row, page, row in it)`.
    pub(in crate::app) fn mongo_rows_to_keep(&self, tab_id: u64, mutations: &[PendingMongoMutation]) -> Vec<(usize, u64, u64)> {
        let Some(runtime) = self.workspace.runtime(tab_id) else { return Vec::new() };
        let mut rows: Vec<usize> = mutations
            .iter()
            .filter_map(|mutation| match mutation {
                PendingMongoMutation::Update { row, .. } | PendingMongoMutation::Unset { row, .. } | PendingMongoMutation::Delete { row, .. } => Some(*row),
                PendingMongoMutation::Insert { .. } => None,
            })
            .filter(|row| *row < runtime.grid.row_count())
            .collect();
        rows.sort_unstable();
        rows.dedup();
        rows.into_iter().filter_map(|row| runtime.driver_page_of_row(runtime.grid.source_row(row) as u64).map(|(page, held)| (row, page, held))).collect()
    }

    /// Keeps what undoes the first `committed` of `mutations`.
    pub(in crate::app) fn keep_saved_documents(&mut self, tab: &Tab, mutations: &[PendingMongoMutation], committed: usize, documents: &HashMap<usize, Map<String, Json>>, whole: bool) {
        let (steps, blocked) = mongo_steps(&mutations[..committed.min(mutations.len())], documents, whole);
        self.keep_saved(tab, Steps::Mongo(steps), blocked, false);
    }
}

/// The document whose top-level fields are `fields`.
pub(in crate::app) fn document_of_fields(fields: Vec<engine_driver_api::RowField>) -> Map<String, Json> {
    fields.into_iter().map(|field| (field.name, field.value)).collect()
}
