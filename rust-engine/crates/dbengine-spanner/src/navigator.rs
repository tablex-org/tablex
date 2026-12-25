//! `dbengine_list_nav_nodes`: the database -> schemas -> objects -> columns.
//!
//! | request                                        | lists                                     |
//! |------------------------------------------------|-------------------------------------------|
//! | no `database`                                  | the connection's one database             |
//! | `database`                                     | its schemas, system ones marked           |
//! | `database` + `schema`                          | tables and views                          |
//! | `database` + `schema` + `kind: "sequence"`     | sequences (other kinds: an empty page)    |
//! | `database` + `schema` + `object`               | columns of that table or view             |
//!
//! GoogleSQL's default schema has no name: its node is labelled `(default)` and carries
//! `"schema": ""`, which is a schema (the key is what counts); PostgreSQL's is `public`.
//! `payload.filter` is a case-insensitive substring of object names. Indexes are in
//! `describe_object`; change streams have no node kind in the host.

use crate::api::Area;
use crate::catalog::{self, text};
use crate::dialect::Dialect;
use crate::Connection;
use engine_driver_kit::api::sql::{SchemaObjectKind, SqlColumnNode, SqlObjectRef, TableColumn};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use serde_json::{json, Value};

pub(crate) const NAVIGATOR_KINDS: [&str; 6] = ["database", "schema", "table", "view", "sequence", "column"];
const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

/// The schemas that hold the system's own views.
pub(crate) fn is_system_schema(name: &str) -> bool {
    ["INFORMATION_SCHEMA", "SPANNER_SYS", "PG_CATALOG"].iter().any(|system| name.eq_ignore_ascii_case(system))
}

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

