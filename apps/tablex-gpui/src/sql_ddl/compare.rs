//! Whole-schema compare (no GPUI, no I/O): two described schemas in, the objects that differ and the typed changes that turn the
//! target into the source out.
//!
//! * [`SchemaSnapshot`]: what was read of one side (the objects by name; a table is its [`TableProperties`], a view its definition).
//! * [`diff`]: matches objects with the dialect's [`NameRules`], normalizes what servers print differently for the same thing
//!   (types, defaults, a serial or identity column, the actions of a foreign key) and returns a [`SchemaDiff`]: one [`ObjectDiff`]
//!   per object with its item differences and the [`Change`]s that fix it. Every table id is the target's, and a foreign key that
//!   points inside the source schema points inside the target schema.
//! * [`assemble`] / [`Assembly::script`]: the checked objects' changes planned for the target's dialect (`plan_against`), as a script
//!   with a header, the destructive warnings, `BEGIN` / `COMMIT` where DDL is transactional, and a `-- NOT GENERATED:` comment for
//!   everything that cannot become SQL (a dialect that cannot do it, a view, a check constraint, a generated column).
//! * [`ddl_text`]: the DDL of one object as the typed model writes it (schema-free, so the two sides diff on what differs).
//!
//! Not compared: column character sets and collations, triggers, table comments, the order of columns when the option says so.
//! A column that exists only in the target is dropped only with `drop_target_only` (it is data), an index or foreign key always.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use engine_driver_api::sql::{ConstraintKind, TableColumn, TableForeignKey, TableIndex, TableProperties};

use super::schema::{LiveSchema, LiveTable};
use super::{
    plan_against, warnings, Change, ColumnAttributes, ColumnSpec, DdlDialect, DdlError, FkAction, Flavor, ForeignKeySpec, IndexSpec,
    NameRules, Planned, PrimaryKeyRef, Severity, TableId,
};
use crate::connections::ConnectionKind;

/// The checkboxes before Compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompareOptions {
    pub tables: bool,
    pub views: bool,
    pub indexes: bool,
    pub foreign_keys: bool,
    pub primary_keys: bool,
    pub column_comments: bool,
    /// Names that differ in case only are the same name (always on for MySQL and MariaDB, which fold them).
    pub ignore_case: bool,
    /// A table whose columns are the same in another order is the same table (the script cannot reorder columns).
    pub ignore_column_order: bool,
    /// Tables, views and columns only the target has are dropped by the script (off: they are listed and kept).
    pub drop_target_only: bool,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            tables: true,
            views: true,
            indexes: true,
            foreign_keys: true,
            primary_keys: true,
            column_comments: true,
            ignore_case: false,
            ignore_column_order: true,
            drop_target_only: false,
        }
    }
}

/// One table or view as read.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapObject {
    pub view: bool,
    /// `None`: only the name was read (a table of the target the source does not have).
    pub properties: Option<TableProperties>,
}

/// One side of a compare as read.
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaSnapshot {
    pub kind: ConnectionKind,
    /// What qualifies the side's tables in a change (PostgreSQL schema, MySQL database; `None` for SQLite).
    pub qualifier: Option<String>,
    pub objects: BTreeMap<String, SnapObject>,
}

/// The namespace that qualifies a table of `kind` in a change.
pub fn qualifier_of(kind: ConnectionKind, database: &str, schema: &str) -> Option<String> {
    let name = match kind {
        ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse => database,
        ConnectionKind::Sqlite => return None,
        _ => schema,
    };
    Some(name.to_owned()).filter(|name| !name.is_empty())
}

/// The order of the list: grouped by status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
    OnlySource,
    OnlyTarget,
    Different,
    Identical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Column,
    ColumnOrder,
    PrimaryKey,
    Index,
    ForeignKey,
    Constraint,
    Definition,
}

/// Relative to the source: `Added` is in the source only (the script adds it to the target).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    Added,
    Removed,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemDiff {
    pub kind: ItemKind,
    pub status: ItemStatus,
    pub name: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObjectDiff {
    /// The source's name, the target's for an object only the target has.
    pub name: String,
    pub view: bool,
    pub status: Status,
    /// The name the target has it under (it may differ from `name` in case); `None` for an object only the source has.
    pub target_name: Option<String>,
    pub items: Vec<ItemDiff>,
    /// What turns the target's object into the source's (ids are the target's); empty for a view.
    pub changes: Vec<Change>,
    /// What the script cannot do for this object (a check constraint, a generated column, a column kept in the target).
    pub notes: Vec<String>,
    /// A change narrows a column (a shorter or other type, NULL to NOT NULL): the data may not survive it, so the object is not
    /// checked by default.
    pub risky: bool,
}

impl ObjectDiff {
    /// The object is part of the script unless the user clears it: a difference, and a drop only when asked for.
    pub fn default_included(&self) -> bool {
        match self.status {
            Status::Identical => false,
            Status::OnlyTarget => !self.changes.is_empty(),
            _ => !self.risky,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SchemaDiff {
    pub objects: Vec<ObjectDiff>,
}

impl SchemaDiff {
    pub fn count(&self, status: Status) -> usize {
        self.objects.iter().filter(|object| object.status == status).count()
    }
}

struct Ctx<'a> {
    flavor: Flavor,
    rules: NameRules,
    opts: &'a CompareOptions,
    source_ns: Option<&'a str>,
    target_ns: Option<&'a str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Source,
    Target,
}

impl Ctx<'_> {
    fn ns(&self, side: Side) -> Option<&str> {
        match side {
            Side::Source => self.source_ns,
            Side::Target => self.target_ns,
        }
    }

    /// A type as compared: without the qualifier of its own side's schema (PostgreSQL prints a user-defined type outside the
    /// search path as `schema.type`).
    fn ty(&self, text: &str, side: Side) -> String {
        norm_type(self.flavor, &requalify(text, self.ns(side), None))
    }

    fn default(&self, column: &TableColumn, side: Side) -> Option<String> {
        norm_default(self.flavor, column, self.ns(side))
    }

    /// Source text (a type, a default) as the target writes it: the source schema's qualifier is the target's.
    fn written(&self, text: &str) -> String {
        requalify(text, self.source_ns, self.target_ns)
    }

    fn fold<'s>(&self, name: &'s str) -> Cow<'s, str> {
        if self.rules.ignore_case {
            Cow::Owned(name.to_ascii_lowercase())
        } else {
            Cow::Borrowed(name)
        }
    }
}

// ---- normalizing -----------------------------------------------------------------------------------

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `int(11) unsigned` is `int unsigned` (MySQL 8 stopped printing the width MariaDB still prints); `tinyint(1)` stays (a boolean).
fn strip_int_width(text: &str) -> String {
    for base in ["tinyint", "smallint", "mediumint", "bigint", "integer", "int"] {
        let Some(after) = text.strip_prefix(base).and_then(|rest| rest.strip_prefix('(')) else { continue };
        if let Some((digits, tail)) = after.split_once(')') {
            if digits.chars().all(|c| c.is_ascii_digit()) && !(base == "tinyint" && digits == "1") {
                return format!("{base}{tail}");
            }
        }
    }
    text.to_owned()
}

