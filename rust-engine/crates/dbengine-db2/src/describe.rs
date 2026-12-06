//! `dbengine_describe_object` (capability `metadata.table_properties`).
//!
//! Request: a `SqlObjectRef` (`{"database", "schema", "object"}`; `schema` defaults to the
//! connection's own, the spelling of the names is found as the navigator prints it or as a user
//! types it, see `catalog::resolve`). A request that carries a `kind` is a `SchemaObjectRef`
//! instead: the response is a `SchemaObjectSource`, the statement that creates the object, read
//! from `SYSCAT` (`ROUTINES.TEXT`, `TRIGGERS.TEXT`, `VIEWS.TEXT`) or composed from the catalog (a
//! sequence). Db2LOOK is a command line tool, not SQL, and is not used.
//!
//! Response for a table, view, materialized query table or alias: a serialized `TableProperties`:
//! columns, keys (primary key, unique and check constraints), foreign keys, indexes, the foreign
//! keys of other tables that point here, triggers, and the `ddl`: for a table the `CREATE TABLE`
//! rebuilt from the catalog (columns with their defaults, identity and generated expressions, the
//! constraints, the tablespace) followed by its `CREATE INDEX` statements and comments, led by a
//! comment line with the row count of the last `RUNSTATS` when there is one (`CARD`); for a view
//! the text Db2 keeps; for an alias `CREATE ALIAS`. Errors: `describe.bad_request` (no `object`),
//! `describe.not_found`, `describe.failed`. Runs on the metadata session, so it never waits behind
//! a running user query.

use crate::catalog::{self, lob, ColumnInfo, Object};
use crate::conn::{int, lit, opt_text, rows, text, Area, Db2Connection, Row};
use crate::sql::{push_ident, push_qualified};
use engine_driver_kit::api::sql::{
    codes, ConstraintKind, SchemaObjectKind, SchemaObjectRef, SchemaObjectSource, SqlObjectRef, TableConstraint,
    TableForeignKey, TableIndex, TableProperties, TableTrigger,
};
use engine_driver_kit::BackendError;
use engine_drda::Connection;
use serde_json::Value;
use std::fmt::Write;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("describe.bad_request", message)
}

pub(crate) fn describe_object(connection: &Db2Connection, request: &Value) -> Result<Value, BackendError> {
    if request.get("kind").is_some() {
        let reference: SchemaObjectRef = serde_json::from_value(request.clone())
            .map_err(|error| bad_request(format!("describe needs a schema object reference ({error})")))?;
        if reference.name.is_empty() {
            return Err(bad_request("describe needs the object's `name`"));
        }
        let source = connection.with_meta(Area::Describe, |conn| source(conn, &reference))?;
        let Some(source) = source else {
            return Err(BackendError::with_code(
                codes::DESCRIBE_NOT_FOUND,
                format!("{} `{}` does not exist", reference.kind.as_str(), reference.name),
            ));
        };
        return serde_json::to_value(SchemaObjectSource { source }).map_err(|error| BackendError::new(error.to_string()));
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone())
        .map_err(|error| bad_request(format!("describe needs an object reference ({error})")))?;
    if object.object.is_empty() {
        return Err(bad_request("describe needs `object` (table or view)"));
    }
    let properties = connection.with_meta(Area::Describe, |conn| table_properties(conn, &object))?;
    let Some(properties) = properties else {
        return Err(BackendError::with_code(
            codes::DESCRIBE_NOT_FOUND,
            format!("`{}` does not exist", object.object),
        ));
    };
    serde_json::to_value(properties).map_err(|error| BackendError::new(error.to_string()))
}

/// `statement` as the text to show: one `;` at the end.
fn terminated(statement: &str) -> String {
    let statement = statement.trim().trim_end_matches(';').trim_end();
    format!("{statement};")
}

