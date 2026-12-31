//! `dbengine_describe_object`: a table or view (`TableProperties`), or the source of a function or procedure.
//!
//! Everything comes from the `Table` or `Routine` resource, the DDL text included (`ddl`): a describe runs no query.
//! Columns, the declared primary and foreign keys (neither is enforced), partitioning and clustering as constraints of kind
//! `other` named `PARTITION BY` and `CLUSTER BY`. The reply also carries `row_count`, `size_bytes`, and what can be done
//! with its rows: `insert_rows` (a table), `change_rows` (a table with a primary key: an `update` or `delete` names a row
//! by it) and, when `change_rows` is false, `change_rows_reason`.

use crate::api::{segment, Area, SHORT};
use crate::catalog;
use crate::ddl;
use crate::dialect::qualified;
use crate::mutation::{rows_allowed, READ_ONLY_PROJECT};
use crate::Connection;
use engine_driver_kit::api::sql::{
    codes, ConstraintKind, SchemaObjectKind, SchemaObjectRef, SchemaObjectSource, SqlObjectRef, TableConstraint,
    TableForeignKey, TableProperties,
};
use engine_driver_kit::BackendError;
use serde_json::Value;

fn not_found(name: &str) -> BackendError {
    BackendError::with_code(codes::DESCRIBE_NOT_FOUND, format!("no such object: {name}"))
}

fn keys(table: &Value) -> Vec<TableConstraint> {
    let mut keys = Vec::new();
    let mut add = |name: &str, kind, columns: Vec<String>, definition: String| {
        keys.push(TableConstraint { name: name.into(), kind, columns, definition: Some(definition) });
    };
    let primary = catalog::primary_key(table);
    if !primary.is_empty() {
        let definition = format!("PRIMARY KEY ({}) NOT ENFORCED", primary.join(", "));
        add("PRIMARY KEY", ConstraintKind::PrimaryKey, primary, definition);
    }
    if let Some((column, definition)) = ddl::partitioning(table) {
        add("PARTITION BY", ConstraintKind::Other, column.into_iter().collect(), definition);
    }
    if let Some((columns, definition)) = ddl::clustering(table) {
        add("CLUSTER BY", ConstraintKind::Other, columns, definition);
    }
    keys
}

/// The declared foreign keys. A table is named bare in its own dataset, else with its dataset (and project).
fn foreign_keys(table: &Value, project: &str, dataset: &str, name: &str) -> Vec<TableForeignKey> {
    table["tableConstraints"]["foreignKeys"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|key| {
            let there = &key["referencedTable"];
            let part = |name: &str| there[name].as_str().unwrap_or_default();
            let referenced_table = match (part("projectId") == project, part("datasetId") == dataset) {
                (true, true) => part("tableId").to_owned(),
                (true, false) => format!("{}.{}", part("datasetId"), part("tableId")),
                _ => format!("{}.{}.{}", part("projectId"), part("datasetId"), part("tableId")),
            };
            let pairs = key["columnReferences"].as_array().map_or(&[][..], Vec::as_slice);
            let side = |name: &str| pairs.iter().filter_map(|pair| pair[name].as_str()).map(str::to_owned).collect();
            TableForeignKey {
                name: key["name"].as_str().unwrap_or_default().to_owned(),
                table: name.to_owned(),
                columns: side("referencingColumn"),
                referenced_table,
                referenced_columns: side("referencedColumn"),
                on_update: None,
                on_delete: None,
                definition: None,
            }
        })
        .collect()
}