fn norm_type(flavor: Flavor, text: &str) -> String {
    let lowered = collapse(&text.to_ascii_lowercase()).replace(", ", ",");
    if flavor == Flavor::MySql {
        strip_int_width(&lowered)
    } else {
        lowered
    }
}

/// The default as the two servers of one kind print it the same: MariaDB quotes a string and writes `current_timestamp()`,
/// MySQL does neither, and both may print `NULL` for no default.
fn norm_default(flavor: Flavor, column: &TableColumn, namespace: Option<&str>) -> Option<String> {
    let raw = column.default_expression.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut text = collapse(&requalify(raw, namespace, None));
    if flavor == Flavor::MySql {
        if text.eq_ignore_ascii_case("null") {
            return None;
        }
        let lower = text.to_ascii_lowercase();
        let digits = lower.strip_prefix("current_timestamp").or_else(|| lower.strip_prefix("now")).map(|rest| rest.trim_start_matches('(').trim_end_matches(')').to_owned());
        if let Some(digits) = digits.filter(|digits| digits.chars().all(|c| c.is_ascii_digit())) {
            text = if digits.is_empty() { "current_timestamp".into() } else { format!("current_timestamp({digits})") };
        } else if text.len() >= 2 && text.starts_with('\'') && text.ends_with('\'') {
            text = text[1..text.len() - 1].replace("''", "'");
        }
    }
    Some(text)
}

/// A generated column's expression, in a form both servers share.
fn norm_expression(column: &TableColumn) -> String {
    let raw = column.attributes.as_ref().and_then(|a| a.generation_expression.as_deref()).filter(|e| !e.is_empty()).or(column.default_expression.as_deref()).unwrap_or("");
    collapse(&raw.to_ascii_lowercase()).replace(['`', '"'], "").replace(' ', "")
}

/// `text` with the qualifier `namespace.` of its identifiers (`"namespace".`, `` `namespace`. `` too) replaced by `to` (removed when
/// `None`). Only whole identifiers are touched: `data.id` keeps its `a` when the namespace is `a`, a string literal is copied as it is,
/// and a quoted identifier matches by its unquoted name.
fn requalify(text: &str, from: Option<&str>, to: Option<&str>) -> String {
    let Some(from) = from.filter(|from| !from.is_empty()) else { return text.to_owned() };
    let chars: Vec<char> = text.chars().collect();
    let from_chars: Vec<char> = from.chars().collect();
    let is_ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let starts_name = |c: char| c.is_alphabetic() || c == '_' || c == '"' || c == '`';
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            // A string literal ('' is an escaped quote).
            let mut j = i + 1;
            while j < chars.len() {
                if chars[j] == '\'' {
                    if chars.get(j + 1) == Some(&'\'') {
                        j += 2;
                        continue;
                    }
                    break;
                }
                j += 1;
            }
            let end = (j + 1).min(chars.len());
            out.extend(&chars[i..end]);
            i = end;
            continue;
        }
        let boundary = i == 0 || !(is_ident(chars[i - 1]) || matches!(chars[i - 1], '.' | '"' | '`'));
        let replacement = |quote: Option<char>| -> String {
            match to {
                None => String::new(),
                Some(to) => {
                    let simple = to.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_') && to.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$');
                    match (quote, simple) {
                        (None, true) => format!("{to}."),
                        (quote, _) => {
                            let q = quote.unwrap_or('"');
                            format!("{q}{}{q}.", to.replace(q, &format!("{q}{q}")))
                        }
                    }
                }
            }
        };
        if boundary && (c == '"' || c == '`') {
            let mut j = i + 1;
            let mut name = String::new();
            let mut closed = false;
            while j < chars.len() {
                if chars[j] == c {
                    if chars.get(j + 1) == Some(&c) {
                        name.push(c);
                        j += 2;
                        continue;
                    }
                    closed = true;
                    break;
                }
                name.push(chars[j]);
                j += 1;
            }
            if closed {
                if name == from && chars.get(j + 1) == Some(&'.') && chars.get(j + 2).is_some_and(|next| starts_name(*next)) {
                    out.push_str(&replacement(Some(c)));
                    i = j + 2;
                } else {
                    out.extend(&chars[i..=j]);
                    i = j + 1;
                }
                continue;
            }
        } else if boundary && chars[i..].starts_with(&from_chars) && chars.get(i + from_chars.len()) == Some(&'.') && chars.get(i + from_chars.len() + 1).is_some_and(|next| starts_name(*next)) {
            out.push_str(&replacement(None));
            i += from_chars.len() + 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// The text without `schema.` qualifiers (a definition names its own schema; the other side names another).
fn strip_namespace(text: &str, namespace: Option<&str>) -> String {
    requalify(&text.replace("\r\n", "\n"), namespace, None)
}

fn parse_action(text: Option<&str>) -> FkAction {
    match text.map(|text| text.trim().to_ascii_uppercase()).as_deref() {
        Some("CASCADE") => FkAction::Cascade,
        Some("SET NULL") => FkAction::SetNull,
        Some("SET DEFAULT") => FkAction::SetDefault,
        Some("RESTRICT") => FkAction::Restrict,
        _ => FkAction::NoAction,
    }
}

/// MySQL and MariaDB read an unwritten action as RESTRICT, the same as NO ACTION.
fn comparable_action(flavor: Flavor, action: FkAction) -> FkAction {
    if flavor == Flavor::MySql && action == FkAction::Restrict {
        FkAction::NoAction
    } else {
        action
    }
}

// ---- the typed model ---------------------------------------------------------------------------------

/// The editable view of a column: exactly what the structure editor reads from the catalog (the apply's staleness check
/// compares an `AlterColumn`'s `from` with it).
fn spec(column: &TableColumn) -> ColumnSpec {
    ColumnSpec {
        name: column.name.clone(),
        data_type: column.data_type.clone(),
        nullable: column.nullable,
        default: column.default_expression.clone().filter(|default| !default.is_empty()),
        comment: column.comment.clone().filter(|comment| !comment.is_empty()),
        auto_increment: column.auto_increment == Some(true),
        generated: column.is_generated == Some(true),
        attributes: column.attributes.as_ref().map(|a| ColumnAttributes {
            character_set: a.character_set.clone(),
            collation: a.collation.clone(),
            extra: a.extra.clone(),
            generation_expression: a.generation_expression.clone(),
        }),
    }
}

/// The column as a new table (or an added column) of the target is written: a PostgreSQL serial or identity column becomes
/// `serial` (its default would name the source's sequence), and the comment goes when comments are not compared.
fn create_spec(ctx: &Ctx<'_>, column: &TableColumn) -> ColumnSpec {
    let mut spec = spec(column);
    spec.data_type = ctx.written(&spec.data_type);
    spec.default = spec.default.map(|default| ctx.written(&default));
    if ctx.flavor == Flavor::Postgres && spec.auto_increment && !spec.generated {
        let serial = match ctx.ty(&spec.data_type, Side::Target).as_str() {
            "integer" | "int" | "int4" => Some("serial"),
            "bigint" | "int8" => Some("bigserial"),
            "smallint" | "int2" => Some("smallserial"),
            _ => None,
        };
        if let Some(serial) = serial {
            spec.data_type = serial.into();
        }
        if spec.default.as_deref().is_some_and(|default| default.starts_with("nextval(")) || serial.is_some() {
            spec.default = None;
        }
    }
    if !ctx.opts.column_comments {
        spec.comment = None;
    }
    // MariaDB prints `NULL` for no default: written back it would be an invalid `NOT NULL DEFAULT NULL`.
    if ctx.default(column, Side::Source).is_none() {
        spec.default = None;
    }
    spec
}

/// The primary key as the structure editor reads it (key columns in the order of the key's constraint, then the ones only flagged).
fn pk_of(properties: &TableProperties) -> Option<PrimaryKeyRef> {
    let constraint = properties.keys.iter().flatten().find(|key| key.kind == ConstraintKind::PrimaryKey);
    let names: Vec<&str> = constraint.into_iter().flat_map(|key| key.columns.iter().map(String::as_str)).collect();
    let keyed = names.iter().filter_map(|name| properties.columns.iter().find(|column| column.name == *name));
    let flagged = properties.columns.iter().filter(|column| column.primary_key && !names.contains(&column.name.as_str()));
    let columns: Vec<String> = keyed.chain(flagged).map(|column| column.name.clone()).collect();
    (!columns.is_empty()).then(|| PrimaryKeyRef { name: constraint.map(|key| key.name.clone()), columns })
}

/// A table as the staleness checks of the apply read it.
fn live_of(properties: &TableProperties) -> LiveTable {
    let pk = pk_of(properties);
    let key: Vec<&str> = pk.iter().flat_map(|pk| pk.columns.iter().map(String::as_str)).collect();
    let (keyed, rest): (Vec<&TableColumn>, Vec<&TableColumn>) = {
        let mut keyed: Vec<&TableColumn> = key.iter().filter_map(|name| properties.columns.iter().find(|c| c.name == *name)).collect();
        let rest = properties.columns.iter().filter(|c| !key.contains(&c.name.as_str())).collect();
        keyed.shrink_to_fit();
        (keyed, rest)
    };
    LiveTable {
        columns: keyed.into_iter().chain(rest).map(spec).collect(),
        primary_key: pk,
        indexes: properties.indexes.iter().flatten().map(|index| index.name.clone()).collect(),
        foreign_keys: properties.foreign_keys.iter().flatten().map(|fk| fk.name.clone()).collect(),
    }
}

/// Whether `definition` lists plain columns and nothing else: no DESC, INCLUDE, COLLATE, operator class, NULLS, expression or
/// prefix length (the key part of `(a, b)` is a bare, possibly quoted, identifier).
fn plain_key_list(definition: &str) -> bool {
    let upper = definition.to_ascii_uppercase();
    if [" INCLUDE ", " WITH ", " NULLS ", " TABLESPACE "].iter().any(|word| upper.contains(word)) {
        return false;
    }
    let Some(open) = definition.find('(') else { return true };
    let mut depth = 0;
    let mut part = String::new();
    // The closing character of the quote being read: `"` and `` ` `` close themselves, SQL Server's `[` closes with `]`.
    let mut quote: Option<char> = None;
    let mut chars = definition[open..].chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            // `]]` is a `]` inside a bracketed name.
            (Some(']'), ']') if chars.peek() == Some(&']') => {
                part.push(c);
                part.extend(chars.next());
            }
            (Some(q), c) if c == q => {
                quote = None;
                part.push(c);
            }
            (Some(_), c) => part.push(c),
            (None, '"' | '`' | '[') => {
                quote = Some(if c == '[' { ']' } else { c });
                part.push(c);
            }
            (None, '(') => {
                depth += 1;
                if depth > 1 {
                    return false;
                }
            }
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return key_part_is_plain(&part);
                }
            }
            (None, ',') if depth == 1 => {
                if !key_part_is_plain(&part) {
                    return false;
                }
                part.clear();
            }
            (None, c) if depth >= 1 => part.push(c),
            _ => {}
        }
    }
    true
}

