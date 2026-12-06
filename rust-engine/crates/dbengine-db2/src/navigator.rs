//! `dbengine_list_nav_nodes`: database -> schemas -> objects -> columns.
//!
//! A Db2 connection is to one database: the `database` level is that database, and the schemas
//! under it are the ones `SYSCAT.SCHEMATA` lists. The level is chosen from the parent node's
//! `payload` (the host echoes it back in `NavigatorRequest.payload`; `NavigatorRequest.database`
//! mirrors `payload.database`):
//!
//! | request                              | lists                                  |
//! |--------------------------------------|----------------------------------------|
//! | no `database`                        | the database                           |
//! | `database`                           | schemas                                |
//! | `database` + `schema`                | tables, views and aliases              |
//! | `database` + `schema` + `kind`       | the objects of one `SchemaObjectKind`  |
//! | `database` + `schema` + `object`     | columns of that object                 |
//! | `database` + `schema` + `columns: true` | the columns of every table and view of the schema |
//!
//! The schemas level leaves out the schemas the system owns (`OWNER = 'SYSIBM'`: `SYSCAT`, `SYSIBM`,
//! `NULLID`, `SYSTOOLS`, ...) but always lists the connection's current schema. Tables are the
//! base tables (`SYSCAT.TABLES.TYPE = 'T'`), views (`V`) and aliases (`A`); `payload.filter` is a
//! case-insensitive literal substring of object names (`LOCATE`, so `_` and `%` are literal).
//! `kind` lists materialized query tables (`S`), functions, procedures, triggers or sequences (the
//! sequences of identity columns are the column's, not listed); types, packages and events have
//! no listing here and answer an empty page. Indexes are part of the table's description
//! (`describe_object`), not nodes of their own.
//!
//! Paging: `limit` (0 = 500, at most 5000) and an opaque `cursor` (the next offset); objects are
//! paged in SQL (`OFFSET`/`FETCH`), the other levels slice their small result.
//!
//! Node kinds (also advertised as `navigator_kinds`): `database`, `schema`, `table`, `view`,
//! `materialized_view`, `alias`, `function`, `procedure`, `trigger`, `sequence`, `column`.
//! Payloads follow the shared SQL contract.

use crate::catalog::{self, current_database};
use crate::conn::{lit, rows, text, Area, Db2Connection};
use engine_driver_kit::api::sql::{
    parse_schema_columns_cursor, schema_columns_cursor, SchemaObjectKind, SchemaObjectRef, SqlColumnNode, SqlObjectRef,
};
use engine_driver_kit::api::{NavigatorNode, NavigatorPage, NavigatorRequest};
use engine_driver_kit::BackendError;
use engine_drda::Connection;
use serde_json::{json, Value};

pub(crate) const NAVIGATOR_KINDS: [&str; 11] = [
    "database",
    "schema",
    "table",
    "view",
    "materialized_view",
    "alias",
    "function",
    "procedure",
    "trigger",
    "sequence",
    "column",
];

const DEFAULT_PAGE: u64 = 500;
const MAX_PAGE: u64 = 5000;

#[derive(Debug, PartialEq, Eq)]
enum Level<'a> {
    Databases,
    Schemas {
        database: &'a str,
    },
    Objects {
        database: &'a str,
        schema: &'a str,
        filter: Option<&'a str>,
        kind: Option<SchemaObjectKind>,
    },
    Columns {
        database: &'a str,
        schema: &'a str,
        object: &'a str,
    },
    /// The columns of every table and view of the schema.
    SchemaColumns {
        database: &'a str,
        schema: &'a str,
    },
}

fn payload_str<'a>(request: &'a NavigatorRequest, key: &str) -> Option<&'a str> {
    request
        .payload
        .as_ref()?
        .get(key)?
        .as_str()
        .filter(|value| !value.is_empty())
}

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("navigator.bad_request", message)
}