fn schema_node(database: &str, schema: &str) -> NavigatorNode {
    let label = if schema.is_empty() { "(default)" } else { schema };
    let mut payload = json!({ "database": database, "schema": schema });
    let system = is_system_schema(schema);
    if system {
        payload["system"] = true.into();
    }
    let mut node = node("schema", format!("schema:{database}:{schema}"), label, payload, true, &["refresh"]);
    node.subtitle = system.then(|| "system".to_owned());
    node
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
    request.payload.as_ref()?.get(key)?.as_str()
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

/// `nodes` cut to the page, with the cursor of the next one.
fn page_of(mut nodes: Vec<NavigatorNode>, offset: u64, limit: u64) -> NavigatorPage {
    let total = nodes.len() as u64;
    nodes.truncate(usize::try_from(offset.saturating_add(limit)).unwrap_or(usize::MAX));
    nodes.drain(..nodes.len().min(usize::try_from(offset).unwrap_or(usize::MAX)));
    let next_cursor = (offset + limit < total).then(|| (offset + limit).to_string());
    NavigatorPage { nodes, next_cursor }
}

fn objects(
    connection: &Connection,
    database: &str,
    schema: &str,
    request: &NavigatorRequest,
    (offset, limit): (u64, u64),
) -> Result<NavigatorPage, BackendError> {
    let kind = payload_str(request, "kind").filter(|kind| !kind.is_empty());
    let kind = match kind {
        None => None,
        Some(name) => Some(SchemaObjectKind::parse(name).ok_or_else(|| bad_request(format!("unknown object kind `{name}`")))?),
    };
    let google = connection.dialect == Dialect::Google;
    let (select, from, name_column, schema_column) = match kind {
        None => ("table_name, table_type, parent_table_name", "information_schema.tables", "table_name", "table_schema"),
        Some(SchemaObjectKind::Sequence) if google => ("name", "information_schema.sequences", "name", "`schema`"),
        Some(SchemaObjectKind::Sequence) => ("sequence_name", "information_schema.sequences", "sequence_name", "sequence_schema"),
        // Nothing else the host lists exists here.
        Some(_) => return Ok(NavigatorPage { nodes: Vec::new(), next_cursor: None }),
    };
    let filter = payload_str(request, "filter").filter(|filter| !filter.is_empty());
    let mut sql = format!("SELECT {select} FROM {from} WHERE {schema_column} = @p1");
    let mut params = vec![schema];
    if let Some(filter) = filter {
        sql.push_str(&format!(" AND strpos(lower({name_column}), lower(@p2)) > 0"));
        params.push(filter);
    }
    // One more row than the page tells whether there is another.
    sql.push_str(&format!(" ORDER BY {name_column} LIMIT {} OFFSET {offset}", limit + 1));
    let mut rows = catalog::rows(connection, Area::Navigator, &sql, &params)?;
    let next_cursor = (rows.len() as u64 > limit).then(|| (offset + limit).to_string());
    rows.truncate(limit as usize);
    let nodes = rows
        .iter()
        .map(|row| {
            let name = text(row, 0).unwrap_or_default();
            if kind.is_some() {
                let payload = json!({ "database": database, "schema": schema, "kind": "sequence", "name": name });
                let id = format!("sequence:{database}:{schema}:{name}");
                return node("sequence", id, name, payload, false, &["describe"]);
            }
            let kind = if text(row, 1) == Some("VIEW") { "view" } else { "table" };
            let mut node = object_node(database, schema, kind, name);
            node.subtitle = text(row, 2).filter(|parent| !parent.is_empty()).map(|parent| format!("in {parent}"));
            node
        })
        .collect();
    Ok(NavigatorPage { nodes, next_cursor })
}

pub(crate) fn list_nav_nodes(connection: &Connection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
    connection.check_open(Area::Navigator)?;
    let database = request
        .database
        .as_deref()
        .or_else(|| payload_str(request, "database"))
        .filter(|database| !database.is_empty());
    let page = window(request)?;
    let own = connection.database.as_str();
    let Some(database) = database else {
        let payload = json!({ "database": own });
        let database = node("database", format!("database:{own}"), own, payload, true, &["refresh"]);
        return Ok(page_of(vec![database], page.0, page.1));
    };
    if database != own {
        return Err(bad_request("a Spanner connection is one database"));
    }
    let schema = payload_str(request, "schema");
    let object = payload_str(request, "object").filter(|object| !object.is_empty());
    match (schema, object) {
        (None, None) => {
            let rows = catalog::rows(connection, Area::Navigator, "SELECT schema_name FROM information_schema.schemata", &[])?;
            let mut names: Vec<&str> = rows.iter().filter_map(|row| text(row, 0)).collect();
            let default = connection.dialect.default_schema();
            names.sort_by_key(|name| (is_system_schema(name), *name != default, *name));
            Ok(page_of(names.into_iter().map(|schema| schema_node(own, schema)).collect(), page.0, page.1))
        }
        (Some(schema), None) => objects(connection, own, schema, request, page),
        (schema, Some(object)) => {
            let schema = schema.unwrap_or_else(|| connection.dialect.default_schema());
            let key = catalog::primary_key(connection, Area::Navigator, schema, object)?;
            let columns = catalog::columns(connection, Area::Navigator, schema, object, &key)?;
            let nodes = columns.into_iter().map(|column| column_node(own, schema, object, column)).collect();
            Ok(page_of(nodes, page.0, page.1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_are_marked_and_named() {
        let node = schema_node("db", "");
        assert_eq!((node.label.as_str(), node.payload["schema"].as_str()), ("(default)", Some("")));
        assert_eq!(node.subtitle, None);
        for system in ["INFORMATION_SCHEMA", "SPANNER_SYS", "information_schema", "pg_catalog", "spanner_sys"] {
            let node = schema_node("db", system);
            assert_eq!((node.subtitle.as_deref(), node.payload["system"].as_bool()), (Some("system"), Some(true)), "{system}");
        }
    }

    #[test]
    fn pages_are_cut_by_offset() {
        let nodes = |count: usize| (0..count).map(|n| schema_node("db", &n.to_string())).collect::<Vec<_>>();
        let page = page_of(nodes(5), 1, 2);
        assert_eq!((page.nodes.len(), page.nodes[0].label.as_str(), page.next_cursor.as_deref()), (2, "1", Some("3")));
        let page = page_of(nodes(3), 2, 2);
        assert_eq!((page.nodes.len(), page.next_cursor), (1, None));
        assert_eq!(page_of(nodes(3), 9, 2).nodes.len(), 0);
    }
}