fn key_part_is_plain(part: &str) -> bool {
    let part = part.trim();
    if let Some(quote) = part.chars().next().filter(|c| matches!(c, '"' | '`' | '[')) {
        let close = if quote == '[' { ']' } else { quote };
        return part.len() >= 2 && part.ends_with(close) && !part[1..part.len() - 1].replace(&format!("{close}{close}"), "").contains(close);
    }
    !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// An index a `CreateIndex` can write: a btree over plain columns of the table, without a predicate.
fn is_plain(index: &TableIndex, properties: &TableProperties, ctx: &Ctx<'_>) -> bool {
    // `art` is DuckDB's only index type (its btree). SQL Server describes its btree as `NONCLUSTERED` (what `CREATE INDEX` writes);
    // a `CLUSTERED` one is left out: the copy's primary key is clustered already and a table has one clustered index. Columnstore,
    // XML, spatial and hash indexes stay out too. Other dialects never use these words, so they are read for SQL Server only.
    let method_ok = index.method.as_deref().is_none_or(|method| {
        method.is_empty()
            || method.eq_ignore_ascii_case("btree")
            || method.eq_ignore_ascii_case("art")
            || (ctx.flavor == Flavor::SqlServer && method.eq_ignore_ascii_case("nonclustered"))
    });
    let predicate = index.definition.as_deref().is_some_and(|definition| definition.to_ascii_uppercase().contains(" WHERE "));
    !index.primary
        && method_ok
        && !predicate
        && index.definition.as_deref().is_none_or(plain_key_list)
        && !index.columns.is_empty()
        && index.columns.iter().all(|name| properties.columns.iter().any(|column| ctx.rules.same(&column.name, name)))
}

fn index_signature(index: &TableIndex, plain: bool, ctx: &Ctx<'_>, namespace: Option<&str>) -> String {
    if plain {
        format!("{}|{}", if index.unique { "u" } else { "n" }, index.columns.iter().map(|c| ctx.fold(c).into_owned()).collect::<Vec<_>>().join(","))
    } else {
        let definition = index.definition.as_deref().map(|d| strip_namespace(d, namespace)).unwrap_or_default();
        format!("x|{}|{}|{}", index.unique, index.method.as_deref().unwrap_or(""), collapse(&definition.to_ascii_lowercase()))
    }
}

/// `(inside, schema, table)` of a foreign key's referenced table: `inside` when it is in the namespace of the side it was read from
/// (the namespace is stripped as a whole, so a table name with a dot in it stays whole).
fn split_reference<'a>(reference: &'a str, namespace: Option<&str>) -> (bool, Option<&'a str>, &'a str) {
    if let Some(table) = namespace.filter(|namespace| !namespace.is_empty()).and_then(|namespace| reference.strip_prefix(namespace)).and_then(|rest| rest.strip_prefix('.')) {
        return (true, None, table);
    }
    match reference.split_once('.') {
        // `.table`: a table of the schema with no name.
        Some((schema, table)) => (false, Some(schema).filter(|schema| !schema.is_empty()), table),
        None => (true, None, reference),
    }
}

