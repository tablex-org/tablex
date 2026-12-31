//! `dbengine_list_nav_nodes`: the projects -> datasets -> objects -> columns.
//!
//! | request                                        | lists                                     |
//! |------------------------------------------------|-------------------------------------------|
//! | no `database`                                  | the connection's project, then the others its address names |
//! | `database`                                     | its datasets, as schemas                  |
//! | `database` + `schema`                          | tables, views and materialized views      |
//! | `database` + `schema` + `kind`                 | materialized views, functions, procedures (other kinds: an empty page) |
//! | `database` + `schema` + `object`               | columns of that table or view             |
//!
//! Every list is read to its last page, then sorted and cut here. `payload.filter` is a case-insensitive substring of
//! object names.

use crate::api::{segment, Area};
use crate::catalog;
use crate::Connection;
use engine_driver_kit::api::sql::{SchemaObjectKind, SchemaObjectRef, SqlColumnNode, SqlObjectRef, TableColumn};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};

pub(crate) const NAVIGATOR_KINDS: [&str; 8] =
    ["database", "schema", "table", "view", "materialized_view", "function", "procedure", "column"];
const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("navigator.bad_request", message)
}

fn node(kind: &str, id: String, label: &str, payload: Value, has_children: bool, actions: &[&str]) -> NavigatorNode {
    NavigatorNode {
        id,
        kind: kind.into(),
        label: label.into(),
        subtitle: None,
        icon: Some(kind.into()),
        has_children,
        payload,
        actions: actions.iter().map(|action| (*action).to_owned()).collect(),
    }
}

fn object_node(database: &str, schema: &str, kind: &str, name: &str) -> NavigatorNode {
    let payload = SqlObjectRef { database: Some(database.to_owned()), schema: Some(schema.to_owned()), object: name.to_owned() };
    node(
        kind,
        format!("{kind}:{database}:{schema}:{name}"),
        name,
        serde_json::to_value(payload).unwrap_or(Value::Null),
        true,
        &["open_query", "describe", "refresh"],
    )
}

fn routine_node(database: &str, schema: &str, kind: SchemaObjectKind, name: &str) -> NavigatorNode {
    let payload = SchemaObjectRef {
        database: Some(database.to_owned()),
        schema: Some(schema.to_owned()),
        kind,
        name: name.to_owned(),
        arguments: None,
        table: None,
        identity: None,
    };
    let kind = kind.as_str();
    let id = format!("{kind}:{database}:{schema}:{name}");
    node(kind, id, name, serde_json::to_value(payload).unwrap_or(Value::Null), false, &["describe"])
}

fn column_node(database: &str, schema: &str, object: &str, details: TableColumn) -> NavigatorNode {
    let payload = SqlColumnNode {
        object: SqlObjectRef { database: Some(database.to_owned()), schema: Some(schema.to_owned()), object: object.to_owned() },
        column: details.name.clone(),
        details: details.clone(),
    };
    let id = format!("column:{database}:{schema}:{object}:{}", details.name);
    let mut node = node("column", id, &details.name, serde_json::to_value(payload).unwrap_or(Value::Null), false, &[]);
    node.subtitle = Some(details.data_type);
    node
}

fn payload_str<'a>(request: &'a NavigatorRequest, key: &str) -> Option<&'a str> {
    request.payload.as_ref()?.get(key)?.as_str().filter(|value| !value.is_empty())
}

/// `(offset, limit)` of the requested page.
fn window(request: &NavigatorRequest) -> Result<(u64, u64), BackendError> {
    let offset = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        None => 0,
        Some(cursor) => cursor.parse::<u32>().map_err(|_| bad_request("invalid navigator cursor"))?.into(),
    };
    let limit = match request.limit {
        0 => DEFAULT_PAGE,
        limit => limit.min(MAX_PAGE),
    };
    Ok((offset, limit))
}

/// `items` cut to the page, with the cursor of the next one.
fn page_of<T>(mut items: Vec<T>, (offset, limit): (u64, u64), node: impl Fn(T) -> NavigatorNode) -> NavigatorPage {
    let total = items.len() as u64;
    items.truncate(usize::try_from(offset.saturating_add(limit)).unwrap_or(usize::MAX));
    items.drain(..items.len().min(usize::try_from(offset).unwrap_or(usize::MAX)));
    let next_cursor = (offset + limit < total).then(|| (offset + limit).to_string());
    NavigatorPage { nodes: items.into_iter().map(node).collect(), next_cursor }
}