/// The source text of a function, procedure, trigger, sequence or materialized query table;
/// `None` when it is gone.
fn source(conn: &mut Connection, reference: &SchemaObjectRef) -> Result<Option<String>, BackendError> {
    let owner = catalog::resolve_schema(conn, Area::Describe, reference.schema.as_deref())?;
    let name = &reference.name;
    // The name as the navigator printed it, else as a user types it.
    let names = format!("IN ({}, {})", lit(name), lit(&name.to_uppercase()));
    match reference.kind {
        SchemaObjectKind::Function | SchemaObjectKind::Procedure => {
            let routine_type = if reference.kind == SchemaObjectKind::Function { 'F' } else { 'P' };
            // Overloads share a name: every one is shown.
            let found = rows(
                conn,
                Area::Describe,
                &format!(
                    "SELECT routinename, text, language, implementation FROM syscat.routines \
                     WHERE routineschema = {} AND routinetype = '{routine_type}' AND routinename {names} \
                     ORDER BY CASE WHEN routinename = {} THEN 0 ELSE 1 END, routinename, specificname",
                    lit(&owner),
                    lit(name)
                ),
            )?;
            let first = found.first().map(|row| text(row, 0));
            let parts: Vec<String> = found
                .iter()
                .filter(|row| Some(text(row, 0)) == first)
                .map(|row| match opt_text(row, 1).filter(|text| !text.trim().is_empty()) {
                    Some(create) => terminated(&create),
                    None => format!(
                        "-- {} {}.{}: external routine, language {}, external name {}",
                        reference.kind.as_str(),
                        owner,
                        text(row, 0),
                        text(row, 2).trim(),
                        text(row, 3)
                    ),
                })
                .collect();
            Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
        }
        SchemaObjectKind::Trigger => {
            let found = rows(
                conn,
                Area::Describe,
                &format!(
                    "SELECT {} FROM syscat.triggers WHERE trigschema = {} AND trigname {names} \
                     ORDER BY CASE WHEN trigname = {} THEN 0 ELSE 1 END FETCH FIRST 1 ROW ONLY",
                    lob("text"),
                    lit(&owner),
                    lit(name)
                ),
            )?;
            Ok(found.first().and_then(|row| opt_text(row, 0)).map(|create| terminated(&create)))
        }
        SchemaObjectKind::Sequence => sequence_ddl(conn, &owner, name),
        SchemaObjectKind::MaterializedView => {
            let found = rows(
                conn,
                Area::Describe,
                &format!(
                    "SELECT {} FROM syscat.views v WHERE v.viewschema = {} AND v.viewname {names} \
                     ORDER BY CASE WHEN v.viewname = {} THEN 0 ELSE 1 END FETCH FIRST 1 ROW ONLY",
                    lob("v.text"),
                    lit(&owner),
                    lit(name)
                ),
            )?;
            Ok(found.first().and_then(|row| opt_text(row, 0)).map(|create| terminated(&create)))
        }
        SchemaObjectKind::Type | SchemaObjectKind::Package | SchemaObjectKind::Event => {
            Err(bad_request(format!("{} objects are not described", reference.kind.as_str())))
        }
    }
}

fn sequence_ddl(conn: &mut Connection, owner: &str, name: &str) -> Result<Option<String>, BackendError> {
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT seqname, precision, start, increment, minvalue, maxvalue, cycle, cache, \"ORDER\" \
             FROM syscat.sequences WHERE seqschema = {} AND seqtype = 'S' AND seqname IN ({}, {}) \
             ORDER BY CASE WHEN seqname = {} THEN 0 ELSE 1 END FETCH FIRST 1 ROW ONLY",
            lit(owner),
            lit(name),
            lit(&name.to_uppercase()),
            lit(name)
        ),
    )?;
    let Some(row) = found.first() else { return Ok(None) };
    let mut out = String::from("CREATE SEQUENCE ");
    push_qualified(&mut out, Some(owner), &text(row, 0));
    let precision = int(row, 1);
    let _ = write!(
        out,
        " AS {} START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} {}",
        match precision {
            5 => "SMALLINT".to_owned(),
            10 => "INTEGER".to_owned(),
            19 => "BIGINT".to_owned(),
            other => format!("DECIMAL({other},0)"),
        },
        text(row, 2),
        text(row, 3),
        text(row, 4),
        text(row, 5),
        if text(row, 6).trim() == "Y" { "CYCLE" } else { "NO CYCLE" },
    );
    let cache = int(row, 7);
    if cache > 1 {
        let _ = write!(out, " CACHE {cache}");
    } else {
        out.push_str(" NO CACHE");
    }
    out.push_str(if text(row, 8).trim() == "Y" { " ORDER" } else { " NO ORDER" });
    out.push(';');
    Ok(Some(out))
}