fn fk_signature(fk: &TableForeignKey, ctx: &Ctx<'_>, namespace: Option<&str>) -> String {
    let (inside, schema, table) = split_reference(&fk.referenced_table, namespace);
    format!(
        "{}>{}{}{}({})|{:?}|{:?}",
        fk.columns.iter().map(|c| ctx.fold(c).into_owned()).collect::<Vec<_>>().join(","),
        if inside { "" } else { "other:" },
        schema.map(|schema| format!("{schema}.")).unwrap_or_default(),
        table,
        fk.referenced_columns.iter().map(|c| ctx.fold(c).into_owned()).collect::<Vec<_>>().join(","),
        comparable_action(ctx.flavor, parse_action(fk.on_update.as_deref())),
        comparable_action(ctx.flavor, parse_action(fk.on_delete.as_deref())),
    )
}

fn fk_spec(fk: &TableForeignKey, ctx: &Ctx<'_>, from_namespace: Option<&str>, inside_schema: Option<&str>) -> ForeignKeySpec {
    let (inside, schema, table) = split_reference(&fk.referenced_table, from_namespace);
    let action = |text: &Option<String>| Some(comparable_action(ctx.flavor, parse_action(text.as_deref()))).filter(|action| *action != FkAction::NoAction);
    ForeignKeySpec {
        name: fk.name.clone(),
        columns: fk.columns.clone(),
        ref_table: TableId { schema: if inside { inside_schema.map(str::to_owned) } else { schema.map(str::to_owned) }, name: table.to_owned() },
        ref_columns: fk.referenced_columns.clone(),
        on_delete: action(&fk.on_delete),
        on_update: action(&fk.on_update),
    }
}

fn constraint_text(definition: Option<&str>, namespace: Option<&str>) -> String {
    collapse(&strip_namespace(definition.unwrap_or(""), namespace).to_ascii_lowercase())
}

// ---- the changes that make a table -------------------------------------------------------------------

/// What creates `properties` as `table`: the table, its plain indexes and its foreign keys; what cannot be written comes back as notes.
fn create_changes(ctx: &Ctx<'_>, table: &TableId, properties: &TableProperties, inside_schema: Option<&str>, sort_columns: bool) -> (Vec<Change>, Vec<String>) {
    let mut notes = Vec::new();
    let mut columns: Vec<&TableColumn> = properties.columns.iter().collect();
    if sort_columns {
        columns.sort_by_key(|column| ctx.fold(&column.name).into_owned());
    }
    let skipped: HashSet<&str> = columns.iter().filter(|column| column.is_generated == Some(true)).map(|column| column.name.as_str()).collect();
    for name in &skipped {
        notes.push(format!("Generated column {table}.{name} is not created: write it by hand."));
    }
    let pk = if ctx.opts.primary_keys { pk_of(properties).map(|pk| pk.columns).unwrap_or_default() } else { Vec::new() };
    let mut changes = vec![Change::CreateTable {
        table: table.clone(),
        columns: columns.iter().filter(|column| !skipped.contains(column.name.as_str())).map(|column| create_spec(ctx, column)).collect(),
        primary_key: pk.into_iter().filter(|name| !skipped.contains(name.as_str())).collect(),
        comment: None,
    }];
    if ctx.opts.indexes {
        for index in properties.indexes.iter().flatten().filter(|index| !index.primary) {
            if is_plain(index, properties, ctx) {
                changes.push(Change::CreateIndex { table: table.clone(), index: IndexSpec { name: index.name.clone(), columns: index.columns.clone(), unique: index.unique } });
            } else {
                notes.push(format!("Index {} on {table} is not a plain index: create it by hand.", index.name));
            }
        }
    }
    if ctx.opts.foreign_keys {
        for fk in properties.foreign_keys.iter().flatten() {
            changes.push(Change::AddForeignKey { table: table.clone(), foreign_key: fk_spec(fk, ctx, ctx.source_ns, inside_schema) });
        }
    }
    (changes, notes)
}

/// The changes that make a copy of `properties` (a table read from `namespace`) as `table` in the same namespace: the table, its
/// plain indexes and its foreign keys, written the way a compare writes a table the target lacks, and a note for everything it cannot
/// write (a generated column, an index that is not a plain btree, ...). Names of indexes and foreign keys are the source's.
pub fn copy_table_changes(dialect: &dyn DdlDialect, properties: &TableProperties, namespace: Option<&str>, table: &TableId) -> (Vec<Change>, Vec<String>) {
    let opts = CompareOptions::default();
    let ctx = Ctx { flavor: dialect.flavor(), rules: dialect.name_rules(), opts: &opts, source_ns: namespace, target_ns: namespace };
    create_changes(&ctx, table, properties, table.schema.as_deref(), false)
}

// ---- diffing a table -----------------------------------------------------------------------------------

#[derive(Default)]
struct TableResult {
    items: Vec<ItemDiff>,
    changes: Vec<Change>,
    notes: Vec<String>,
    risky: bool,
}

fn item(kind: ItemKind, status: ItemStatus, name: &str, detail: impl Into<String>) -> ItemDiff {
    ItemDiff { kind, status, name: name.to_owned(), detail: detail.into() }
}

