//! `dbengine_describe_object`: a table or view (`TableProperties`), or the source of a sequence.
//!
//! Columns, keys (with their directions), check constraints, foreign keys, indexes (their `STORING`
//! columns in the definition) and, for an interleaved table, its parent and `ON DELETE` as a
//! constraint named `INTERLEAVE`. The DDL text is the statements of `GET …/ddl` that create or alter
//! the object and create its indexes.

use crate::api::{ApiError, Area, SHORT};
use crate::catalog::{self, text, yes};
use crate::dialect::{lexable, Dialect};
use crate::Connection;
use engine_driver_kit::api::sql::{
    codes, ConstraintKind, SchemaObjectKind, SchemaObjectRef, SchemaObjectSource, SqlObjectRef, TableConstraint,
    TableForeignKey, TableIndex, TableProperties,
};
use engine_driver_kit::sql::{tokens, SqlTokenKind};
use engine_driver_kit::BackendError;
use serde_json::Value;
use std::time::Instant;

/// The object a DDL statement makes or changes.
#[derive(Debug, PartialEq, Eq)]
struct Subject {
    /// `TABLE`, `VIEW`, `INDEX`, `SEQUENCE` ...
    what: String,
    /// The table of an index, else the object: schema (empty when the text names none) and name.
    on: (String, String),
    index: Option<String>,
}

/// Reads the head of `statement`: `CREATE .. TABLE|VIEW|SEQUENCE name`, `CREATE .. INDEX name ON
/// table`, `ALTER TABLE name`.
fn subject(statement: &str, dialect: Dialect) -> Option<Subject> {
    let masked = lexable(statement, dialect).ok()?;
    let mut scan = tokens(&masked, &dialect.lex()).tokens.into_iter().peekable();
    let word = |token: &engine_driver_kit::sql::SqlToken| statement[token.range.clone()].to_ascii_uppercase();
    let verb = word(&scan.next()?);
    if verb != "CREATE" && verb != "ALTER" {
        return None;
    }
    let what = loop {
        let token = scan.next()?;
        let next = word(&token);
        if ["TABLE", "VIEW", "INDEX", "SEQUENCE"].contains(&next.as_str()) {
            break next;
        }
        // `OR REPLACE`, `UNIQUE`, `NULL_FILTERED`, `SEARCH`, `VECTOR`; anything longer is something else.
        if !["OR", "REPLACE", "UNIQUE", "NULL_FILTERED", "SEARCH", "VECTOR"].contains(&next.as_str()) {
            return None;
        }
    };
    let mut name = || {
        while scan.peek().is_some_and(|token| ["IF", "NOT", "EXISTS"].contains(&word(token).as_str())) {
            scan.next();
        }
        let mut parts = Vec::new();
        loop {
            let token = scan.next()?;
            if !matches!(token.kind, SqlTokenKind::Word | SqlTokenKind::Quoted) {
                return None;
            }
            parts.push(statement[token.range.clone()].trim_matches(['`', '"']).to_owned());
            if scan.peek().is_some_and(|token| &statement[token.range.clone()] == ".") {
                scan.next();
                continue;
            }
            break;
        }
        // `a.b` in one backtick pair is a schema and a name too.
        let joined = parts.join(".");
        Some(match joined.rsplit_once('.') {
            Some((schema, name)) => (schema.to_owned(), name.to_owned()),
            None => (String::new(), joined),
        })
    };
    let first = name()?;
    if what != "INDEX" {
        return Some(Subject { what, on: first, index: None });
    }
    if word(&scan.next()?) != "ON" {
        return None;
    }
    let mut table = Vec::new();
    loop {
        let token = scan.next()?;
        table.push(statement[token.range.clone()].trim_matches(['`', '"']).to_owned());
        if scan.peek().is_some_and(|token| &statement[token.range.clone()] == ".") {
            scan.next();
            continue;
        }
        break;
    }
    let table = table.join(".");
    let on = match table.rsplit_once('.') {
        Some((schema, name)) => (schema.to_owned(), name.to_owned()),
        None => (String::new(), table),
    };
    Some(Subject { what, on, index: Some(first.1) })
}

/// GoogleSQL names do not tell case apart; PostgreSQL's catalog holds them as they are.
fn same(dialect: Dialect, a: &str, b: &str) -> bool {
    match dialect {
        Dialect::Google => a.eq_ignore_ascii_case(b),
        Dialect::Postgres => a == b,
    }
}