/// Every item of the list at `path`, as `(name, the type it says)`, filtered by name and sorted.
fn listed(
    connection: &Connection,
    path: &str,
    items: &str,
    (reference, id, kind): (&str, &str, &str),
    filter: Option<&str>,
) -> Result<Vec<(String, String)>, BackendError> {
    let found = catalog::bounded(connection, |cancelled| connection.api.list(path, &[], items, cancelled))
        .map_err(|error| catalog::failed(connection, Area::Navigator, error))?;
    let filter = filter.map(str::to_lowercase);
    let mut names: Vec<(String, String)> = found
        .iter()
        .filter_map(|item| Some((item[reference][id].as_str()?.to_owned(), item[kind].as_str().unwrap_or_default().to_owned())))
        .filter(|(name, _)| filter.as_deref().is_none_or(|filter| name.to_lowercase().contains(filter)))
        .collect();
    names.sort();
    Ok(names)
}

fn objects(
    connection: &Connection,
    database: &str,
    schema: &str,
    request: &NavigatorRequest,
    page: (u64, u64),
) -> Result<NavigatorPage, BackendError> {
    let kind = match payload_str(request, "kind") {
        None => None,
        Some(name) => Some(SchemaObjectKind::parse(name).ok_or_else(|| bad_request(format!("unknown object kind `{name}`")))?),
    };
    let filter = payload_str(request, "filter");
    let dataset = format!("{}/{}", connection.api.datasets(database), segment(schema));
    match kind {
        None | Some(SchemaObjectKind::MaterializedView) => {
            let path = format!("{dataset}/tables");
            let mut found = listed(connection, &path, "tables", ("tableReference", "tableId", "type"), filter)?;
            if kind.is_some() {
                found.retain(|(_, kind)| kind == "MATERIALIZED_VIEW");
            }
            Ok(page_of(found, page, |(name, kind)| {
                let kind = match kind.as_str() {
                    "VIEW" => "view",
                    "MATERIALIZED_VIEW" => "materialized_view",
                    _ => "table",
                };
                object_node(database, schema, kind, &name)
            }))
        }
        Some(kind @ (SchemaObjectKind::Function | SchemaObjectKind::Procedure)) => {
            let path = format!("{dataset}/routines");
            let mut found = listed(connection, &path, "routines", ("routineReference", "routineId", "routineType"), filter)?;
            // Scalar, table and aggregate functions are all functions.
            found.retain(|(_, routine)| (routine == "PROCEDURE") == (kind == SchemaObjectKind::Procedure));
            Ok(page_of(found, page, |(name, _)| routine_node(database, schema, kind, &name)))
        }
        // Nothing else the host lists exists here.
        Some(_) => Ok(NavigatorPage { nodes: Vec::new(), next_cursor: None }),
    }
}

pub(crate) fn list_nav_nodes(connection: &Connection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
    connection.check_open(Area::Navigator)?;
    let database = request
        .database
        .as_deref()
        .filter(|database| !database.is_empty())
        .or_else(|| payload_str(request, "database"));
    let page = window(request)?;
    let Some(database) = database else {
        let projects: Vec<&str> = std::iter::once(&connection.api.project).chain(&connection.others).map(String::as_str).collect();
        return Ok(page_of(projects, page, |project| {
            node("database", format!("database:{project}"), project, json!({ "database": project }), true, &["refresh"])
        }));
    };
    let project = connection.project(Some(database)).map_err(bad_request)?;
    let schema = payload_str(request, "schema");
    let object = payload_str(request, "object");
    match (schema, object) {
        (None, None) => {
            let found = listed(connection, &connection.api.datasets(project), "datasets", ("datasetReference", "datasetId", "kind"), None)?;
            Ok(page_of(found, page, |(name, _)| {
                let payload = json!({ "database": project, "schema": name });
                node("schema", format!("schema:{project}:{name}"), &name, payload, true, &["refresh"])
            }))
        }
        (Some(schema), None) => objects(connection, project, schema, request, page),
        (Some(schema), Some(object)) => {
            let table = catalog::table(connection, project, schema, object).map_err(|error| catalog::failed(connection, Area::Navigator, error))?;
            Ok(page_of(catalog::columns(&table), page, |column| column_node(project, schema, object, column)))
        }
        (None, Some(_)) => Err(bad_request("an object parent needs its dataset")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_cut_by_offset() {
        let cut = |count: u64, offset: u64| {
            let page = page_of((0..count).collect(), (offset, 2), |n| object_node("p", "d", "table", &n.to_string()));
            (page.nodes.iter().map(|node| node.label.clone()).collect::<Vec<_>>().join(","), page.next_cursor)
        };
        assert_eq!(cut(5, 1), ("1,2".to_owned(), Some("3".to_owned())));
        assert_eq!(cut(3, 2), ("2".to_owned(), None));
        assert_eq!(cut(3, 9), (String::new(), None));
    }
}
