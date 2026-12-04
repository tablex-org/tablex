//! `dbengine_describe_object` (capability `metadata.table_properties`).
//!
//! Request: a `SqlObjectRef` (`{"database", "schema", "object"}`; `schema` defaults to the
//! connection's own, the spelling of the names is found as the navigator prints it or as a user
//! types it, see `catalog::resolve`). A request that carries a `kind` is a `SchemaObjectRef`
//! instead (materialized view excepted: it is table-like): the response is a
//! `SchemaObjectSource`, the statement `DBMS_METADATA.GET_DDL` prints for the object, composed
//! from `ALL_SOURCE` when the user may not call it.
//!
//! Response for a table, view or materialized view: a serialized `TableProperties`: columns,
//! keys (primary key, unique and check constraints), foreign keys, indexes, the foreign keys of
//! other tables that point here, triggers, and the `ddl` of `DBMS_METADATA.GET_DDL` (without
//! storage and tablespace clauses, with the `;` terminator). Errors: `describe.bad_request` (no
//! `object`), `describe.not_found`, `describe.failed`. Runs on the metadata session, so it never
//! waits behind a running user query.

use crate::catalog::{self, ColumnInfo};
use crate::conn::{int, opt_text, rows, text, Area, OraConnection};
use engine_driver_kit::api::sql::{
    codes, ConstraintKind, SchemaObjectKind, SchemaObjectRef, SchemaObjectSource, SqlObjectRef, TableConstraint,
    TableForeignKey, TableIndex, TableProperties, TableTrigger,
};
use engine_driver_kit::BackendError;
use oracledb::Connection;
use serde_json::Value;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("describe.bad_request", message)
}