fn is_about(dialect: Dialect, subject: &Subject, schema: &str, name: &str) -> bool {
    let named = if subject.on.0.is_empty() { dialect.default_schema() } else { &subject.on.0 };
    same(dialect, named, schema) && same(dialect, &subject.on.1, name)
}

fn ddl(connection: &Connection) -> Result<Vec<String>, BackendError> {
    let started = Instant::now();
    let cancelled = || connection.is_closed() || started.elapsed() > SHORT;
    let path = format!("{}/ddl", connection.api.database);
    let reply = connection
        .api
        .call("GET", &path, None, SHORT, &cancelled)
        .map_err(|error: ApiError| error.into_backend(Area::Describe))?;
    Ok(reply["statements"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect())
}

fn not_found(name: &str) -> BackendError {
    BackendError::with_code(codes::DESCRIBE_NOT_FOUND, format!("no such object: {name}"))
}

/// `SEARCH`, a vector index's own type ...; `None` for an ordinary index and the key.
fn index_method(kind: &str) -> Option<String> {
    // PostgreSQL's catalog calls an ordinary index `LOCAL` (interleaved) or `GLOBAL`.
    (!matches!(kind, "" | "INDEX" | "PRIMARY_KEY" | "LOCAL" | "GLOBAL")).then(|| kind.to_owned())
}

fn indexes(
    connection: &Connection,
    schema: &str,
    table: &str,
    statements: &[String],
) -> Result<Vec<TableIndex>, BackendError> {
    let found = catalog::rows(
        connection,
        Area::Describe,
        "SELECT index_name, index_type, is_unique FROM information_schema.indexes \
         WHERE table_schema = @p1 AND table_name = @p2 ORDER BY index_name",
        &[schema, table],
    )?;
    let columns = catalog::rows(
        connection,
        Area::Describe,
        "SELECT index_name, column_name, ordinal_position, column_ordering FROM information_schema.index_columns \
         WHERE table_schema = @p1 AND table_name = @p2 ORDER BY index_name, ordinal_position",
        &[schema, table],
    )?;
    Ok(found
        .iter()
        .map(|row| {
            let name = text(row, 0).unwrap_or_default();
            let kind = text(row, 1).unwrap_or_default();
            let (mut keys, mut ordered, mut stored) = (Vec::new(), Vec::new(), Vec::new());
            for column in columns.iter().filter(|column| text(column, 0) == Some(name)) {
                let column_name = text(column, 1).unwrap_or_default().to_owned();
                // A stored column has no place in the key.
                if column[2].is_null() {
                    stored.push(column_name);
                } else {
                    ordered.push(match text(column, 3).is_some_and(|order| order.starts_with("DESC")) {
                        true => format!("{column_name} DESC"),
                        false => column_name.clone(),
                    });
                    keys.push(column_name);
                }
            }
            let written = statements.iter().find(|statement| {
                subject(statement, connection.dialect).is_some_and(|subject| {
                    subject.index.as_deref().is_some_and(|index| same(connection.dialect, index, name))
                        && is_about(connection.dialect, &subject, schema, table)
                })
            });
            let definition = written.cloned().unwrap_or_else(|| {
                let mut text = format!("({})", ordered.join(", "));
                if !stored.is_empty() {
                    text.push_str(&format!(" STORING ({})", stored.join(", ")));
                }
                text
            });
            TableIndex {
                name: name.to_owned(),
                columns: keys,
                unique: yes(row, 2),
                primary: kind == "PRIMARY_KEY",
                method: index_method(kind),
                definition: Some(definition),
            }
        })
        .collect())
}

fn foreign_keys(connection: &Connection, schema: &str, table: &str) -> Result<Vec<TableForeignKey>, BackendError> {
    let found = catalog::rows(
        connection,
        Area::Describe,
        "SELECT k.constraint_name, k.column_name, r.table_schema, r.table_name, r.column_name, c.update_rule, c.delete_rule \
         FROM information_schema.referential_constraints AS c \
         JOIN information_schema.key_column_usage AS k \
           ON k.constraint_schema = c.constraint_schema AND k.constraint_name = c.constraint_name \
         JOIN information_schema.key_column_usage AS r \
           ON r.constraint_schema = c.unique_constraint_schema AND r.constraint_name = c.unique_constraint_name \
          AND r.ordinal_position = k.position_in_unique_constraint \
         WHERE k.table_schema = @p1 AND k.table_name = @p2 ORDER BY k.constraint_name, k.ordinal_position",
        &[schema, table],
    )?;
    let mut keys: Vec<TableForeignKey> = Vec::new();
    for row in &found {
        let cell = |at: usize| text(row, at).unwrap_or_default().to_owned();
        let name = cell(0);
        if keys.last().is_none_or(|key| key.name != name) {
            let other = cell(2);
            // GoogleSQL's default schema has no name to write.
            let referenced_table = match other.as_str() == schema || other.is_empty() {
                true => cell(3),
                false => format!("{other}.{}", cell(3)),
            };
            keys.push(TableForeignKey {
                name,
                table: table.to_owned(),
                columns: Vec::new(),
                referenced_table,
                referenced_columns: Vec::new(),
                on_update: text(row, 5).map(str::to_owned),
                on_delete: text(row, 6).map(str::to_owned),
                definition: None,
            });
        }
        if let Some(key) = keys.last_mut() {
            key.columns.push(cell(1));
            key.referenced_columns.push(cell(4));
        }
    }
    Ok(keys)
}

fn table(connection: &Connection, schema: &str, name: &str) -> Result<TableProperties, BackendError> {
    let found = catalog::rows(
        connection,
        Area::Describe,
        "SELECT table_type, parent_table_name, on_delete_action, interleave_type FROM information_schema.tables \
         WHERE table_schema = @p1 AND table_name = @p2",
        &[schema, name],
    )?;
    let Some(row) = found.first() else {
        return Err(not_found(name));
    };
    let is_view = text(row, 0) == Some("VIEW");
    let key = catalog::primary_key(connection, Area::Describe, schema, name)?;
    let columns = catalog::columns(connection, Area::Describe, schema, name, &key)?;
    let statements = ddl(connection)?;
    let own: Vec<&str> = statements
        .iter()
        .filter(|statement| {
            subject(statement, connection.dialect)
                .is_some_and(|subject| subject.what != "SEQUENCE" && is_about(connection.dialect, &subject, schema, name))
        })
        .map(String::as_str)
        .collect();
    let ddl = (!own.is_empty()).then(|| format!("{};", own.join(";\n\n")));
    if is_view {
        return Ok(TableProperties { columns, ddl, ..TableProperties::default() });
    }
    let mut keys = Vec::new();
    let constraints = catalog::rows(
        connection,
        Area::Describe,
        "SELECT constraint_name, constraint_type FROM information_schema.table_constraints \
         WHERE table_schema = @p1 AND table_name = @p2 ORDER BY constraint_name",
        &[schema, name],
    )?;
    let checks = catalog::rows(
        connection,
        Area::Describe,
        "SELECT constraint_name, check_clause FROM information_schema.check_constraints WHERE constraint_schema = @p1",
        &[schema],
    )?;
    for constraint in &constraints {
        let constraint_name = text(constraint, 0).unwrap_or_default();
        match text(constraint, 1) {
            Some("PRIMARY KEY") => {
                let ordered: Vec<String> = key
                    .iter()
                    .map(|(column, descending)| match descending {
                        true => format!("{column} DESC"),
                        false => column.clone(),
                    })
                    .collect();
                keys.push(TableConstraint {
                    name: constraint_name.to_owned(),
                    kind: ConstraintKind::PrimaryKey,
                    columns: key.iter().map(|(column, _)| column.clone()).collect(),
                    definition: Some(format!("PRIMARY KEY ({})", ordered.join(", "))),
                });
            }
            // A column's `NOT NULL` is listed as a check of its own; the column already says it.
            Some("CHECK") if !constraint_name.starts_with("CK_IS_NOT_NULL_") => {
                let clause = checks.iter().find(|check| text(check, 0) == Some(constraint_name)).and_then(|check| text(check, 1));
                keys.push(TableConstraint {
                    name: constraint_name.to_owned(),
                    kind: ConstraintKind::Check,
                    columns: Vec::new(),
                    definition: clause.map(|clause| format!("CHECK ({clause})")),
                });
            }
            _ => {}
        }
    }
    if let Some(parent) = text(row, 1).filter(|parent| !parent.is_empty()) {
        let mut definition = match text(row, 3) {
            Some("IN") => format!("INTERLEAVE IN {parent}"),
            _ => format!("INTERLEAVE IN PARENT {parent}"),
        };
        if let Some(action) = text(row, 2).filter(|action| !action.is_empty()) {
            definition.push_str(&format!(" ON DELETE {action}"));
        }
        keys.push(TableConstraint {
            name: "INTERLEAVE".into(),
            kind: ConstraintKind::Other,
            columns: Vec::new(),
            definition: Some(definition),
        });
    }
    Ok(TableProperties {
        columns,
        keys: Some(keys),
        foreign_keys: Some(foreign_keys(connection, schema, name)?),
        indexes: Some(indexes(connection, schema, name, &statements)?),
        references: None,
        triggers: None,
        ddl,
    })
}

pub(crate) fn describe_object(connection: &Connection, request: &Value) -> Result<Value, BackendError> {
    connection.check_open(Area::Describe)?;
    let bad = |error: serde_json::Error| BackendError::with_code("describe.bad_request", error.to_string());
    let json = |error: serde_json::Error| BackendError::with_code("describe.failed", error.to_string());
    let schema_of = |schema: &Option<String>| schema.clone().unwrap_or_else(|| connection.dialect.default_schema().to_owned());
    if request.get("kind").is_some() {
        let object: SchemaObjectRef = serde_json::from_value(request.clone()).map_err(bad)?;
        if object.kind != SchemaObjectKind::Sequence {
            return Err(BackendError::with_code("describe.bad_request", "the database has no objects of this kind"));
        }
        let schema = schema_of(&object.schema);
        let source = ddl(connection)?
            .into_iter()
            .find(|statement| {
                subject(statement, connection.dialect)
                    .is_some_and(|subject| subject.what == "SEQUENCE" && is_about(connection.dialect, &subject, &schema, &object.name))
            })
            .ok_or_else(|| not_found(&object.name))?;
        return serde_json::to_value(SchemaObjectSource { source: format!("{source};") }).map_err(json);
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone()).map_err(bad)?;
    if object.database.as_deref().is_some_and(|database| !database.is_empty() && database != connection.database) {
        return Err(BackendError::with_code("describe.bad_request", "a Spanner connection is one database"));
    }
    serde_json::to_value(table(connection, &schema_of(&object.schema), &object.object)?).map_err(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ddl_statement_says_what_it_is_about() {
        let read = |statement: &str, dialect| {
            subject(statement, dialect).map(|subject| (subject.what, subject.on.0, subject.on.1, subject.index))
        };
        let owned = |what: &str, schema: &str, name: &str, index: Option<&str>| {
            Some((what.to_owned(), schema.to_owned(), name.to_owned(), index.map(str::to_owned)))
        };
        let google = Dialect::Google;
        assert_eq!(read("CREATE TABLE Albums (\n  a INT64,\n) PRIMARY KEY(a)", google), owned("TABLE", "", "Albums", None));
        assert_eq!(read("CREATE TABLE app.T (a INT64) PRIMARY KEY(a)", google), owned("TABLE", "app", "T", None));
        assert_eq!(read("CREATE UNIQUE NULL_FILTERED INDEX ByName ON Singers(Name DESC)", google), owned("INDEX", "", "Singers", Some("ByName")));
        assert_eq!(read("CREATE SEARCH INDEX `s` ON `app`.`T`(tok)", google), owned("INDEX", "app", "T", Some("s")));
        assert_eq!(read("CREATE OR REPLACE VIEW V SQL SECURITY INVOKER AS SELECT 1", google), owned("VIEW", "", "V", None));
        assert_eq!(read("ALTER TABLE Albums ADD CONSTRAINT fk FOREIGN KEY(a) REFERENCES S(a)", google), owned("TABLE", "", "Albums", None));
        assert_eq!(read("CREATE SEQUENCE IF NOT EXISTS seq BIT_REVERSED_POSITIVE", Dialect::Postgres), owned("SEQUENCE", "", "seq", None));
        assert_eq!(read("CREATE INDEX byname ON singers (name DESC) INCLUDE (rate)", Dialect::Postgres), owned("INDEX", "", "singers", Some("byname")));
        for other in ["CREATE SCHEMA app", "CREATE CHANGE STREAM cs FOR ALL", "GRANT SELECT ON TABLE t TO ROLE r", "CREATE DATABASE d"] {
            assert_eq!(read(other, google), None, "{other}");
        }
    }

    #[test]
    fn only_a_special_index_names_its_method() {
        for kind in ["INDEX", "PRIMARY_KEY", "LOCAL", "GLOBAL", ""] {
            assert_eq!(index_method(kind), None, "{kind}");
        }
        assert_eq!(index_method("SEARCH").as_deref(), Some("SEARCH"));
        assert_eq!(index_method("VECTOR").as_deref(), Some("VECTOR"));
    }
}
