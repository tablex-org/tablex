//! Object dependencies and column lineage: what a table, view or column uses, what uses it, and which columns elsewhere share its name
//! (no GPUI, no driver).
//!
//! * `sql`: the catalog reads per dialect, each answering rows of `direction, kind, schema, name, how, text`;
//! * here: the model (`Item`, graded `Certain` / `Likely` / `Possible`), how the rows, the table's own description (foreign keys in and
//!   out, triggers) and the query history become items, and the text search the grading rests on.
//!
//! The grade is how much the app knows: a foreign key or a row of the server's dependency catalog (`pg_depend`, `VIEW_TABLE_USAGE`,
//! `sys.sql_expression_dependencies`, `ALL_DEPENDENCIES`, a trigger's own table) is **certain**; a definition that names the object
//! with its schema, or that names a column of a table the catalog says it depends on, is **likely**; a definition that holds the bare
//! name as a word, a column of the same name elsewhere, and a statement of the history are **possible**.

use engine_driver_api::sql::{TableForeignKey, TableProperties};

use crate::connections::ConnectionKind;

pub mod sql;

/// How sure the app is. Ordered from the surest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Grade {
    Certain,
    Likely,
    Possible,
}

/// Where an item stands to the subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Direction {
    /// The subject uses it (the tables a view reads, the tables a foreign key points at).
    Uses,
    /// It uses the subject (a view, a routine, a trigger, a table with a foreign key to it).
    UsedBy,
    /// Not a dependency: a column of the same name in another table.
    Related,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    ForeignKey,
    Table,
    View,
    MaterializedView,
    Routine,
    Trigger,
    Column,
    History,
}

/// What clicking an item opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Open {
    Nothing,
    /// A table or view, in a data tab.
    Table { schema: String, name: String },
    /// A definition or a statement, in a new SQL editor.
    Text { title: String, text: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub direction: Direction,
    pub kind: Kind,
    pub grade: Grade,
    pub schema: String,
    pub name: String,
    /// What a person reads after the name: the columns of a foreign key, the column of the same name, the time of a statement.
    pub detail: String,
    pub open: Open,
}

/// What the dependencies are asked of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    pub kind: ConnectionKind,
    /// The namespace the server's catalog names it by: the schema (PostgreSQL, SQL Server, Oracle, DuckDB, SQLite's `main`), the database
    /// for MySQL, MariaDB and ClickHouse.
    pub place: String,
    pub name: String,
    pub is_view: bool,
    /// A column of the object: the lineage of that column.
    pub column: Option<String>,
}

/// Whether `c` can be part of a name (so a name is a word of a text only between others).
fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$' || c == '#'
}

/// Where `word` is a whole word of `text` (case-insensitive; a quote, a bracket or a dot is not part of a word): the byte offsets of each.
fn word_positions(text: &str, word: &str) -> Vec<usize> {
    if word.is_empty() {
        return Vec::new();
    }
    let (text, word) = (text.to_lowercase(), word.to_lowercase());
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(&word) {
        let start = from + at;
        let end = start + word.len();
        let before = text[..start].chars().next_back().is_none_or(|c| !is_name_char(c));
        let after = text[end..].chars().next().is_none_or(|c| !is_name_char(c));
        if before && after {
            found.push(start);
        }
        from = start + text[start..].chars().next().map_or(1, char::len_utf8);
    }
    found
}

/// Whether `word` is a whole word of `text`.
pub fn mentions(text: &str, word: &str) -> bool {
    !word_positions(text, word).is_empty()
}

/// Whether `text` writes `name` after `place` and a dot (`public.orders`, `"public"."orders"`, `` `shop`.`orders` ``, `[dbo].[orders]`).
pub fn mentions_qualified(text: &str, place: &str, name: &str) -> bool {
    if place.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let place = place.to_lowercase();
    word_positions(text, name).into_iter().any(|at| {
        let before = lower[..at].trim_end_matches(['"', '`', '[', ']']);
        let Some(before) = before.strip_suffix('.') else { return false };
        let before = before.trim_end_matches(['"', '`', '[', ']']);
        before.ends_with(&place) && before[..before.len() - place.len()].chars().next_back().is_none_or(|c| !is_name_char(c))
    })
}

/// How sure a definition `text` makes it that it names `name` of `place`; `None` when it does not name it at all.
fn text_grade(text: &str, place: &str, name: &str) -> Option<Grade> {
    if !mentions(text, name) {
        None
    } else if mentions_qualified(text, place, name) {
        Some(Grade::Likely)
    } else {
        Some(Grade::Possible)
    }
}

fn kind_of(word: &str) -> Option<Kind> {
    Some(match word {
        "table" => Kind::Table,
        "view" => Kind::View,
        "matview" => Kind::MaterializedView,
        "routine" => Kind::Routine,
        "trigger" => Kind::Trigger,
        "column" => Kind::Column,
        _ => return None,
    })
}

fn open_for(kind: Kind, schema: &str, name: &str, text: &str) -> Open {
    match kind {
        Kind::Table | Kind::View | Kind::MaterializedView | Kind::Column => Open::Table { schema: schema.to_owned(), name: name.to_owned() },
        Kind::Routine | Kind::Trigger if !text.trim().is_empty() => Open::Text { title: name.to_owned(), text: text.to_owned() },
        _ => Open::Nothing,
    }
}