fn index_by_name<'a, T>(ctx: &Ctx<'_>, items: impl Iterator<Item = (&'a str, T)>) -> HashMap<Cow<'a, str>, T> {
    items.map(|(name, value)| (ctx.fold(name), value)).collect()
}

fn table_diff(ctx: &Ctx<'_>, table: &TableId, source: &TableProperties, target: &TableProperties) -> TableResult {
    let mut out = TableResult::default();
    columns_diff(ctx, table, source, target, &mut out);
    if ctx.opts.primary_keys {
        let (s, t) = (pk_of(source), pk_of(target));
        let same = |a: &PrimaryKeyRef, b: &PrimaryKeyRef| a.columns.len() == b.columns.len() && a.columns.iter().zip(&b.columns).all(|(a, b)| ctx.rules.same(a, b));
        let differs = match (&s, &t) {
            (None, None) => false,
            (Some(s), Some(t)) => !same(s, t),
            _ => true,
        };
        if differs {
            let text = |pk: &Option<PrimaryKeyRef>| pk.as_ref().map_or(t!("schema_compare.d_none").into_owned(), |pk| format!("({})", pk.columns.join(", ")));
            let status = match (&s, &t) {
                (Some(_), None) => ItemStatus::Added,
                (None, Some(_)) => ItemStatus::Removed,
                _ => ItemStatus::Changed,
            };
            out.items.push(item(ItemKind::PrimaryKey, status, &t!("schema_compare.item_primary_key"), format!("{} \u{2192} {}", text(&t), text(&s))));
            out.changes.push(Change::SetPrimaryKey { table: table.clone(), columns: s.map(|pk| pk.columns).unwrap_or_default(), previous: t });
        }
    }
    if ctx.opts.indexes {
        indexes_diff(ctx, table, source, target, &mut out);
    }
    if ctx.opts.foreign_keys {
        foreign_keys_diff(ctx, table, source, target, &mut out);
    }
    constraints_diff(ctx, table, source, target, &mut out);
    out
}

/// What differs between two columns of the same name: the words, and whether an `AlterColumn` can fix it.
struct ColumnDiff {
    parts: Vec<String>,
    alterable: bool,
    notes: Vec<&'static str>,
    /// The change narrows the column (see [`ObjectDiff::risky`]).
    risky: bool,
    /// The source's `(ON UPDATE, invisible)` when it differs from the target's.
    extra: Option<(Option<String>, bool)>,
}

fn column_diff(ctx: &Ctx<'_>, source: &TableColumn, target: &TableColumn) -> ColumnDiff {
    let mut parts = Vec::new();
    let (s_type, t_type) = (ctx.ty(&source.data_type, Side::Source), ctx.ty(&target.data_type, Side::Target));
    let mut risky = false;
    if s_type != t_type {
        risky |= !super::classify::widens(ctx.flavor, &requalify(&target.data_type, ctx.target_ns, None), &requalify(&source.data_type, ctx.source_ns, None));
        parts.push(t!("schema_compare.d_type", from = target.data_type, to = source.data_type).into_owned());
    }
    if source.nullable != target.nullable {
        risky |= target.nullable && !source.nullable;
        parts.push(format!("{} \u{2192} {}", if target.nullable { "NULL" } else { "NOT NULL" }, if source.nullable { "NULL" } else { "NOT NULL" }));
    }
    let (s_auto, t_auto) = (source.auto_increment == Some(true), target.auto_increment == Some(true));
    let (s_gen, t_gen) = (source.is_generated == Some(true), target.is_generated == Some(true));
    // Two serial or identity columns are the same whatever their sequences are called.
    if !s_auto && !t_auto && !s_gen && !t_gen && ctx.default(source, Side::Source) != ctx.default(target, Side::Target) {
        let text = |column: &TableColumn| column.default_expression.clone().filter(|d| !d.is_empty()).unwrap_or_else(|| t!("schema_compare.d_none").into_owned());
        parts.push(t!("schema_compare.d_default", from = text(target), to = text(source)).into_owned());
    }
    if ctx.opts.column_comments && source.comment.as_deref().unwrap_or("") != target.comment.as_deref().unwrap_or("") {
        parts.push(t!("schema_compare.d_comment").into_owned());
    }
    // MySQL and MariaDB: what `EXTRA` says beyond auto-increment and generation (ON UPDATE, INVISIBLE).
    let extra = (ctx.flavor == Flavor::MySql).then(|| source.attributes.as_ref().zip(target.attributes.as_ref())).flatten().and_then(|(s, t)| {
        let (s, t) = (extra_features(&s.extra), extra_features(&t.extra));
        (s != t).then_some((s, t))
    });
    if let Some(((s_update, s_invisible), (t_update, t_invisible))) = &extra {
        if s_update != t_update {
            parts.push(
                t!(
                    "schema_compare.d_on_update",
                    from = t_update.as_deref().unwrap_or(tstatic!("schema_compare.d_none")),
                    to = s_update.as_deref().unwrap_or(tstatic!("schema_compare.d_none"))
                )
                .into_owned(),
            );
        }
        if s_invisible != t_invisible {
            let word = |invisible: bool| if invisible { tstatic!("schema_compare.d_invisible") } else { tstatic!("schema_compare.d_visible") };
            parts.push(format!("{} \u{2192} {}", word(*t_invisible), word(*s_invisible)));
        }
    }
    let alterable = !parts.is_empty();
    let mut notes = Vec::new();
    if s_auto != t_auto {
        let word = |on: bool| if on { tstatic!("schema_compare.d_on") } else { tstatic!("schema_compare.d_off") };
        parts.push(t!("schema_compare.d_auto_increment", from = word(t_auto), to = word(s_auto)).into_owned());
        notes.push("auto-increment");
    }
    if s_gen != t_gen || (s_gen && norm_expression(source) != norm_expression(target)) {
        parts.push(t!("schema_compare.d_generated").into_owned());
        notes.push("generated");
    }
    ColumnDiff { parts, alterable, notes, risky, extra: extra.map(|(s, _)| s) }
}

/// What `EXTRA` says that a column restatement writes besides auto-increment and generation: `(ON UPDATE function, invisible)`.
fn extra_features(extra: &str) -> (Option<String>, bool) {
    let tokens: Vec<String> = extra.to_ascii_lowercase().split_whitespace().map(str::to_owned).collect();
    let mut on_update = None;
    for at in 0..tokens.len() {
        if tokens[at] == "on" && tokens.get(at + 1).map(String::as_str) == Some("update") {
            on_update = tokens.get(at + 2).map(|function| {
                let digits = function.strip_prefix("current_timestamp").map(|rest| rest.trim_start_matches('(').trim_end_matches(')').to_owned());
                match digits {
                    Some(digits) if digits.is_empty() => "CURRENT_TIMESTAMP".to_owned(),
                    Some(digits) if digits.chars().all(|c| c.is_ascii_digit()) => format!("CURRENT_TIMESTAMP({digits})"),
                    _ => function.to_ascii_uppercase(),
                }
            });
        }
    }
    (on_update, tokens.iter().any(|token| token == "invisible"))
}

/// `extra` with its ON UPDATE and INVISIBLE replaced by the given ones.
fn merge_extra(extra: &str, (on_update, invisible): &(Option<String>, bool)) -> String {
    let tokens: Vec<&str> = extra.split_whitespace().collect();
    let mut kept = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        let lower = tokens[at].to_ascii_lowercase();
        if lower == "on" && tokens.get(at + 1).is_some_and(|next| next.eq_ignore_ascii_case("update")) {
            at += 3;
        } else if lower == "invisible" {
            at += 1;
        } else {
            kept.push(tokens[at].to_owned());
            at += 1;
        }
    }
    if let Some(function) = on_update {
        kept.push(format!("on update {function}"));
    }
    if *invisible {
        kept.push("INVISIBLE".to_owned());
    }
    kept.join(" ")
}