/// The runs of consecutive rows that share the key of `key` (the rows arrive ordered by it).
fn grouped(found: &[Row], key: impl Fn(&Row) -> String) -> Vec<(String, std::ops::Range<usize>)> {
    let mut groups: Vec<(String, std::ops::Range<usize>)> = Vec::new();
    for (index, row) in found.iter().enumerate() {
        let key = key(row);
        match groups.last_mut() {
            Some((last, range)) if *last == key => range.end = index + 1,
            _ => groups.push((key, index..index + 1)),
        }
    }
    groups
}

/// An index with what `CREATE INDEX` needs.
struct IndexInfo {
    schema: String,
    name: String,
    unique: bool,
    primary: bool,
    /// The index the server made for a constraint: the constraint's DDL is enough.
    system: bool,
    method: String,
    /// `(column, descending)`.
    keys: Vec<(String, bool)>,
    include: Vec<String>,
}

impl IndexInfo {
    fn create(&self, table_schema: &str, table: &str) -> String {
        let mut out = String::from(if self.unique { "CREATE UNIQUE INDEX " } else { "CREATE INDEX " });
        push_qualified(&mut out, Some(&self.schema), &self.name);
        out.push_str(" ON ");
        push_qualified(&mut out, Some(table_schema), table);
        out.push_str(" (");
        for (index, (column, descending)) in self.keys.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            push_ident(&mut out, column);
            if *descending {
                out.push_str(" DESC");
            }
        }
        out.push(')');
        if !self.include.is_empty() {
            out.push_str(" INCLUDE (");
            for (index, column) in self.include.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                push_ident(&mut out, column);
            }
            out.push(')');
        }
        out.push(';');
        out
    }
}

fn indexes(conn: &mut Connection, owner: &str, table: &str) -> Result<Vec<IndexInfo>, BackendError> {
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT i.indschema, i.indname, i.uniquerule, i.indextype, i.system_required, ic.colname, ic.colorder \
             FROM syscat.indexes i JOIN syscat.indexcoluse ic ON ic.indschema = i.indschema AND ic.indname = i.indname \
             WHERE i.tabschema = {} AND i.tabname = {} ORDER BY i.indschema, i.indname, ic.colseq",
            lit(owner),
            lit(table)
        ),
    )?;
    Ok(grouped(&found, |row| format!("{}.{}", text(row, 0), text(row, 1)))
        .into_iter()
        .map(|(_, range)| {
            let group = &found[range];
            let rule = text(&group[0], 2);
            let order = |row: &Row| text(row, 6).trim().to_owned();
            IndexInfo {
                schema: text(&group[0], 0),
                name: text(&group[0], 1),
                unique: matches!(rule.trim(), "U" | "P"),
                primary: rule.trim() == "P",
                system: int(&group[0], 4) != 0,
                method: text(&group[0], 3).trim().to_owned(),
                keys: group
                    .iter()
                    .filter(|row| order(row) != "I")
                    .map(|row| (text(row, 5), order(row) == "D"))
                    .collect(),
                include: group.iter().filter(|row| order(row) == "I").map(|row| text(row, 5)).collect(),
            }
        })
        .collect())
}

/// The rule of a foreign key (`DELETERULE`, `UPDATERULE`) as SQL writes it; `None` for the default.
fn rule(code: &str) -> Option<&'static str> {
    match code.trim() {
        "C" => Some("CASCADE"),
        "N" => Some("SET NULL"),
        "R" => Some("RESTRICT"),
        _ => None,
    }
}

/// A foreign key as shown, and the table it points at as the DDL names it.
struct Fk {
    key: TableForeignKey,
    parent_schema: String,
    parent_table: String,
}

