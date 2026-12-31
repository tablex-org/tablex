//! The catalog's REST reads (`datasets`, `tables`, `routines`), for the navigator, `describe_object` and the mutations.
//!
//! None waits behind a user's statement, and each call is given up after [`TIMEOUT`] or when the connection closes.

use crate::api::{segment, ApiError, Area, SHORT};
use crate::types::Ty;
use crate::Connection;
use engine_driver_kit::api::sql::TableColumn;
use engine_driver_kit::BackendError;
use serde_json::Value;
use std::time::{Duration, Instant};

pub(crate) const TIMEOUT: Duration = SHORT;

/// The wire error of a catalog call of `area`.
pub(crate) fn failed(connection: &Connection, area: Area, error: ApiError) -> BackendError {
    if connection.is_closed() {
        area.error("not_connected", "connection closed")
    } else if error.cancelled() {
        area.error("failed", "the server did not answer in time").retryable()
    } else {
        error.into_backend(area)
    }
}

/// Runs `calls`, giving up after [`TIMEOUT`] or when the connection closes.
pub(crate) fn bounded<T>(connection: &Connection, calls: impl FnOnce(&dyn Fn() -> bool) -> Result<T, ApiError>) -> Result<T, ApiError> {
    let started = Instant::now();
    calls(&|| connection.is_closed() || started.elapsed() > TIMEOUT)
}

pub(crate) fn table_path(connection: &Connection, project: &str, dataset: &str, table: &str) -> String {
    format!("{}/{}/tables/{}", connection.api.datasets(project), segment(dataset), segment(table))
}

/// The `Table` resource.
pub(crate) fn table(connection: &Connection, project: &str, dataset: &str, table: &str) -> Result<Value, ApiError> {
    bounded(connection, |cancelled| connection.api.read(&table_path(connection, project, dataset, table), SHORT, cancelled))
}

/// The declared primary key, which BigQuery does not enforce.
pub(crate) fn primary_key(table: &Value) -> Vec<String> {
    let columns = table["tableConstraints"]["primaryKey"]["columns"].as_array();
    columns.into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

pub(crate) fn fields(table: &Value) -> &[Value] {
    table["schema"]["fields"].as_array().map_or(&[], Vec::as_slice)
}

/// The column's type as a `CREATE TABLE` writes it, with the length or precision it was declared with.
fn declared(field: &Value) -> String {
    let limit = |name: &str| field[name].as_str().filter(|limit| !limit.is_empty() && *limit != "0");
    let ty = Ty::of(field);
    let element = match &ty {
        Ty::Array(element) => element.as_ref(),
        other => other,
    };
    let parameters = match element {
        Ty::String | Ty::Bytes => limit("maxLength").map(str::to_owned),
        Ty::Numeric | Ty::BigNumeric => limit("precision").map(|precision| match limit("scale") {
            Some(scale) => format!("{precision}, {scale}"),
            None => precision.to_owned(),
        }),
        _ => None,
    };
    let Some(parameters) = parameters else {
        return ty.name();
    };
    let element = format!("{}({parameters})", element.name());
    match ty {
        Ty::Array(_) => format!("ARRAY<{element}>"),
        _ => element,
    }
}

/// The columns of a `Table`, in order.
pub(crate) fn columns(table: &Value) -> Vec<TableColumn> {
    let key = primary_key(table);
    let text = |field: &Value, name: &str| field[name].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    fields(table)
        .iter()
        .map(|field| {
            let name = field["name"].as_str().unwrap_or_default().to_owned();
            TableColumn {
                primary_key: key.contains(&name),
                name,
                data_type: declared(field),
                nullable: !matches!(field["mode"].as_str(), Some("REQUIRED" | "REPEATED")),
                default_expression: text(field, "defaultValueExpression"),
                is_generated: Some(field["generatedColumn"].is_object()),
                auto_increment: Some(false),
                comment: text(field, "description"),
                attributes: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_column_says_what_it_was_declared_as() {
        let table = json!({
            "schema": {"fields": [
                {"name": "id", "type": "INTEGER", "mode": "REQUIRED", "description": "the key"},
                {"name": "code", "type": "STRING", "maxLength": "10", "defaultValueExpression": "'x'"},
                {"name": "prices", "type": "NUMERIC", "mode": "REPEATED", "precision": "10", "scale": "2"},
                {"name": "doc", "type": "RECORD", "fields": [{"name": "a", "type": "INTEGER"}, {"name": "b", "type": "STRING", "mode": "REPEATED"}]},
                {"name": "made", "type": "STRING", "generatedColumn": {"generatedMode": "GENERATED_ALWAYS"}},
            ]},
            "tableConstraints": {"primaryKey": {"columns": ["id"]}},
        });
        let columns = columns(&table);
        let types: Vec<&str> = columns.iter().map(|column| column.data_type.as_str()).collect();
        assert_eq!(types, ["INT64", "STRING(10)", "ARRAY<NUMERIC(10, 2)>", "STRUCT<a INT64, b ARRAY<STRING>>", "STRING"]);
        assert_eq!((columns[0].primary_key, columns[0].nullable, columns[0].comment.as_deref()), (true, false, Some("the key")));
        assert_eq!((columns[1].nullable, columns[1].default_expression.as_deref()), (true, Some("'x'")));
        assert_eq!((columns[2].nullable, columns[4].is_generated), (false, Some(true)));
    }
}