fn level(request: &NavigatorRequest) -> Result<Level<'_>, BackendError> {
    let database = request
        .database
        .as_deref()
        .filter(|database| !database.is_empty())
        .or_else(|| payload_str(request, "database"))
        .or_else(|| {
            request
                .parent
                .as_deref()
                .and_then(|parent| parent.strip_prefix("database:"))
        });
    let schema = payload_str(request, "schema");
    let object = payload_str(request, "object");
    Ok(match (database, schema, object) {
        (None, None, None) => Level::Databases,
        (Some(database), None, _) => Level::Schemas { database },
        (Some(database), Some(schema), None)
            if request.payload.as_ref().and_then(|payload| payload.get("columns")) == Some(&Value::Bool(true)) =>
        {
            Level::SchemaColumns { database, schema }
        }
        (Some(database), Some(schema), None) => Level::Objects {
            database,
            schema,
            filter: payload_str(request, "filter"),
            kind: match payload_str(request, "kind") {
                None => None,
                Some(name) => Some(
                    SchemaObjectKind::parse(name)
                        .ok_or_else(|| bad_request(format!("unknown object kind `{name}`")))?,
                ),
            },
        },
        (Some(database), Some(schema), Some(object)) => Level::Columns {
            database,
            schema,
            object,
        },
        _ => return Err(bad_request("a schema or object parent needs its database")),
    })
}

/// `(offset, limit)` of the requested page.
fn window(request: &NavigatorRequest) -> Result<(usize, usize), BackendError> {
    let offset = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        None => 0,
        Some(cursor) => cursor
            .parse::<usize>()
            .map_err(|_| bad_request("invalid navigator cursor"))?,
    };
    let limit = match request.limit {
        0 => DEFAULT_PAGE,
        limit => limit.min(MAX_PAGE),
    };
    Ok((offset, limit as usize))
}

fn page_of<T>(items: Vec<T>, offset: usize, limit: usize) -> (Vec<T>, Option<String>) {
    let total = items.len();
    let page: Vec<T> = items.into_iter().skip(offset).take(limit).collect();
    let next = (offset + page.len() < total).then(|| (offset + page.len()).to_string());
    (page, next)
}

pub(crate) fn list_nav_nodes(connection: &Db2Connection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
    let level = level(request)?;
    if let Level::SchemaColumns { database, schema } = level {
        return schema_columns_page(connection, request, database, schema);
    }
    let (offset, limit) = window(request)?;
    // On the metadata session: never behind a running user query.
    connection.with_meta(Area::Navigator, |conn| match level {
        Level::SchemaColumns { .. } => Err(bad_request("schema columns are answered before the page window")),
        Level::Databases => {
            let name = current_database(conn, Area::Navigator)?;
            Ok(NavigatorPage {
                nodes: vec![database_node(&name)],
                next_cursor: None,
            })
        }
        Level::Schemas { database } => {
            let found = rows(
                conn,
                Area::Navigator,
                "SELECT schemaname FROM syscat.schemata \
                 WHERE owner <> 'SYSIBM' OR schemaname = CURRENT SCHEMA ORDER BY schemaname",
            )?;
            let names: Vec<String> = found.iter().map(|row| text(row, 0)).collect();
            let (page, next_cursor) = page_of(names, offset, limit);
            Ok(NavigatorPage {
                nodes: page.iter().map(|schema| schema_node(database, schema)).collect(),
                next_cursor,
            })
        }
        Level::Objects {
            database,
            schema,
            filter,
            kind,
        } => objects(conn, database, schema, filter, kind, offset, limit),
        Level::Columns {
            database,
            schema,
            object,
        } => {
            // The names as the catalog spells them, so a payload echoed back finds its object.
            let (owner, name, columns) = match catalog::resolve(conn, Area::Navigator, Some(schema), object)? {
                Some(found) => {
                    let columns = catalog::object_columns(conn, Area::Navigator, &found)?;
                    (found.schema, found.name, columns)
                }
                None => (schema.to_owned(), object.to_owned(), Vec::new()),
            };
            let (page, next_cursor) = page_of(columns, offset, limit);
            Ok(NavigatorPage {
                nodes: page
                    .into_iter()
                    .map(|column| column_node(database, &owner, &name, &column))
                    .collect(),
                next_cursor,
            })
        }
    })
}