/// The foreign keys of `owner.table`, or (`referencing`) those of other tables that point at it. A table
/// of another schema is shown as `SCHEMA.TABLE`.
fn foreign_keys(conn: &mut Connection, owner: &str, table: &str, referencing: bool) -> Result<Vec<Fk>, BackendError> {
    let filter = if referencing {
        format!("r.reftabschema = {} AND r.reftabname = {}", lit(owner), lit(table))
    } else {
        format!("r.tabschema = {} AND r.tabname = {}", lit(owner), lit(table))
    };
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT r.constname, r.tabschema, r.tabname, r.reftabschema, r.reftabname, r.deleterule, r.updaterule, \
                    ck.colname, pk.colname \
             FROM syscat.references r \
             JOIN syscat.keycoluse ck ON ck.constname = r.constname AND ck.tabschema = r.tabschema AND ck.tabname = r.tabname \
             LEFT JOIN syscat.keycoluse pk ON pk.constname = r.refkeyname AND pk.tabschema = r.reftabschema \
                                           AND pk.tabname = r.reftabname AND pk.colseq = ck.colseq \
             WHERE {filter} ORDER BY r.tabschema, r.constname, ck.colseq"
        ),
    )?;
    let shown = |schema: String, name: String| if schema == owner { name } else { format!("{schema}.{name}") };
    let mut keys: Vec<Fk> = Vec::new();
    let mut last: Option<(String, String)> = None;
    for row in &found {
        let identity = (text(row, 1), text(row, 0));
        if last.as_ref() != Some(&identity) {
            keys.push(Fk {
                key: TableForeignKey {
                    name: identity.1.clone(),
                    table: shown(text(row, 1), text(row, 2)),
                    columns: Vec::new(),
                    referenced_table: shown(text(row, 3), text(row, 4)),
                    referenced_columns: Vec::new(),
                    on_update: rule(&text(row, 6)).map(str::to_owned),
                    on_delete: rule(&text(row, 5)).map(str::to_owned),
                    definition: None,
                },
                parent_schema: text(row, 3),
                parent_table: text(row, 4),
            });
            last = Some(identity);
        }
        let key = &mut keys.last_mut().expect("pushed above").key;
        key.columns.extend(opt_text(row, 7));
        key.referenced_columns.extend(opt_text(row, 8));
    }
    Ok(keys)
}

fn table_properties(conn: &mut Connection, object: &SqlObjectRef) -> Result<Option<TableProperties>, BackendError> {
    let Some(found) = catalog::resolve(conn, Area::Describe, object.schema.as_deref(), &object.object)? else {
        return Ok(None);
    };
    let columns: Vec<ColumnInfo> = catalog::object_columns(conn, Area::Describe, &found)?;
    if columns.is_empty() {
        return Ok(None);
    }
    let (owner, name) = (found.schema.as_str(), found.name.as_str());
    let is_table = found.kind == 'T';
    let own = format!("tabschema = {} AND tabname = {}", lit(owner), lit(name));

    // Primary key and unique constraints, then check constraints (the ones the user wrote: `C`).
    let mut keys: Vec<TableConstraint> = Vec::new();
    let mut foreign_keys_found: Vec<Fk> = Vec::new();
    let mut references: Vec<Fk> = Vec::new();
    let mut index_list = Vec::new();
    if is_table {
        let found = rows(
            conn,
            Area::Describe,
            &format!(
                "SELECT tc.constname, tc.type, kc.colname FROM syscat.tabconst tc \
                 LEFT JOIN syscat.keycoluse kc ON kc.constname = tc.constname AND kc.tabschema = tc.tabschema AND kc.tabname = tc.tabname \
                 WHERE tc.tabschema = {} AND tc.tabname = {} AND tc.type IN ('P', 'U') ORDER BY tc.constname, kc.colseq",
                lit(owner),
                lit(name)
            ),
        )?;
        keys.extend(grouped(&found, |row| text(row, 0)).into_iter().map(|(constraint, range)| {
            let group = &found[range];
            TableConstraint {
                name: constraint,
                kind: if text(&group[0], 1).trim() == "P" { ConstraintKind::PrimaryKey } else { ConstraintKind::Unique },
                columns: group.iter().filter_map(|row| opt_text(row, 2)).collect(),
                definition: None,
            }
        }));
        let checks = rows(
            conn,
            Area::Describe,
            &format!("SELECT constname, {} FROM syscat.checks WHERE {own} AND type = 'C' ORDER BY constname", lob("text")),
        )?;
        keys.extend(checks.iter().map(|row| TableConstraint {
            name: text(row, 0),
            kind: ConstraintKind::Check,
            columns: Vec::new(),
            definition: opt_text(row, 1),
        }));
        foreign_keys_found = foreign_keys(conn, owner, name, false)?;
        references = foreign_keys(conn, owner, name, true)?;
        index_list = indexes(conn, owner, name)?;
    }

    // Triggers (a view may have INSTEAD OF triggers).
    let trigger_rows = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT trigname, trigtime, eventinsert, eventupdate, eventdelete, enabled, {} FROM syscat.triggers \
             WHERE {own} ORDER BY trigname",
            lob("text")
        ),
    )?;
    let triggers: Vec<TableTrigger> = trigger_rows
        .iter()
        .map(|row| TableTrigger {
            name: text(row, 0),
            timing: match text(row, 1).trim() {
                "B" => Some("BEFORE".to_owned()),
                "A" => Some("AFTER".to_owned()),
                "I" => Some("INSTEAD OF".to_owned()),
                _ => None,
            },
            events: [("INSERT", 2), ("UPDATE", 3), ("DELETE", 4)]
                .into_iter()
                .filter(|(_, cell)| text(row, *cell).trim() == "Y")
                .map(|(event, _)| event.to_owned())
                .collect(),
            enabled: Some(text(row, 5).trim() == "Y"),
            definition: opt_text(row, 6).map(|create| terminated(&create)),
        })
        .collect();

    let ddl = match found.kind {
        'T' => Some(table_ddl(conn, &found, &columns, &keys, &foreign_keys_found, &index_list)?),
        'A' => found
            .base
            .as_ref()
            .map(|(schema, base)| {
                let mut out = String::from("CREATE ALIAS ");
                push_qualified(&mut out, Some(owner), name);
                out.push_str(" FOR ");
                push_qualified(&mut out, Some(schema), base);
                out.push(';');
                out
            }),
        _ => {
            let view = rows(
                conn,
                Area::Describe,
                &format!(
                    "SELECT {} FROM syscat.views WHERE viewschema = {} AND viewname = {}",
                    lob("text"),
                    lit(owner),
                    lit(name)
                ),
            )?;
            view.first().and_then(|row| opt_text(row, 0)).map(|create| terminated(&create))
        }
    };
    Ok(Some(TableProperties {
        columns: columns.iter().map(ColumnInfo::detail).collect(),
        keys: is_table.then_some(keys),
        foreign_keys: is_table.then(|| foreign_keys_found.into_iter().map(|fk| fk.key).collect()),
        indexes: is_table.then(|| {
            index_list
                .iter()
                .map(|index| TableIndex {
                    name: index.name.clone(),
                    columns: index.keys.iter().map(|(column, _)| column.clone()).collect(),
                    unique: index.unique,
                    primary: index.primary,
                    method: Some(index.method.clone()).filter(|method| !method.is_empty()),
                    definition: (!index.system).then(|| index.create(owner, name)),
                })
                .collect()
        }),
        references: is_table.then(|| references.into_iter().map(|fk| fk.key).collect()),
        triggers: Some(triggers),
        ddl,
    }))
}