fn columns_diff(ctx: &Ctx<'_>, table: &TableId, source: &TableProperties, target: &TableProperties, out: &mut TableResult) {
    let targets = index_by_name(ctx, target.columns.iter().map(|column| (column.name.as_str(), column)));
    let sources = index_by_name(ctx, source.columns.iter().map(|column| (column.name.as_str(), column)));
    for column in &source.columns {
        match targets.get(&ctx.fold(&column.name)) {
            None => {
                out.items.push(item(ItemKind::Column, ItemStatus::Added, &column.name, column.data_type.clone()));
                if column.is_generated == Some(true) {
                    out.notes.push(format!("Generated column {table}.{} is not added: write it by hand.", column.name));
                } else {
                    out.changes.push(Change::AddColumn { table: table.clone(), column: create_spec(ctx, column) });
                }
            }
            Some(live) => {
                let diff = column_diff(ctx, column, live);
                if diff.parts.is_empty() {
                    continue;
                }
                out.risky |= diff.risky;
                out.items.push(item(ItemKind::Column, ItemStatus::Changed, &live.name, if diff.risky { t!("schema_compare.d_may_lose", parts = diff.parts.join("; ")).into_owned() } else { diff.parts.join("; ") }));
                for what in &diff.notes {
                    out.notes.push(format!("Column {table}.{}: the {what} differs and cannot be changed by this script: change it by hand.", live.name));
                }
                if diff.alterable {
                    let from = spec(live);
                    let wanted = spec(column);
                    let default_changed = column.auto_increment != Some(true)
                        && live.auto_increment != Some(true)
                        && column.is_generated != Some(true)
                        && live.is_generated != Some(true)
                        && ctx.default(column, Side::Source) != ctx.default(live, Side::Target);
                    let attributes = match (&diff.extra, &from.attributes) {
                        (Some(features), Some(attributes)) => Some(ColumnAttributes { extra: merge_extra(&attributes.extra, features), ..attributes.clone() }),
                        _ => from.attributes.clone(),
                    };
                    let to = ColumnSpec {
                        name: live.name.clone(),
                        data_type: ctx.written(&wanted.data_type),
                        nullable: wanted.nullable,
                        default: if ctx.default(live, Side::Target).is_none() && !default_changed {
                            None
                        } else if default_changed {
                            wanted.default.map(|default| ctx.written(&default)).filter(|_| ctx.default(column, Side::Source).is_some())
                        } else {
                            from.default.clone()
                        },
                        comment: if ctx.opts.column_comments { wanted.comment } else { from.comment.clone() },
                        auto_increment: from.auto_increment,
                        generated: from.generated,
                        attributes,
                    };
                    out.changes.push(Change::AlterColumn { table: table.clone(), from, to });
                }
            }
        }
    }
    for column in &target.columns {
        if sources.contains_key(&ctx.fold(&column.name)) {
            continue;
        }
        out.items.push(item(ItemKind::Column, ItemStatus::Removed, &column.name, column.data_type.clone()));
        if ctx.opts.drop_target_only {
            out.changes.push(Change::DropColumn { table: table.clone(), column: column.name.clone() });
        } else {
            out.notes.push(format!("Column {table}.{} exists only in the target and is kept (dropping objects only in the target is off).", column.name));
        }
    }
    if !ctx.opts.ignore_column_order {
        let order = |properties: &TableProperties, other: &HashMap<Cow<'_, str>, &TableColumn>| -> Vec<String> {
            properties.columns.iter().filter(|c| other.contains_key(&ctx.fold(&c.name))).map(|c| ctx.fold(&c.name).into_owned()).collect()
        };
        if order(source, &targets) != order(target, &sources) {
            out.items.push(item(ItemKind::ColumnOrder, ItemStatus::Changed, &t!("schema_compare.item_column_order"), t!("schema_compare.d_order").into_owned()));
            out.notes.push(format!("The columns of {table} are in another order: the script cannot reorder columns."));
        }
    }
}

fn indexes_diff(ctx: &Ctx<'_>, table: &TableId, source: &TableProperties, target: &TableProperties, out: &mut TableResult) {
    let backing: HashSet<&str> = target.keys.iter().flatten().filter(|key| key.kind == ConstraintKind::Unique).map(|key| key.name.as_str()).collect();
    let s_indexes: Vec<&TableIndex> = source.indexes.iter().flatten().filter(|index| !index.primary).collect();
    let t_indexes: Vec<&TableIndex> = target.indexes.iter().flatten().filter(|index| !index.primary).collect();
    let targets = index_by_name(ctx, t_indexes.iter().map(|index| (index.name.as_str(), *index)));
    let sources = index_by_name(ctx, s_indexes.iter().map(|index| (index.name.as_str(), *index)));
    for index in &s_indexes {
        let s_plain = is_plain(index, source, ctx);
        match targets.get(&ctx.fold(&index.name)) {
            None => {
                out.items.push(item(ItemKind::Index, ItemStatus::Added, &index.name, format!("({})", index.columns.join(", "))));
                if s_plain {
                    out.changes.push(Change::CreateIndex { table: table.clone(), index: IndexSpec { name: index.name.clone(), columns: index.columns.clone(), unique: index.unique } });
                } else {
                    out.notes.push(format!("Index {} on {table} is not a plain index: create it by hand.", index.name));
                }
            }
            Some(live) => {
                let t_plain = is_plain(live, target, ctx);
                if index_signature(index, s_plain, ctx, ctx.source_ns) == index_signature(live, t_plain, ctx, ctx.target_ns) {
                    continue;
                }
                out.items.push(item(
                    ItemKind::Index,
                    ItemStatus::Changed,
                    &live.name,
                    format!("{}({}) \u{2192} {}({})", if live.unique { "unique " } else { "" }, live.columns.join(", "), if index.unique { "unique " } else { "" }, index.columns.join(", ")),
                ));
                if s_plain && t_plain && !backing.contains(live.name.as_str()) {
                    out.changes.push(Change::DropIndex { table: table.clone(), name: live.name.clone() });
                    out.changes.push(Change::CreateIndex { table: table.clone(), index: IndexSpec { name: index.name.clone(), columns: index.columns.clone(), unique: index.unique } });
                } else {
                    out.notes.push(format!("Index {} on {table} differs and cannot be rebuilt by this script: change it by hand.", live.name));
                }
            }
        }
    }
    for index in &t_indexes {
        if sources.contains_key(&ctx.fold(&index.name)) {
            continue;
        }
        out.items.push(item(ItemKind::Index, ItemStatus::Removed, &index.name, format!("({})", index.columns.join(", "))));
        if backing.contains(index.name.as_str()) {
            out.notes.push(format!("Index {} on {table} backs a unique constraint: drop the constraint by hand.", index.name));
        } else {
            out.changes.push(Change::DropIndex { table: table.clone(), name: index.name.clone() });
        }
    }
}

fn foreign_keys_diff(ctx: &Ctx<'_>, table: &TableId, source: &TableProperties, target: &TableProperties, out: &mut TableResult) {
    let s_fks: Vec<&TableForeignKey> = source.foreign_keys.iter().flatten().collect();
    let t_fks: Vec<&TableForeignKey> = target.foreign_keys.iter().flatten().collect();
    let targets = index_by_name(ctx, t_fks.iter().map(|fk| (fk.name.as_str(), *fk)));
    let sources = index_by_name(ctx, s_fks.iter().map(|fk| (fk.name.as_str(), *fk)));
    let describe = |fk: &TableForeignKey| format!("({}) \u{2192} {}({})", fk.columns.join(", "), crate::sql_table::shown_reference(&fk.referenced_table), fk.referenced_columns.join(", "));
    for fk in &s_fks {
        let add = Change::AddForeignKey { table: table.clone(), foreign_key: fk_spec(fk, ctx, ctx.source_ns, ctx.target_ns) };
        match targets.get(&ctx.fold(&fk.name)) {
            None => {
                out.items.push(item(ItemKind::ForeignKey, ItemStatus::Added, &fk.name, describe(fk)));
                out.changes.push(add);
            }
            Some(live) => {
                if fk_signature(fk, ctx, ctx.source_ns) == fk_signature(live, ctx, ctx.target_ns) {
                    continue;
                }
                out.items.push(item(ItemKind::ForeignKey, ItemStatus::Changed, &live.name, format!("{} \u{2192} {}", describe(live), describe(fk))));
                out.changes.push(Change::DropForeignKey { table: table.clone(), name: live.name.clone() });
                out.changes.push(add);
            }
        }
    }
    for fk in &t_fks {
        if !sources.contains_key(&ctx.fold(&fk.name)) {
            out.items.push(item(ItemKind::ForeignKey, ItemStatus::Removed, &fk.name, describe(fk)));
            out.changes.push(Change::DropForeignKey { table: table.clone(), name: fk.name.clone() });
        }
    }
}