/// One page of the schema's columns; one extra row tells whether another page exists.
fn schema_columns_page(
    connection: &Db2Connection,
    request: &NavigatorRequest,
    database: &str,
    schema: &str,
) -> Result<NavigatorPage, BackendError> {
    let limit = match request.limit {
        0 => DEFAULT_PAGE,
        limit => limit.min(MAX_PAGE),
    } as usize;
    let after = match request.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
        None => None,
        Some(cursor) => Some(parse_schema_columns_cursor(cursor).ok_or_else(|| bad_request("invalid navigator cursor"))?),
    };
    let (owner, mut found) = connection.with_meta(Area::Navigator, |conn| {
        let owner = catalog::resolve_schema(conn, Area::Navigator, Some(schema))?;
        let found = catalog::schema_columns(conn, Area::Navigator, &owner, after, limit + 1)?;
        Ok((owner, found))
    })?;
    let next_cursor = (found.len() > limit).then(|| {
        found.truncate(limit);
        let (table, colno, _) = &found[limit - 1];
        schema_columns_cursor(table, *colno)
    });
    Ok(NavigatorPage {
        nodes: found
            .iter()
            .map(|(table, _, column)| column_node(database, &owner, table, column))
            .collect(),
        next_cursor,
    })
}

/// How an object-level request selects: the statement lists `(name, extra)` of the schema.
fn objects(
    conn: &mut Connection,
    database: &str,
    schema: &str,
    filter: Option<&str>,
    kind: Option<SchemaObjectKind>,
    offset: usize,
    limit: usize,
) -> Result<NavigatorPage, BackendError> {
    let owner = catalog::resolve_schema(conn, Area::Navigator, Some(schema))?;
    let owner_literal = lit(&owner);
    // Kinds this server has no listing for answer an empty page.
    let (select, from, name, extra) = match kind {
        None => (
            "",
            format!("syscat.tables o WHERE o.tabschema = {owner_literal} AND o.type IN ('T', 'V', 'A')"),
            "o.tabname",
            "o.type",
        ),
        Some(SchemaObjectKind::MaterializedView) => (
            "",
            format!("syscat.tables o WHERE o.tabschema = {owner_literal} AND o.type = 'S'"),
            "o.tabname",
            "'S'",
        ),
        Some(SchemaObjectKind::Function) => (
            "DISTINCT ",
            format!("syscat.routines o WHERE o.routineschema = {owner_literal} AND o.routinetype = 'F'"),
            "o.routinename",
            "''",
        ),
        Some(SchemaObjectKind::Procedure) => (
            "DISTINCT ",
            format!("syscat.routines o WHERE o.routineschema = {owner_literal} AND o.routinetype = 'P'"),
            "o.routinename",
            "''",
        ),
        Some(SchemaObjectKind::Trigger) => (
            "",
            format!("syscat.triggers o WHERE o.trigschema = {owner_literal}"),
            "o.trigname",
            "o.tabname",
        ),
        Some(SchemaObjectKind::Sequence) => (
            "",
            format!("syscat.sequences o WHERE o.seqschema = {owner_literal} AND o.seqtype = 'S'"),
            "o.seqname",
            "''",
        ),
        Some(SchemaObjectKind::Type | SchemaObjectKind::Package | SchemaObjectKind::Event) => {
            return Ok(NavigatorPage {
                nodes: Vec::new(),
                next_cursor: None,
            })
        }
    };
    let mut sql = format!("SELECT {select}{name}, {extra} FROM {from}");
    if let Some(filter) = filter {
        sql.push_str(&format!(" AND LOCATE(UPPER({}), UPPER({name})) > 0", lit(filter)));
    }
    // One extra row tells whether another page exists.
    sql.push_str(&format!(" ORDER BY {name} OFFSET {offset} ROWS FETCH FIRST {} ROWS ONLY", limit + 1));
    let found = rows(conn, Area::Navigator, &sql)?;
    let mut nodes: Vec<NavigatorNode> = found
        .iter()
        .map(|row| {
            let (object, extra) = (text(row, 0), text(row, 1));
            match kind {
                None => object_node(
                    database,
                    &owner,
                    match extra.trim() {
                        "V" => "view",
                        "A" => "alias",
                        _ => "table",
                    },
                    &object,
                ),
                Some(SchemaObjectKind::MaterializedView) => object_node(database, &owner, "materialized_view", &object),
                Some(kind) => schema_object_node(
                    database,
                    &owner,
                    kind,
                    &object,
                    (kind == SchemaObjectKind::Trigger && !extra.is_empty()).then_some(extra.as_str()),
                ),
            }
        })
        .collect();
    let next_cursor = (nodes.len() > limit).then(|| (offset + limit).to_string());
    nodes.truncate(limit);
    Ok(NavigatorPage { nodes, next_cursor })
}