/// PostgreSQL's definition of a function ends `...FROM orders$function$`: the tag is part of no name, and `$` is a name character (Oracle's
/// `V$SESSION`), so the tags (`$$`, `$function$`, `$body$`) are blanked before a name is looked for. The text of every other engine is
/// left as it is. (The MCP server's `object_dependencies` does the same, in `engine_agent::dependencies`.)
fn blank_dollar_quotes(kind: ConnectionKind, text: &str) -> String {
    if kind != ConnectionKind::Postgres || !text.contains('$') {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        if chars[at] == '$' {
            let tag = chars[at + 1..].iter().take_while(|c| c.is_alphanumeric() || **c == '_').count();
            if chars.get(at + 1 + tag) == Some(&'$') && !chars.get(at + 1).is_some_and(char::is_ascii_digit) {
                out.extend(std::iter::repeat_n(' ', tag + 2));
                at += tag + 2;
                continue;
            }
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

/// The items of the rows the queries of `sql` answered (`direction, kind, schema, name, how, text`). A row that does not have those six
/// parts, or names a kind this does not know, is left out.
pub fn items_from_rows(subject: &Subject, rows: &[Vec<Option<String>>]) -> Vec<Item> {
    let mut items = Vec::new();
    for row in rows {
        let cell = |at: usize| row.get(at).and_then(|cell| cell.as_deref()).unwrap_or_default();
        let direction = match cell(0) {
            "uses" => Direction::Uses,
            "used_by" => Direction::UsedBy,
            "related" => Direction::Related,
            _ => continue,
        };
        let Some(kind) = kind_of(cell(1)) else { continue };
        let (schema, name, how) = (cell(2), cell(3), cell(4));
        let text = &blank_dollar_quotes(subject.kind, cell(5));
        if name.is_empty() {
            continue;
        }
        let grade = match (how, direction) {
            ("catalog", _) => Grade::Certain,
            // Another column of the same name: nothing links them but the name.
            ("name", _) => Grade::Possible,
            // A definition that holds the name of the thing it uses.
            ("text", Direction::Uses) => match text_grade(text, schema, name) {
                Some(grade) => grade,
                None => continue,
            },
            // A definition that holds the name of the subject.
            ("text", _) => match text_grade(text, &subject.place, &subject.name) {
                Some(grade) => grade,
                None => continue,
            },
            _ => continue,
        };
        let detail = if kind == Kind::Column { text.to_owned() } else { String::new() };
        let mut item = Item { direction, kind, grade, schema: schema.to_owned(), name: name.to_owned(), detail, open: open_for(kind, schema, name, text) };
        // A column of the subject: only what names it, and only as sure as the text says.
        if let (Some(column), Direction::UsedBy) = (&subject.column, direction) {
            match refine_for_column(&item, column, text) {
                Some(grade) => item.grade = grade,
                None => continue,
            }
        }
        items.push(item);
    }
    items
}

/// The grade of a dependent of a table for one of its columns: its text names the column (at most likely: the table is what the
/// catalog knows), or selects everything (possible), or is unknown (possible). `None`: its text does not name the column.
fn refine_for_column(item: &Item, column: &str, text: &str) -> Option<Grade> {
    if matches!(item.kind, Kind::Column | Kind::History) {
        return Some(item.grade);
    }
    if text.trim().is_empty() {
        return Some(Grade::Possible);
    }
    if mentions(text, column) {
        return Some(item.grade.max(Grade::Likely));
    }
    // `SELECT *` (or `t.*`) reads every column, the one asked about included.
    selects_everything(text).then_some(Grade::Possible)
}

/// Whether `text` has a wildcard in a select list (`SELECT *`, `t.*`, `a, *`): not `count(*)`, a product or a comment.
fn selects_everything(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    chars.iter().enumerate().any(|(at, &ch)| {
        if ch != '*' {
            return false;
        }
        let before = chars[..at].iter().rposition(|c| !c.is_whitespace());
        let previous = before.map(|position| chars[position]);
        let next = chars[at + 1..].iter().find(|c| !c.is_whitespace()).copied();
        // `/* ... */` and `count(*)`.
        if previous == Some('/') || next == Some('/') || previous == Some('(') || next == Some(')') {
            return false;
        }
        match previous {
            Some('.' | ',') => true,
            // A word before it is a keyword of a select list, or the left side of a product (`a * b`).
            Some(c) if is_name_char(c) => {
                let end = before.map_or(0, |position| position + 1);
                let start = chars[..end].iter().rposition(|c| !is_name_char(*c)).map_or(0, |position| position + 1);
                let word: String = chars[start..end].iter().collect::<String>().to_lowercase();
                matches!(word.as_str(), "select" | "distinct" | "all")
            }
            _ => false,
        }
    })
}

/// `schema.table` or `table` as (schema, table); the schema is `fallback` when the name has none.
fn split_qualified(text: &str, fallback: &str) -> (String, String) {
    let stripped = |part: &str| part.trim_matches(['"', '`', '[', ']']).to_owned();
    match text.rsplit_once('.') {
        Some((schema, table)) => (stripped(schema), stripped(table)),
        None => (fallback.to_owned(), stripped(text)),
    }
}

fn columns_text(columns: &[String]) -> String {
    columns.join(", ")
}

/// The foreign keys and triggers of the table, as the driver describes them: the ones that point out of the subject (it uses the table
/// they point at), the ones that point at it, and its own triggers. Certain: the server says so. For a column, only what involves it.
pub fn items_from_properties(subject: &Subject, properties: &TableProperties) -> Vec<Item> {
    let mut items = Vec::new();
    let involves = |columns: &[String]| subject.column.as_ref().is_none_or(|column| columns.iter().any(|candidate| candidate.eq_ignore_ascii_case(column)));
    let foreign_key = |fk: &TableForeignKey, direction: Direction| {
        let (table, columns) = match direction {
            Direction::Uses => (fk.referenced_table.as_str(), &fk.referenced_columns),
            _ => (fk.table.as_str(), &fk.columns),
        };
        let (schema, name) = split_qualified(table, &subject.place);
        let detail = match direction {
            Direction::Uses => format!("{} \u{2192} {}({})", columns_text(&fk.columns), name, columns_text(columns)),
            _ => format!("{}({}) \u{2192} {}", name, columns_text(columns), columns_text(&fk.referenced_columns)),
        };
        Item { direction, kind: Kind::ForeignKey, grade: Grade::Certain, open: Open::Table { schema: schema.clone(), name: name.clone() }, schema, name, detail }
    };
    for fk in properties.foreign_keys.iter().flatten().filter(|fk| involves(&fk.columns)) {
        items.push(foreign_key(fk, Direction::Uses));
    }
    for fk in properties.references.iter().flatten().filter(|fk| involves(&fk.referenced_columns)) {
        items.push(foreign_key(fk, Direction::UsedBy));
    }
    for trigger in properties.triggers.iter().flatten() {
        let text = trigger.definition.clone().unwrap_or_default();
        let grade = match &subject.column {
            None => Grade::Certain,
            Some(column) if mentions(&text, column) => Grade::Likely,
            // A trigger of the table that says nothing of the column (or whose text is not known): it may still touch it.
            Some(_) if text.trim().is_empty() || text.contains('*') => Grade::Possible,
            Some(_) => continue,
        };
        let detail = [trigger.timing.clone(), Some(trigger.events.join(" OR "))].into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
        items.push(Item { direction: Direction::UsedBy, kind: Kind::Trigger, grade, schema: subject.place.clone(), name: trigger.name.clone(), detail, open: open_for(Kind::Trigger, &subject.place, &trigger.name, &text) });
    }
    items
}

/// A statement from the query history.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryStatement {
    pub text: String,
}

/// The statements of the history that name the table (and the column): possible, since the history says what was typed, not what it did.
pub fn items_from_history(subject: &Subject, statements: &[HistoryStatement]) -> Vec<Item> {
    statements
        .iter()
        .filter(|statement| mentions(&statement.text, &subject.name) && subject.column.as_ref().is_none_or(|column| mentions(&statement.text, column)))
        .map(|statement| {
            let one_line: String = statement.text.split_whitespace().collect::<Vec<_>>().join(" ");
            let shown: String = one_line.chars().take(90).collect();
            Item {
                direction: Direction::UsedBy,
                kind: Kind::History,
                grade: Grade::Possible,
                schema: String::new(),
                name: if one_line.chars().count() > 90 { format!("{shown}\u{2026}") } else { shown },
                detail: String::new(),
                open: Open::Text { title: subject.name.clone(), text: statement.text.clone() },
            }
        })
        .collect()
}

/// Sorted as the dialog lists them (uses, used by, related; the surest first; then by kind and name) and without repeats: the same object
/// found twice keeps its surest grade.
pub fn merge(items: impl IntoIterator<Item = Item>) -> Vec<Item> {
    let mut merged: Vec<Item> = Vec::new();
    // A catalog that cannot tell a view from a materialized view says `view` for both: the same object, with the more specific kind kept.
    let same_kind = |a: Kind, b: Kind| a == b || matches!((a, b), (Kind::View, Kind::MaterializedView) | (Kind::MaterializedView, Kind::View));
    for item in items {
        match merged.iter_mut().find(|known| known.direction == item.direction && same_kind(known.kind, item.kind) && known.schema == item.schema && known.name == item.name && known.detail == item.detail) {
            Some(known) => {
                if item.grade < known.grade {
                    known.grade = item.grade;
                }
                if item.kind == Kind::MaterializedView {
                    known.kind = Kind::MaterializedView;
                }
                if known.open == Open::Nothing {
                    known.open = item.open;
                }
            }
            None => merged.push(item),
        }
    }
    merged.sort_by(|a, b| (a.direction, a.grade, a.kind, &a.schema, &a.name).cmp(&(b.direction, b.grade, b.kind, &b.schema, &b.name)));
    merged
}

#[cfg(test)]
mod tests;