/// Check and exclusion constraints are compared and reported; the script does not write them.
fn constraints_diff(ctx: &Ctx<'_>, table: &TableId, source: &TableProperties, target: &TableProperties, out: &mut TableResult) {
    let own = |properties: &'_ TableProperties| -> Vec<(String, String)> {
        properties
            .keys
            .iter()
            .flatten()
            .filter(|key| matches!(key.kind, ConstraintKind::Check | ConstraintKind::Exclusion))
            .filter(|key| !key.name.is_empty() && !key.definition.as_deref().unwrap_or("").to_ascii_uppercase().starts_with("NOT NULL"))
            .map(|key| (key.name.clone(), key.definition.clone().unwrap_or_default()))
            .collect()
    };
    let (s, t) = (own(source), own(target));
    let targets = index_by_name(ctx, t.iter().map(|(name, definition)| (name.as_str(), definition)));
    let sources = index_by_name(ctx, s.iter().map(|(name, definition)| (name.as_str(), definition)));
    for (name, definition) in &s {
        match targets.get(&ctx.fold(name)) {
            None => {
                out.items.push(item(ItemKind::Constraint, ItemStatus::Added, name, definition.clone()));
                out.notes.push(format!("Constraint {name} of {table} exists only in the source: add it by hand."));
            }
            Some(live) if constraint_text(Some(live), ctx.target_ns) != constraint_text(Some(definition), ctx.source_ns) => {
                out.items.push(item(ItemKind::Constraint, ItemStatus::Changed, name, format!("{live} \u{2192} {definition}")));
                out.notes.push(format!("Constraint {name} of {table} differs: change it by hand."));
            }
            Some(_) => {}
        }
    }
    for (name, definition) in &t {
        if !sources.contains_key(&ctx.fold(name)) {
            out.items.push(item(ItemKind::Constraint, ItemStatus::Removed, name, definition.clone()));
            out.notes.push(format!("Constraint {name} of {table} exists only in the target: drop it by hand."));
        }
    }
}

// ---- the whole schema ----------------------------------------------------------------------------------

fn view_text(object: &SnapObject, namespace: Option<&str>) -> String {
    strip_namespace(object.properties.as_ref().and_then(|p| p.ddl.as_deref()).unwrap_or(""), namespace)
}

/// The objects that differ between `source` and `target`, and what turns the target into the source.
pub fn diff(source: &SchemaSnapshot, target: &SchemaSnapshot, dialect: &dyn DdlDialect, opts: &CompareOptions) -> SchemaDiff {
    let rules = if opts.ignore_case { NameRules::IGNORE_CASE } else { dialect.name_rules() };
    let ctx = Ctx { flavor: dialect.flavor(), rules, opts, source_ns: source.qualifier.as_deref(), target_ns: target.qualifier.as_deref() };
    let wanted = |object: &SnapObject| if object.view { opts.views } else { opts.tables };
    let targets: HashMap<Cow<'_, str>, &str> =
        target.objects.iter().filter(|(_, object)| wanted(object)).map(|(name, _)| (ctx.fold(name), name.as_str())).collect();
    let empty = TableProperties::default();
    let mut matched: HashSet<&str> = HashSet::new();
    let mut objects = Vec::new();
    let id = |name: &str| TableId { schema: target.qualifier.clone(), name: name.to_owned() };
    for (name, s) in source.objects.iter().filter(|(_, object)| wanted(object)) {
        let Some(target_name) = targets.get(&ctx.fold(name)).copied() else {
            let (changes, notes) = match (&s.properties, s.view) {
                (Some(properties), false) => create_changes(&ctx, &id(name), properties, target.qualifier.as_deref(), false),
                _ => (Vec::new(), Vec::new()),
            };
            objects.push(ObjectDiff { name: name.clone(), view: s.view, status: Status::OnlySource, target_name: None, items: Vec::new(), changes, notes, risky: false });
            continue;
        };
        matched.insert(target_name);
        let t = &target.objects[target_name];
        let mut result = TableResult::default();
        if s.view != t.view {
            result.items.push(item(ItemKind::Definition, ItemStatus::Changed, name, if s.view { t!("schema_compare.d_view_vs_table").into_owned() } else { t!("schema_compare.d_table_vs_view").into_owned() }));
            result.notes.push(format!("{name} is a {} in the source and a {} in the target: replace it by hand.", if s.view { "view" } else { "table" }, if t.view { "view" } else { "table" }));
        } else if s.view {
            let (a, b) = (view_text(s, ctx.source_ns), view_text(t, ctx.target_ns));
            if collapse(&a) != collapse(&b) {
                result.items.push(item(ItemKind::Definition, ItemStatus::Changed, name, t!("schema_compare.d_definition").into_owned()));
                result.notes.push(format!("View {name} differs: review it by hand."));
            }
        } else {
            result = table_diff(&ctx, &id(target_name), s.properties.as_ref().unwrap_or(&empty), t.properties.as_ref().unwrap_or(&empty));
        }
        let status = if result.items.is_empty() { Status::Identical } else { Status::Different };
        objects.push(ObjectDiff { name: name.clone(), view: s.view, status, target_name: Some(target_name.to_owned()), items: result.items, changes: result.changes, notes: result.notes, risky: result.risky });
    }
    for (name, t) in target.objects.iter().filter(|(name, object)| wanted(object) && !matched.contains(name.as_str())) {
        let changes = match opts.drop_target_only {
            true if t.view => vec![Change::DropView { table: id(name), materialized: false, cascade: false }],
            true => vec![Change::DropTable { table: id(name), cascade: false }],
            false => Vec::new(),
        };
        objects.push(ObjectDiff { name: name.clone(), view: t.view, status: Status::OnlyTarget, target_name: Some(name.clone()), items: Vec::new(), changes, notes: Vec::new(), risky: false });
    }
    objects.sort_by(|a, b| (a.status, a.view, &a.name).cmp(&(b.status, b.view, &b.name)));
    SchemaDiff { objects }
}