fn database_node(name: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("database:{name}"),
        kind: "database".into(),
        label: name.into(),
        subtitle: None,
        icon: Some("database".into()),
        has_children: true,
        payload: json!({ "database": name }),
        actions: vec!["refresh".into()],
    }
}

fn schema_node(database: &str, schema: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("schema:{database}:{schema}"),
        kind: "schema".into(),
        label: schema.into(),
        subtitle: None,
        icon: Some("schema".into()),
        has_children: true,
        payload: json!({ "database": database, "schema": schema }),
        actions: vec!["refresh".into()],
    }
}

fn object_ref(database: &str, schema: &str, object: &str) -> SqlObjectRef {
    SqlObjectRef {
        database: Some(database.to_owned()),
        schema: Some(schema.to_owned()),
        object: object.to_owned(),
    }
}

fn payload_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn object_node(database: &str, schema: &str, kind: &'static str, name: &str) -> NavigatorNode {
    NavigatorNode {
        id: format!("{kind}:{database}:{schema}:{name}"),
        kind: kind.into(),
        label: name.into(),
        subtitle: None,
        icon: Some(kind.into()),
        has_children: true,
        payload: payload_of(&object_ref(database, schema, name)),
        actions: vec!["open_query".into(), "describe".into(), "refresh".into()],
    }
}

fn schema_object_node(
    database: &str,
    schema: &str,
    kind: SchemaObjectKind,
    name: &str,
    table: Option<&str>,
) -> NavigatorNode {
    let reference = SchemaObjectRef {
        database: Some(database.to_owned()),
        schema: Some(schema.to_owned()),
        kind,
        name: name.to_owned(),
        arguments: None,
        table: table.map(str::to_owned),
        identity: None,
    };
    NavigatorNode {
        id: format!("{}:{database}:{schema}:{name}", kind.as_str()),
        kind: kind.as_str().into(),
        label: name.into(),
        subtitle: table.map(str::to_owned),
        icon: Some(kind.as_str().into()),
        has_children: false,
        payload: payload_of(&reference),
        actions: vec!["describe".into(), "refresh".into()],
    }
}

