//! `dbengine_describe_object`: a table or view (`TableProperties`), or the source of a function or procedure.
//!
//! From the `Table` resource: columns, the declared primary and foreign keys (neither is enforced), partitioning and
//! clustering as constraints of kind `other` named `PARTITION BY` and `CLUSTER BY`, and a view's query. The reply also
//! carries `row_count` and `size_bytes`. The DDL text is `INFORMATION_SCHEMA.TABLES.ddl` where it can be read (a query,
//! which BigQuery bills), else a view's query with its `CREATE`.

use crate::api::{segment, Area, SHORT};
use crate::catalog;
use crate::dialect::qualified;
use crate::job;
use crate::query::query_fields;
use crate::Connection;
use engine_driver_kit::api::sql::{
    codes, ConstraintKind, SchemaObjectKind, SchemaObjectRef, SchemaObjectSource, SqlObjectRef, TableConstraint,
    TableForeignKey, TableProperties,
};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};

fn not_found(name: &str) -> BackendError {
    BackendError::with_code(codes::DESCRIBE_NOT_FOUND, format!("no such object: {name}"))
}

/// The `ddl` of `name` in the dataset's `INFORMATION_SCHEMA.<view>`; `None` when it cannot be had (no permission to run a
/// query, a server without the column, a billing limit).
fn ddl(connection: &Connection, dataset: &str, view: &str, column: &str, name: &str) -> Option<String> {
    let project = &connection.api.project;
    let sql = format!(
        "SELECT ddl FROM {}.INFORMATION_SCHEMA.{view} WHERE {column} = @p1",
        qualified(&[project, dataset])
    );
    let mut query = query_fields(connection, &sql, None);
    query["parameterMode"] = "NAMED".into();
    query["queryParameters"] = json!([{ "name": "p1", "parameterType": { "type": "STRING" }, "parameterValue": { "value": name } }]);
    let (_, reply) = catalog::bounded(connection, |cancelled| job::read(&connection.api, &query, 1, cancelled)).ok()?;
    reply["rows"][0]["f"][0]["v"].as_str().filter(|ddl| !ddl.is_empty()).map(str::to_owned)
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// `PARTITION BY ..` as a `CREATE TABLE` writes it; its column, when it has one.
fn partitioning(table: &Value) -> Option<(Option<String>, String)> {
    let type_of = |column: &str| {
        let field = catalog::fields(table).iter().find(|field| field["name"] == column);
        field.and_then(|field| field["type"].as_str()).unwrap_or_default()
    };
    let text = |value: &Value| value.as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    if let Some(time) = table.get("timePartitioning").filter(|time| time.is_object()) {
        let unit = time["type"].as_str().unwrap_or("DAY");
        let column = text(&time["field"]);
        let expression = match column.as_deref() {
            // Partitioned by the time rows arrived.
            None if unit == "DAY" => "_PARTITIONDATE".to_owned(),
            None => format!("TIMESTAMP_TRUNC(_PARTITIONTIME, {unit})"),
            Some(column) => match (type_of(column), unit) {
                ("DATE", "DAY") => column.to_owned(),
                ("DATE", _) => format!("DATE_TRUNC({column}, {unit})"),
                ("DATETIME", _) => format!("DATETIME_TRUNC({column}, {unit})"),
                _ => format!("TIMESTAMP_TRUNC({column}, {unit})"),
            },
        };
        return Some((column, format!("PARTITION BY {expression}")));
    }
    let range = table.get("rangePartitioning").filter(|range| range.is_object())?;
    let column = text(&range["field"])?;
    let bound = |name: &str| range["range"][name].as_str().unwrap_or_default();
    let definition = format!(
        "PARTITION BY RANGE_BUCKET({column}, GENERATE_ARRAY({}, {}, {}))",
        bound("start"),
        bound("end"),
        bound("interval")
    );
    Some((Some(column), definition))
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
    if let Some((column, definition)) = partitioning(table) {
        add("PARTITION BY", ConstraintKind::Other, column.into_iter().collect(), definition);
    }
    let clustering = strings(&table["clustering"]["fields"]);
    if !clustering.is_empty() {
        let definition = format!("CLUSTER BY {}", clustering.join(", "));
        add("CLUSTER BY", ConstraintKind::Other, clustering, definition);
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

fn table(connection: &Connection, dataset: &str, name: &str) -> Result<Value, BackendError> {
    let resource = catalog::table(connection, dataset, name).map_err(|error| match error.not_found() {
        true => not_found(name),
        false => catalog::failed(connection, Area::Describe, error),
    })?;
    let project = &connection.api.project;
    let written = ddl(connection, dataset, "TABLES", "table_name", name).or_else(|| {
        let (what, query) = match resource["type"].as_str()? {
            "VIEW" => ("VIEW", &resource["view"]["query"]),
            "MATERIALIZED_VIEW" => ("MATERIALIZED VIEW", &resource["materializedView"]["query"]),
            _ => return None,
        };
        Some(format!("CREATE {what} {} AS\n{};", qualified(&[project, dataset, name]), query.as_str()?))
    });
    // A materialized view is stored: it has partitioning and clustering of its own.
    let view = resource["type"] == "VIEW";
    let properties = TableProperties {
        columns: catalog::columns(&resource),
        keys: (!view).then(|| keys(&resource)),
        foreign_keys: (!view).then(|| foreign_keys(&resource, project, dataset, name)),
        indexes: None,
        references: None,
        triggers: None,
        ddl: written,
    };
    let mut reply = serde_json::to_value(properties).map_err(|error| BackendError::with_code("describe.failed", error.to_string()))?;
    let count = |field: &str| resource[field].as_str().and_then(|count| count.parse::<u64>().ok());
    for (to, from) in [("row_count", "numRows"), ("size_bytes", "numBytes")] {
        if let Some(count) = count(from) {
            reply[to] = count.into();
        }
    }
    Ok(reply)
}

/// The statement that made a function or a procedure, else its body.
fn routine(connection: &Connection, dataset: &str, name: &str) -> Result<String, BackendError> {
    let path = format!("datasets/{}/routines/{}", segment(dataset), segment(name));
    let resource = catalog::bounded(connection, |cancelled| connection.api.read(&path, SHORT, cancelled)).map_err(|error| {
        match error.not_found() {
            true => not_found(name),
            false => catalog::failed(connection, Area::Describe, error),
        }
    })?;
    ddl(connection, dataset, "ROUTINES", "routine_name", name)
        .or_else(|| resource["definitionBody"].as_str().map(str::to_owned))
        .ok_or_else(|| BackendError::with_code("describe.failed", "the server gave no source for this routine"))
}

pub(crate) fn describe_object(connection: &Connection, request: &Value) -> Result<Value, BackendError> {
    connection.check_open(Area::Describe)?;
    let bad = |message: String| BackendError::with_code("describe.bad_request", message);
    let dataset_of = |schema: &Option<String>| {
        let asked = schema.clone().filter(|schema| !schema.is_empty()).or_else(|| connection.dataset.clone());
        asked.ok_or_else(|| bad("missing dataset (schema)".into()))
    };
    let project_of = |database: &Option<String>| match database.as_deref() {
        Some(database) if !database.is_empty() && database != connection.api.project => {
            Err(bad("a BigQuery connection is one project".into()))
        }
        _ => Ok(()),
    };
    if request.get("kind").is_some() {
        let object: SchemaObjectRef = serde_json::from_value(request.clone()).map_err(|error| bad(error.to_string()))?;
        if !matches!(object.kind, SchemaObjectKind::Function | SchemaObjectKind::Procedure) {
            return Err(bad("the database has no objects of this kind".into()));
        }
        project_of(&object.database)?;
        let source = routine(connection, &dataset_of(&object.schema)?, &object.name)?;
        return serde_json::to_value(SchemaObjectSource { source }).map_err(|error| bad(error.to_string()));
    }
    let object: SqlObjectRef = serde_json::from_value(request.clone()).map_err(|error| bad(error.to_string()))?;
    project_of(&object.database)?;
    table(connection, &dataset_of(&object.schema)?, &object.object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitioning_is_written_as_create_table_writes_it() {
        let table = |partitioning: Value, kind: &str| {
            let mut table = json!({"schema": {"fields": [{"name": "at", "type": kind}]}});
            table.as_object_mut().unwrap().extend(partitioning.as_object().unwrap().clone());
            partitioning_of(&table)
        };
        fn partitioning_of(table: &Value) -> String {
            partitioning(table).map(|(_, definition)| definition).unwrap_or_default()
        }
        let by = |unit: &str| json!({"timePartitioning": {"type": unit, "field": "at"}});
        assert_eq!(table(by("DAY"), "DATE"), "PARTITION BY at");
        assert_eq!(table(by("MONTH"), "DATE"), "PARTITION BY DATE_TRUNC(at, MONTH)");
        assert_eq!(table(by("HOUR"), "DATETIME"), "PARTITION BY DATETIME_TRUNC(at, HOUR)");
        assert_eq!(table(by("DAY"), "TIMESTAMP"), "PARTITION BY TIMESTAMP_TRUNC(at, DAY)");
        assert_eq!(table(json!({"timePartitioning": {"type": "DAY"}}), "DATE"), "PARTITION BY _PARTITIONDATE");
        let range = json!({"rangePartitioning": {"field": "at", "range": {"start": "0", "end": "100", "interval": "10"}}});
        assert_eq!(table(range, "INTEGER"), "PARTITION BY RANGE_BUCKET(at, GENERATE_ARRAY(0, 100, 10))");
        assert_eq!(table(json!({}), "DATE"), "");
    }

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