pub(crate) fn describe_object(connection: &OraConnection, request: &Value) -> Result<Value, BackendError> {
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

/// The `DBMS_METADATA` object type of a catalog object type.
fn metadata_type(object_type: &str) -> &str {
    match object_type {
        "MATERIALIZED VIEW" => "MATERIALIZED_VIEW",
        "PACKAGE BODY" => "PACKAGE_BODY",
        other => other,
    }
}

/// What `DBMS_METADATA.GET_DDL` prints: without storage, tablespaces and segment attributes, with
/// the SQL terminator. `None` when the object is gone.
fn get_ddl(conn: &Connection, object_type: &str, owner: &str, name: &str) -> Result<Option<String>, BackendError> {
    catalog::run(
        conn,
        Area::Describe,
        "BEGIN \
           DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'SQLTERMINATOR', TRUE); \
           DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'SEGMENT_ATTRIBUTES', FALSE); \
           DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'STORAGE', FALSE); \
           DBMS_METADATA.SET_TRANSFORM_PARAM(DBMS_METADATA.SESSION_TRANSFORM, 'TABLESPACE', FALSE); \
         END;",
    )?;
    let found = rows(
        conn,
        Area::Describe,
        "SELECT DBMS_METADATA.GET_DDL(:1, :2, :3) FROM dual",
        &[metadata_type(object_type), name, owner],
    );
    match found {
        Ok(found) => Ok(found
            .first()
            .and_then(|row| opt_text(row, 0))
            .map(|ddl| ddl.trim().to_owned())),
        // ORA-31603: the object does not exist.
        Err(error) if error.message.contains("ORA-31603") => Ok(None),
        Err(error) => Err(error),
    }
}

/// A stored unit composed from `ALL_SOURCE` (`CREATE OR REPLACE` + the lines), for a user who may
/// not call `DBMS_METADATA`.
fn stored_source(conn: &Connection, owner: &str, name: &str, types: &[&str]) -> Result<Option<String>, BackendError> {
    let mut parts = Vec::new();
    for object_type in types {
        let found = rows(
            conn,
            Area::Describe,
            "SELECT text FROM all_source WHERE owner = :1 AND name = :2 AND type = :3 ORDER BY line",
            &[owner, name, object_type],
        )?;
        if !found.is_empty() {
            let body: String = found.iter().map(|row| text(row, 0)).collect();
            parts.push(format!("CREATE OR REPLACE {}", body.trim_end()));
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}

/// The source text of a function, procedure, package, trigger, sequence or type; `None` when it
/// is gone.
fn source(conn: &Connection, reference: &SchemaObjectRef) -> Result<Option<String>, BackendError> {
    let owner = catalog::resolve_schema(conn, Area::Describe, reference.schema.as_deref())?;
    let (object_type, stored): (&str, &[&str]) = match reference.kind {
        SchemaObjectKind::Function => ("FUNCTION", &["FUNCTION"]),
        SchemaObjectKind::Procedure => ("PROCEDURE", &["PROCEDURE"]),
        SchemaObjectKind::Package => ("PACKAGE", &["PACKAGE", "PACKAGE BODY"]),
        SchemaObjectKind::Type => ("TYPE", &["TYPE", "TYPE BODY"]),
        SchemaObjectKind::Trigger => ("TRIGGER", &["TRIGGER"]),
        SchemaObjectKind::Sequence => ("SEQUENCE", &[]),
        SchemaObjectKind::MaterializedView => ("MATERIALIZED_VIEW", &[]),
        SchemaObjectKind::Event => {
            return Err(bad_request("Oracle has no events"));
        }
    };
    // The name as the navigator printed it, else as a user types it.
    let found = rows(
        conn,
        Area::Describe,
        "SELECT object_name FROM all_objects WHERE owner = :1 AND object_name IN (:2, :3) \
         AND REPLACE(object_type, ' BODY') = :4 ORDER BY CASE WHEN object_name = :5 THEN 0 ELSE 1 END",
        &[&owner, &reference.name, &reference.name.to_uppercase(), object_type.replace('_', " ").as_str(), &reference.name],
    )?;
    let Some(name) = found.first().map(|row| text(row, 0)) else {
        return Ok(None);
    };
    match get_ddl(conn, object_type, &owner, &name) {
        Ok(Some(ddl)) if !ddl.is_empty() => Ok(Some(ddl)),
        Ok(_) => Ok(None),
        Err(error) if !stored.is_empty() => {
            // ORA-06550 / ORA-00904 / ORA-01031: the user may not call DBMS_METADATA.
            stored_source(conn, &owner, &name, stored)?.map_or(Err(error), |source| Ok(Some(source)))
        }
        Err(error) => Err(error),
    }
}

/// The runs of consecutive rows that share the text of cell 0 (the rows arrive ordered by it).
fn grouped(found: &[oracledb::Row]) -> Vec<(String, std::ops::Range<usize>)> {
    let mut groups: Vec<(String, std::ops::Range<usize>)> = Vec::new();
    for (index, row) in found.iter().enumerate() {
        let key = text(row, 0);
        match groups.last_mut() {
            Some((last, range)) if *last == key => range.end = index + 1,
            _ => groups.push((key, index..index + 1)),
        }
    }
    groups
}

fn table_properties(conn: &Connection, object: &SqlObjectRef) -> Result<Option<TableProperties>, BackendError> {
    let Some((owner, name, object_type)) = catalog::resolve(conn, Area::Describe, object.schema.as_deref(), &object.object)? else {
        return Ok(None);
    };
    let columns: Vec<ColumnInfo> = catalog::columns(conn, Area::Describe, &owner, &name)?;
    if columns.is_empty() {
        return Ok(None);
    }
    let is_table = object_type == "TABLE";

    // Constraints: P, U and C (NOT NULL checks the server names itself are the column's
    // nullability, shown there).
    let found = rows(
        conn,
        Area::Describe,
        "SELECT c.constraint_name, c.constraint_type, cc.column_name, c.search_condition_vc \
         FROM all_constraints c LEFT JOIN all_cons_columns cc \
           ON cc.owner = c.owner AND cc.constraint_name = c.constraint_name \
         WHERE c.owner = :1 AND c.table_name = :2 AND c.constraint_type IN ('P', 'U', 'C') \
           AND NOT (c.constraint_type = 'C' AND c.generated = 'GENERATED NAME' AND c.search_condition_vc LIKE '%IS NOT NULL') \
         ORDER BY c.constraint_name, cc.position",
        &[&owner, &name],
    )?;
    let keys: Vec<TableConstraint> = grouped(&found)
        .into_iter()
        .map(|(constraint, range)| {
            let group = &found[range];
            let kind = match text(&group[0], 1).as_str() {
                "P" => ConstraintKind::PrimaryKey,
                "U" => ConstraintKind::Unique,
                _ => ConstraintKind::Check,
            };
            TableConstraint {
                name: constraint,
                kind,
                columns: group.iter().filter_map(|row| opt_text(row, 2)).collect(),
                definition: (kind == ConstraintKind::Check).then(|| opt_text(&group[0], 3)).flatten(),
            }
        })
        .collect();

    let foreign_keys = foreign_keys(conn, &owner, &name, false)?;
    let references = foreign_keys_of(conn, &owner, &name)?;

    // Indexes.
    let found = rows(
        conn,
        Area::Describe,
        "SELECT i.index_name, ic.column_name, i.uniqueness, i.index_type, \
           CASE WHEN EXISTS (SELECT 1 FROM all_constraints k WHERE k.owner = i.table_owner \
                 AND k.table_name = i.table_name AND k.constraint_type = 'P' AND k.index_name = i.index_name) THEN 1 ELSE 0 END \
         FROM all_indexes i JOIN all_ind_columns ic \
           ON ic.index_owner = i.owner AND ic.index_name = i.index_name \
         WHERE i.table_owner = :1 AND i.table_name = :2 \
         ORDER BY i.index_name, ic.column_position",
        &[&owner, &name],
    )?;
    let indexes: Vec<TableIndex> = grouped(&found)
        .into_iter()
        .map(|(index, range)| {
            let group = &found[range];
            TableIndex {
                name: index,
                columns: group.iter().filter_map(|row| opt_text(row, 1)).collect(),
                unique: text(&group[0], 2) == "UNIQUE",
                primary: int(&group[0], 4) != 0,
                method: opt_text(&group[0], 3),
                definition: None,
            }
        })
        .collect();

    // Triggers.
    let found = rows(
        conn,
        Area::Describe,
        "SELECT trigger_name, trigger_type, triggering_event, status FROM all_triggers \
         WHERE table_owner = :1 AND table_name = :2 ORDER BY trigger_name",
        &[&owner, &name],
    )?;
    let triggers: Vec<TableTrigger> = found
        .iter()
        .map(|row| {
            let kind = text(row, 1);
            let timing = ["BEFORE", "AFTER", "INSTEAD OF"]
                .into_iter()
                .find(|timing| kind.starts_with(timing))
                .map(str::to_owned);
            TableTrigger {
                name: text(row, 0),
                timing,
                events: text(row, 2).split(" OR ").map(|event| event.trim().to_owned()).collect(),
                enabled: Some(text(row, 3) == "ENABLED"),
                definition: None,
            }
        })
        .collect();

    // A table's statement may be refused to a user who may not call DBMS_METADATA: the rest of
    // the description is still worth having.
    let ddl = get_ddl(conn, &object_type, &owner, &name).ok().flatten();
    Ok(Some(TableProperties {
        columns: columns.iter().map(ColumnInfo::detail).collect(),
        keys: Some(keys),
        foreign_keys: Some(foreign_keys),
        indexes: Some(indexes),
        references: is_table.then_some(references),
        triggers: Some(triggers),
        ddl,
    }))
}

/// The foreign keys of `owner.table`, or (`referencing`) those of other tables that point at it.
/// Cells: constraint, columns of the child, parent table, columns of the parent,
/// delete rule, child table.
fn foreign_keys(conn: &Connection, owner: &str, table: &str, referencing: bool) -> Result<Vec<TableForeignKey>, BackendError> {
    let filter = if referencing {
        "r.owner = :1 AND r.table_name = :2"
    } else {
        "c.owner = :1 AND c.table_name = :2"
    };
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT c.constraint_name, cc.column_name, r.table_name, rc.column_name, c.delete_rule, c.table_name, \
                    c.owner, r.owner \
             FROM all_constraints c \
             JOIN all_constraints r ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name \
             JOIN all_cons_columns cc ON cc.owner = c.owner AND cc.constraint_name = c.constraint_name \
             JOIN all_cons_columns rc ON rc.owner = r.owner AND rc.constraint_name = r.constraint_name \
                                      AND rc.position = cc.position \
             WHERE c.constraint_type = 'R' AND {filter} \
             ORDER BY c.owner, c.constraint_name, cc.position"
        ),
        &[owner, table],
    )?;
    // Grouped by constraint (the rows arrive ordered by constraint and position).
    let mut keys: Vec<TableForeignKey> = Vec::new();
    let mut last: Option<(String, String)> = None;
    for row in &found {
        let identity = (text(row, 6), text(row, 0));
        if last.as_ref() != Some(&identity) {
            keys.push(TableForeignKey {
                name: identity.1.clone(),
                table: text(row, 5),
                columns: Vec::new(),
                referenced_table: text(row, 2),
                referenced_columns: Vec::new(),
                on_update: None,
                on_delete: Some(text(row, 4)).filter(|rule| !rule.is_empty() && rule != "NO ACTION"),
                definition: None,
            });
            last = Some(identity);
        }
        let key = keys.last_mut().expect("pushed above");
        key.columns.extend(opt_text(row, 1));
        key.referenced_columns.extend(opt_text(row, 3));
    }
    Ok(keys)
}

fn foreign_keys_of(conn: &Connection, owner: &str, table: &str) -> Result<Vec<TableForeignKey>, BackendError> {
    foreign_keys(conn, owner, table, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_types_use_underscores() {
        assert_eq!(metadata_type("MATERIALIZED VIEW"), "MATERIALIZED_VIEW");
        assert_eq!(metadata_type("TABLE"), "TABLE");
    }
}