fn column_node(database: &str, schema: &str, object: &str, column: &catalog::ColumnInfo) -> NavigatorNode {
    let details = column.detail();
    let payload = SqlColumnNode {
        object: object_ref(database, schema, object),
        column: details.name.clone(),
        details: details.clone(),
    };
    NavigatorNode {
        id: format!("column:{database}:{schema}:{object}:{}", details.name),
        kind: "column".into(),
        icon: Some(if details.primary_key { "key" } else { "column" }.into()),
        label: details.name,
        subtitle: Some(details.data_type),
        has_children: false,
        payload: payload_of(&payload),
        actions: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(parent: Option<&str>, database: Option<&str>, payload: Option<Value>) -> NavigatorRequest {
        NavigatorRequest {
            parent: parent.map(String::from),
            database: database.map(String::from),
            payload,
            cursor: None,
            limit: 0,
        }
    }

    #[test]
    fn level_follows_the_parent_payload() {
        assert_eq!(level(&request(None, None, None)).unwrap(), Level::Databases);
        assert_eq!(
            level(&request(Some("database:TESTDB"), None, None)).unwrap(),
            Level::Schemas { database: "TESTDB" }
        );
        let schema = request(
            None,
            Some("TESTDB"),
            Some(json!({"database": "TESTDB", "schema": "APP", "filter": "emp", "kind": "sequence"})),
        );
        assert_eq!(
            level(&schema).unwrap(),
            Level::Objects {
                database: "TESTDB",
                schema: "APP",
                filter: Some("emp"),
                kind: Some(SchemaObjectKind::Sequence)
            }
        );
        let table = request(None, None, Some(json!({"database": "TESTDB", "schema": "APP", "object": "T"})));
        assert_eq!(
            level(&table).unwrap(),
            Level::Columns {
                database: "TESTDB",
                schema: "APP",
                object: "T"
            }
        );
        let all = request(None, Some("TESTDB"), Some(json!({"database": "TESTDB", "schema": "APP", "columns": true})));
        assert_eq!(level(&all).unwrap(), Level::SchemaColumns { database: "TESTDB", schema: "APP" });
        let one = request(None, Some("TESTDB"), Some(json!({"schema": "APP", "object": "T", "columns": true})));
        assert!(matches!(level(&one).unwrap(), Level::Columns { .. }));
        let unknown = request(None, Some("TESTDB"), Some(json!({"schema": "APP", "kind": "cluster"})));
        assert_eq!(level(&unknown).unwrap_err().code.as_deref(), Some("navigator.bad_request"));
        assert!(level(&request(None, None, Some(json!({"schema": "APP"})))).is_err());
    }

    #[test]
    fn paging_slices_and_the_window_validates_its_cursor() {
        let (page, next) = page_of(vec![1, 2, 3, 4, 5], 0, 2);
        assert_eq!((page, next.as_deref()), (vec![1, 2], Some("2")));
        let (page, next) = page_of(vec![1, 2, 3, 4, 5], 4, 2);
        assert_eq!((page, next), (vec![5], None));
        let mut request = request(None, None, None);
        assert_eq!(window(&request).unwrap(), (0, 500));
        request.limit = 1_000_000;
        request.cursor = Some("40".into());
        assert_eq!(window(&request).unwrap(), (40, 5000));
        request.cursor = Some("bogus".into());
        assert!(window(&request).is_err());
    }

    #[test]
    fn nodes_carry_reusable_payloads() {
        let node = object_node("TESTDB", "APP", "view", "V");
        assert_eq!(node.id, "view:TESTDB:APP:V");
        let reference: SqlObjectRef = serde_json::from_value(node.payload).unwrap();
        assert_eq!(reference, object_ref("TESTDB", "APP", "V"));
        let sequence = schema_object_node("TESTDB", "APP", SchemaObjectKind::Sequence, "SEQ", None);
        assert_eq!(sequence.kind, "sequence");
        let reference: SchemaObjectRef = serde_json::from_value(sequence.payload).unwrap();
        assert_eq!(reference.kind, SchemaObjectKind::Sequence);
        let trigger = schema_object_node("TESTDB", "APP", SchemaObjectKind::Trigger, "TRG", Some("T"));
        let reference: SchemaObjectRef = serde_json::from_value(trigger.payload).unwrap();
        assert_eq!(reference.table.as_deref(), Some("T"));
        let info = catalog::ColumnInfo {
            name: "ID".into(),
            data_type: "INTEGER".into(),
            base_type: "INTEGER".into(),
            nullable: false,
            primary_key: true,
            identity: true,
            generated: false,
            generated_kind: None,
            generated_text: None,
            default: None,
            comment: None,
            user_type: false,
        };
        let column = column_node("TESTDB", "APP", "T", &info);
        let payload: SqlColumnNode = serde_json::from_value(column.payload.clone()).unwrap();
        assert!(payload.details.primary_key && payload.details.auto_increment == Some(true));
        let echoed = request(Some(&column.id), None, Some(column.payload));
        assert_eq!(
            level(&echoed).unwrap(),
            Level::Columns {
                database: "TESTDB",
                schema: "APP",
                object: "T"
            }
        );
    }
}
