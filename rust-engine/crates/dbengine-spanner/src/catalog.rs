//! Reads of `INFORMATION_SCHEMA` (both dialects have it) and the columns of a table, for the
//! navigator, `describe_object` and the mutations.
//!
//! Each is a single-use read-only query of its own: none waits behind a user's statement, and each
//! is given up after [`TIMEOUT`] or when the connection closes.

use crate::api::{ApiError, Area};
use crate::dialect::Dialect;
use crate::Connection;
use engine_driver_kit::api::sql::TableColumn;
use engine_driver_kit::BackendError;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(60);

/// A cell that may be NULL.
pub(crate) fn text(row: &[Value], at: usize) -> Option<&str> {
    row.get(at).and_then(Value::as_str)
}

/// GoogleSQL answers with a boolean where PostgreSQL answers `YES`.
pub(crate) fn yes(row: &[Value], at: usize) -> bool {
    matches!(row.get(at), Some(Value::Bool(true))) || text(row, at).is_some_and(|text| text.eq_ignore_ascii_case("YES"))
}

/// The rows of `sql`, whose parameters are written `@p1`, `@p2` ... and are all strings.
pub(crate) fn rows(connection: &Connection, area: Area, sql: &str, params: &[&str]) -> Result<Vec<Vec<Value>>, BackendError> {
    let mut body = json!({ "sql": sql, "transaction": { "singleUse": { "readOnly": { "strong": true } } } });
    if connection.dialect == Dialect::Postgres {
        body["sql"] = sql.replace("@p", "$").into();
    }
    for (index, value) in params.iter().enumerate() {
        let name = format!("p{}", index + 1);
        body["params"][&name] = (*value).into();
        body["paramTypes"][&name] = json!({ "code": "STRING" });
    }
    let started = Instant::now();
    let cancelled = || connection.is_closed() || started.elapsed() > TIMEOUT;
    let api = &connection.api;
    let failed = |error: ApiError| {
        if connection.is_closed() {
            area.error("not_connected", "connection closed")
        } else if error.cancelled() {
            area.error("failed", "the database did not answer in time").retryable()
        } else {
            error.into_backend(area)
        }
    };
    let mut stream =
        api.in_session(&cancelled, |session| api.execute(session, &body, &cancelled)).map_err(failed)?;
    let mut values = Vec::new();
    while let Some(part) = stream.next(&cancelled).map_err(failed)? {
        values.extend(part);
    }
    let width = stream.summary().metadata["rowType"]["fields"].as_array().map_or(0, Vec::len);
    if width == 0 || values.len() % width != 0 {
        return Err(area.error("failed", "the database's catalog answered with rows that are not whole"));
    }
    let mut rows = Vec::with_capacity(values.len() / width);
    let mut values = values.into_iter();
    while values.len() > 0 {
        rows.push(values.by_ref().take(width).collect());
    }
    Ok(rows)
}

/// The names of the primary key columns, in key order, with `DESC` where it is.
pub(crate) fn primary_key(connection: &Connection, area: Area, schema: &str, table: &str) -> Result<Vec<(String, bool)>, BackendError> {
    let found = rows(
        connection,
        area,
        "SELECT column_name, column_ordering FROM information_schema.index_columns \
         WHERE table_schema = @p1 AND table_name = @p2 AND index_type = 'PRIMARY_KEY' ORDER BY ordinal_position",
        &[schema, table],
    )?;
    Ok(found
        .iter()
        .map(|row| (text(row, 0).unwrap_or_default().to_owned(), text(row, 1).is_some_and(|order| order.starts_with("DESC"))))
        .collect())
}

/// The columns of a table or view, in order.
pub(crate) fn columns(
    connection: &Connection,
    area: Area,
    schema: &str,
    table: &str,
    key: &[(String, bool)],
) -> Result<Vec<TableColumn>, BackendError> {
    let found = rows(
        connection,
        area,
        "SELECT column_name, spanner_type, is_nullable, column_default, is_generated, is_identity \
         FROM information_schema.columns WHERE table_schema = @p1 AND table_name = @p2 ORDER BY ordinal_position",
        &[schema, table],
    )?;
    Ok(found
        .iter()
        .map(|row| {
            let name = text(row, 0).unwrap_or_default().to_owned();
            TableColumn {
                primary_key: key.iter().any(|(column, _)| *column == name),
                name,
                data_type: text(row, 1).unwrap_or_default().to_owned(),
                nullable: yes(row, 2),
                default_expression: text(row, 3).filter(|default| !default.is_empty()).map(str::to_owned),
                is_generated: Some(text(row, 4) == Some("ALWAYS")),
                auto_increment: yes(row, 5).then_some(true),
                comment: None,
                attributes: None,
            }
        })
        .collect())
}