/// `CREATE TABLE` rebuilt from the catalog, then the indexes and comments.
fn table_ddl(
    conn: &mut Connection,
    table: &Object,
    columns: &[ColumnInfo],
    keys: &[TableConstraint],
    foreign: &[Fk],
    indexes: &[IndexInfo],
) -> Result<String, BackendError> {
    let (owner, name) = (table.schema.as_str(), table.name.as_str());
    let properties = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT tbspace, card, remarks FROM syscat.tables WHERE tabschema = {} AND tabname = {}",
            lit(owner),
            lit(name)
        ),
    )?;
    let (tablespace, card, remarks) = properties
        .first()
        .map(|row| (opt_text(row, 0), int(row, 1), opt_text(row, 2)))
        .unwrap_or((None, -1, None));
    let identities = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT colname, start, increment, minvalue, maxvalue, cycle, cache FROM syscat.colidentattributes \
             WHERE tabschema = {} AND tabname = {}",
            lit(owner),
            lit(name)
        ),
    )?;
    let mut out = String::new();
    if card >= 0 {
        let _ = writeln!(out, "-- about {card} rows (statistics)");
    }
    out.push_str("CREATE TABLE ");
    push_qualified(&mut out, Some(owner), name);
    out.push_str(" (\n");
    let mut lines: Vec<String> = Vec::new();
    for column in columns {
        let mut line = String::from("  ");
        push_ident(&mut line, &column.name);
        let _ = write!(line, " {}", column.data_type);
        if !column.nullable {
            line.push_str(" NOT NULL");
        }
        if column.identity {
            let always = column.generated_kind == Some('A');
            let _ = write!(line, " GENERATED {} AS IDENTITY", if always { "ALWAYS" } else { "BY DEFAULT" });
            if let Some(row) = identities.iter().find(|row| text(row, 0) == column.name) {
                let _ = write!(line, " (START WITH {} INCREMENT BY {}", text(row, 1), text(row, 2));
                let _ = write!(line, " MINVALUE {} MAXVALUE {}", text(row, 3), text(row, 4));
                line.push_str(if text(row, 5).trim() == "Y" { " CYCLE" } else { " NO CYCLE" });
                let cache = int(row, 6);
                if cache > 1 {
                    let _ = write!(line, " CACHE {cache}");
                } else {
                    line.push_str(" NO CACHE");
                }
                line.push(')');
            }
        } else if let Some(expression) = &column.generated_text {
            let _ = write!(line, " GENERATED ALWAYS {expression}");
        } else if let Some(default) = &column.default {
            let _ = write!(line, " DEFAULT {default}");
        }
        lines.push(line);
    }
    let list = |names: &[String]| {
        names
            .iter()
            .map(|column| {
                let mut quoted = String::new();
                push_ident(&mut quoted, column);
                quoted
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    for key in keys {
        let mut line = String::from("  CONSTRAINT ");
        push_ident(&mut line, &key.name);
        match key.kind {
            ConstraintKind::PrimaryKey => {
                let _ = write!(line, " PRIMARY KEY ({})", list(&key.columns));
            }
            ConstraintKind::Unique => {
                let _ = write!(line, " UNIQUE ({})", list(&key.columns));
            }
            _ => {
                let _ = write!(line, " CHECK ({})", key.definition.as_deref().unwrap_or_default());
            }
        }
        lines.push(line);
    }
    for fk in foreign {
        let key = &fk.key;
        let mut line = String::from("  CONSTRAINT ");
        push_ident(&mut line, &key.name);
        let _ = write!(line, " FOREIGN KEY ({}) REFERENCES ", list(&key.columns));
        push_qualified(&mut line, Some(&fk.parent_schema), &fk.parent_table);
        let _ = write!(line, " ({})", list(&key.referenced_columns));
        if let Some(rule) = &key.on_delete {
            let _ = write!(line, " ON DELETE {rule}");
        }
        if let Some(rule) = &key.on_update {
            let _ = write!(line, " ON UPDATE {rule}");
        }
        lines.push(line);
    }
    out.push_str(&lines.join(",\n"));
    out.push_str("\n)");
    if let Some(tablespace) = tablespace.map(|name| name.trim().to_owned()).filter(|name| !name.is_empty()) {
        out.push_str(" IN ");
        push_ident(&mut out, &tablespace);
    }
    out.push(';');
    for index in indexes.iter().filter(|index| !index.system) {
        out.push('\n');
        out.push_str(&index.create(owner, name));
    }
    let comment = |out: &mut String, target: String, text: &str| {
        let _ = write!(out, "\nCOMMENT ON {target} IS {};", lit(text));
    };
    if let Some(remarks) = remarks.filter(|text| !text.is_empty()) {
        let mut target = String::from("TABLE ");
        push_qualified(&mut target, Some(owner), name);
        comment(&mut out, target, &remarks);
    }
    for column in columns {
        if let Some(remarks) = &column.comment {
            let mut target = String::from("COLUMN ");
            push_qualified(&mut target, Some(owner), name);
            target.push('.');
            push_ident(&mut target, &column.name);
            comment(&mut out, target, remarks);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_ends_in_one_semicolon() {
        assert_eq!(terminated("CREATE VIEW v AS SELECT 1 FROM t "), "CREATE VIEW v AS SELECT 1 FROM t;");
        assert_eq!(terminated("CREATE VIEW v AS SELECT 1 FROM t;;"), "CREATE VIEW v AS SELECT 1 FROM t;");
    }

    #[test]
    fn rules_are_written_as_sql_and_the_default_is_left_out() {
        assert_eq!(rule("C"), Some("CASCADE"));
        assert_eq!(rule("N"), Some("SET NULL"));
        assert_eq!(rule("R"), Some("RESTRICT"));
        assert_eq!(rule("A"), None);
    }

    #[test]
    fn an_index_is_created_with_its_directions_and_include_columns() {
        let index = IndexInfo {
            schema: "S".into(),
            name: "I\"1".into(),
            unique: true,
            primary: false,
            system: false,
            method: "REG".into(),
            keys: vec![("A".into(), false), ("B".into(), true)],
            include: vec!["C".into()],
        };
        assert_eq!(
            index.create("S", "T"),
            "CREATE UNIQUE INDEX \"S\".\"I\"\"1\" ON \"S\".\"T\" (\"A\", \"B\" DESC) INCLUDE (\"C\");"
        );
    }
}