fn table(connection: &Connection, project: &str, dataset: &str, name: &str) -> Result<Value, BackendError> {
    let resource = catalog::table(connection, project, dataset, name).map_err(|error| match error.not_found() {
        true => not_found(name),
        false => catalog::failed(connection, Area::Describe, error),
    })?;
    let written = ddl::table(&resource, &qualified(&[project, dataset, name]));
    // A materialized view is stored: it has partitioning and clustering of its own.
    let view = resource["type"] == "VIEW";
    let properties = TableProperties {
        columns: catalog::columns(&resource),
        keys: (!view).then(|| keys(&resource)),
        foreign_keys: (!view).then(|| foreign_keys(&resource, project, dataset, name)),
        indexes: None,
        references: None,
        triggers: None,
        ddl: Some(written),
    };
    let mut reply = serde_json::to_value(properties).map_err(|error| BackendError::with_code("describe.failed", error.to_string()))?;
    let count = |field: &str| resource[field].as_str().and_then(|count| count.parse::<u64>().ok());
    for (to, from) in [("row_count", "numRows"), ("size_bytes", "numBytes")] {
        if let Some(count) = count(from) {
            reply[to] = count.into();
        }
    }
    let (insert, change) = match connection.elsewhere(project) {
        true => (false, Err(READ_ONLY_PROJECT)),
        false => rows_allowed(&resource),
    };
    reply["insert_rows"] = insert.into();
    reply["change_rows"] = change.is_ok().into();
    if let Err(why) = change {
        reply["change_rows_reason"] = format!("`{name}` {why}").into();
    }
    Ok(reply)
}

/// The statement that makes a function or a procedure.
fn routine(connection: &Connection, project: &str, dataset: &str, name: &str) -> Result<String, BackendError> {
    let path = format!("{}/{}/routines/{}", connection.api.datasets(project), segment(dataset), segment(name));
    let resource = catalog::bounded(connection, |cancelled| connection.api.read(&path, SHORT, cancelled)).map_err(|error| {
        match error.not_found() {
            true => not_found(name),
            false => catalog::failed(connection, Area::Describe, error),
        }
    })?;
    Ok(ddl::routine(&resource, &qualified(&[project, dataset, name])))
}

pub(crate) fn describe_object(connection: &Connection, request: &Value) -> Result<Value, BackendError> {
    connection.check_open(Area::Describe)?;
    let bad = |message: String| BackendError::with_code("describe.bad_request", message);
    let dataset_of = |project: &str, schema: &Option<String>| {
        // The dataset of the address is one of the connection's own project.
        let default = || connection.dataset.clone().filter(|_| !connection.elsewhere(project));
        let asked = schema.clone().filter(|schema| !schema.is_empty()).or_else(default);
        asked.ok_or_else(|| bad("missing dataset (schema)".into()))
    };
    let project_of = |database: &Option<String>| connection.project(database.as_deref()).map_err(bad);
    if request.get("kind").is_some() {
        let object: SchemaObjectRef = serde_json::from_value(request.clone()).map_err(|error| bad(error.to_string()))?;
        if !matches!(object.kind, SchemaObjectKind::Function | SchemaObjectKind::Procedure) {
            return Err(bad("the database has no objects of this kind".into()));
        }
        let project = project_of(&object.database)?;
        let source = routine(connection, project, &dataset_of(project, &object.schema)?, &object.name)?;
        return serde_json::to_value(SchemaObjectSource { source }).map_err(|error| bad(error.to_string()));
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone()).map_err(|error| bad(error.to_string()))?;
    let project = project_of(&object.database)?;
    table(connection, project, &dataset_of(project, &object.schema)?, &object.object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_foreign_key_names_a_table_of_another_dataset_with_it() {
        let key = |project: &str, dataset: &str| {
            json!({"name": "fk", "referencedTable": {"projectId": project, "datasetId": dataset, "tableId": "p"},
                "columnReferences": [{"referencingColumn": "a", "referencedColumn": "x"}, {"referencingColumn": "b", "referencedColumn": "y"}]})
        };
        let table = json!({"tableConstraints": {"foreignKeys": [key("j", "d"), key("j", "e"), key("k", "d")]}});
        let found = foreign_keys(&table, "j", "d", "c");
        let names: Vec<&str> = found.iter().map(|key| key.referenced_table.as_str()).collect();
        assert_eq!(names, ["p", "e.p", "k.d.p"]);
        assert_eq!((found[0].columns.join(","), found[0].referenced_columns.join(",")), ("a,b".to_owned(), "x,y".to_owned()));
    }
}