/// The DDL of one object written by the typed model, without any schema name: both sides of a compare go through this, so
/// what differs is what the compare found. A view is the server's own text without its schema qualifiers.
pub fn ddl_text(object: &SnapObject, name: &str, namespace: Option<&str>, dialect: &dyn DdlDialect, opts: &CompareOptions) -> String {
    if object.view {
        return view_text(object, namespace);
    }
    let Some(properties) = &object.properties else { return String::new() };
    let ctx = Ctx { flavor: dialect.flavor(), rules: if opts.ignore_case { NameRules::IGNORE_CASE } else { dialect.name_rules() }, opts, source_ns: namespace, target_ns: None };
    let (changes, _) = create_changes(&ctx, &TableId { schema: None, name: name.to_owned() }, properties, None, opts.ignore_column_order);
    let planned = plan_against(dialect, &changes, &LiveSchema::new(false));
    let mut text = String::new();
    for entry in &planned.entries {
        match &entry.statements {
            Ok(statements) => statements.iter().for_each(|statement| {
                text.push_str(statement);
                text.push_str(";\n");
            }),
            Err(error) => text.push_str(&format!("-- cannot be written: {}\n", one_line(&error.to_string()))),
        }
    }
    text
}

/// Text for a `--` comment line: whitespace folded and every control character (a newline, a lone carriage return, an escape) a
/// space, so a name or a definition can never end the comment and start a statement.
pub fn one_line(text: &str) -> String {
    collapse(&text.chars().map(|c| if c.is_control() || c == '\u{2028}' || c == '\u{2029}' { ' ' } else { c }).collect::<String>())
}

/// A line of a definition written as a comment: split at every line break (`\r` alone included), controls made spaces.
fn comment_lines(text: &str) -> Vec<String> {
    text.split(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'])
        .map(|line| format!("-- {}", line.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>()))
        .collect()
}

/// Names that differ only in case but would be one name for the comparison: the compare cannot tell which is which, so it stops.
pub fn check_names(source: &SchemaSnapshot, target: &SchemaSnapshot, dialect: &dyn DdlDialect, opts: &CompareOptions) -> Result<(), String> {
    let rules = if opts.ignore_case { NameRules::IGNORE_CASE } else { dialect.name_rules() };
    if !rules.ignore_case {
        return Ok(());
    }
    for (side, snapshot) in [("source", source), ("target", target)] {
        let mut seen: HashMap<String, &str> = HashMap::new();
        for name in snapshot.objects.keys() {
            if let Some(other) = seen.insert(name.to_ascii_lowercase(), name) {
                return Err(format!(
                    "The {side} has two objects whose names differ only in case ({other:?} and {name:?}); they cannot be told apart here. Turn off \"ignore case\" if the server keeps them apart."
                ));
            }
        }
    }
    Ok(())
}

// ---- the script ----------------------------------------------------------------------------------------

/// The checked objects' changes, planned for the target.
pub struct Assembly {
    /// In the order of the objects.
    pub changes: Vec<Change>,
    pub notes: Vec<String>,
    /// Views that differ or are missing, with the source's definition: written as comments.
    pub views: Vec<(String, String)>,
    pub planned: Planned,
}

/// Plans the changes of the objects `included` (a flag per object of `diff`) against the target's catalog.
pub fn assemble(diff: &SchemaDiff, included: &[bool], source: &SchemaSnapshot, target: &SchemaSnapshot, dialect: &dyn DdlDialect) -> Assembly {
    let mut changes = Vec::new();
    let mut notes = Vec::new();
    let mut views = Vec::new();
    for (_, object) in diff.objects.iter().enumerate().filter(|(index, _)| included.get(*index).copied().unwrap_or(false)) {
        changes.extend(object.changes.iter().cloned());
        notes.extend(object.notes.iter().cloned());
        if object.view && matches!(object.status, Status::OnlySource | Status::Different) {
            if let Some(view) = source.objects.get(&object.name) {
                views.push((object.name.clone(), view_text(view, source.qualifier.as_deref())));
            }
        }
    }
    let touched: HashSet<&str> = changes.iter().filter(|change| !matches!(change, Change::CreateTable { .. })).filter_map(|change| change.table()).map(|table| table.name.as_str()).collect();
    let mut live = LiveSchema::new(false);
    for name in touched {
        if let Some(properties) = target.objects.get(name).and_then(|object| object.properties.as_ref()) {
            live.present(TableId { schema: target.qualifier.clone(), name: name.to_owned() }, live_of(properties));
        }
    }
    let planned = plan_against(dialect, &changes, &live);
    Assembly { changes, notes, views, planned }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script {
    pub text: String,
    pub statements: usize,
    pub not_generated: usize,
    pub destructive: usize,
}

impl Assembly {
    /// The changes that became SQL (what Execute hands to the review: it plans them again for the server's real `sql_mode`).
    pub fn executable_changes(&self) -> Vec<Change> {
        // A table whose creation could not be written takes its indexes, foreign keys and the keys that point at it with it.
        let refused: HashSet<&TableId> =
            self.planned.entries.iter().filter(|entry| entry.statements.is_err()).filter_map(|entry| match &self.changes[entry.change] {
                Change::CreateTable { table, .. } => Some(table),
                _ => None,
            }).collect();
        self.planned
            .entries
            .iter()
            .filter(|entry| entry.statements.is_ok())
            .map(|entry| &self.changes[entry.change])
            .filter(|change| match change {
                Change::AddForeignKey { table, foreign_key } => !refused.contains(table) && !refused.contains(&foreign_key.ref_table),
                other => other.table().is_none_or(|table| !refused.contains(table)),
            })
            .cloned()
            .collect()
    }

    pub fn script(&self, dialect: &dyn DdlDialect, changes_label: (&str, &str)) -> Script {
        let mut lines = vec![
            "-- tablex schema compare: makes the target like the source".to_owned(),
            format!("-- Source: {}", one_line(changes_label.0)),
            format!("-- Target: {}", one_line(changes_label.1)),
        ];
        let destructive: Vec<String> =
            warnings(dialect, &self.changes).into_iter().filter(|warning| warning.severity == Severity::Destructive).map(|warning| warning.message).collect();
        if !destructive.is_empty() {
            lines.push("-- Destructive changes:".to_owned());
            lines.extend(destructive.iter().map(|message| format!("--   {}", one_line(message))));
        }
        let mut not_generated = 0;
        let mut body = Vec::new();
        let mut statements = 0;
        for entry in &self.planned.entries {
            match &entry.statements {
                Ok(list) => {
                    statements += list.len();
                    body.extend(list.iter().map(|statement| format!("{statement};")));
                }
                Err(error) => {
                    not_generated += 1;
                    body.push(format!("-- NOT GENERATED: {}: {}", one_line(&self.changes[entry.change].title()), one_line(&error_text(error))));
                }
            }
        }
        for note in &self.notes {
            not_generated += 1;
            body.push(format!("-- NOT GENERATED: {}", one_line(note)));
        }
        for (name, text) in &self.views {
            not_generated += 1;
            body.push(format!("-- NOT GENERATED: view {} (review manually). The source's definition:", one_line(name)));
            body.extend(comment_lines(text));
        }
        lines.push(String::new());
        let wrap = dialect.transactional() && statements > 0;
        if wrap {
            lines.push(format!("{};", dialect.begin_sql()));
        }
        lines.extend(body);
        if wrap {
            lines.push("COMMIT;".to_owned());
        }
        let mut text = lines.join("\n");
        text.push('\n');
        Script { text, statements, not_generated, destructive: destructive.len() }
    }
}

fn error_text(error: &DdlError) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests;
