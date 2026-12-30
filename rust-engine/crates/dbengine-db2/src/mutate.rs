//! Mutations, using the shared SQL driver contract (`engine_driver_api::sql`): row changes by key
//! inside a transaction.
//!
//! | kind     | database | object | identity                                  | payload |
//! |----------|----------|--------|-------------------------------------------|---------|
//! | `insert` | -        | table  | `SqlTableIdentity` (`schema`, default the user's own) | one `SqlRowChange` with `op: "insert"` |
//! | `update` | -        | table  | same                                      | one `SqlRowChange`, `op: "update"`: `key` + changed `values` |
//! | `delete` | -        | table  | same                                      | one `SqlRowChange`, `op: "delete"`: `key` |
//! | `batch`  | -        | table  | same                                      | `SqlBatch`: ordered changes, one transaction |
//!
//! There is no `create_database`: a Db2 connection is to one database, which an administrator
//! creates with a command, not an SQL statement.
//!
//! A mutation is its own transaction, committed at the end; `batch` is all-or-nothing. When the
//! user opened a transaction (`BEGIN TRANSACTION`, `SAVEPOINT`) the mutation joins it through a
//! savepoint and rolls back to that savepoint on failure, never committing or rolling back the
//! user's work. If a rollback itself fails the connection is closed: the session may hold half a
//! change.
//!
//! Each change reports its row count; zero rows is `mutation.no_rows_affected`, more than one
//! `mutation.identity_not_unique`, and both roll everything back. A `null` key value matches SQL
//! NULL (`IS NULL`). The key is the columns the caller names (the primary key or a unique key the
//! app picked): a table without one is edited by the caller's own columns and refused with
//! `identity_not_unique` when they match several rows.
//!
//! A batch that asks for `report_inserted_keys` gets, per insert, the primary key columns the
//! insert left to the server (identity, defaults), read with `SELECT .. FROM FINAL TABLE (INSERT ..)`
//! as the text the column prints.
//!
//! Column and table names are found as the catalog prints them, else as a user types them
//! (`catalog::resolve`: `qty` for `QTY`). Values are JSON scalars written as typed literals (see
//! [`exec_params`]): booleans are `TRUE`/`FALSE` for a `BOOLEAN` column and 1 and 0 otherwise,
//! numbers their decimal text, strings strings, arrays and objects JSON text. The columns' types are
//! read first because binary columns (`BINARY`, `VARBINARY`, `BLOB`, `FOR BIT DATA`) take `0x` +
//! hex digits (anything else is `mutation.invalid_value`), temporal columns are written through
//! `CAST` from `YYYY-MM-DD hh:mm:ss[.fff]` (a `T` between date and time is read as a space),
//! `XML` through `XMLPARSE`, and user-defined types cannot be written through text
//! (`mutation.value_not_editable`).

use crate::catalog::{self, ColumnInfo};
use crate::conn::{Area, Db2Connection, Failure};
use crate::sql::push_ident;
use engine_drda::{Connection, Error as DrdaError, Value};
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp, SqlTableIdentity};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use serde_json::{Map, Value as Json};
use std::fmt::Write;

const SAVEPOINT: &str = "tablex_mutation";

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

fn invalid_value(column: &str, message: impl std::fmt::Display) -> BackendError {
    BackendError::with_code(codes::MUTATION_INVALID_VALUE, format!("column `{column}`: {message}"))
}

/// One parameter of a statement: the value and how it is typed. The statement text marks its place
/// with `?`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Param {
    Bool(bool),
    Int(i64),
    /// A number as a literal (digits, sign, point, exponent: checked).
    Number(String),
    Text(String),
    Bytes(Vec<u8>),
    /// A string written as `CAST('text' AS <type>)`.
    Cast(String, String),
    Xml(String),
}

impl Param {
    /// The SQL literal of the parameter.
    fn literal(&self) -> String {
        match self {
            Self::Bool(value) => if *value { "TRUE" } else { "FALSE" }.to_owned(),
            Self::Int(value) => value.to_string(),
            Self::Number(text) => text.clone(),
            Self::Text(text) => crate::conn::lit(text),
            Self::Bytes(bytes) => {
                let mut out = String::with_capacity(bytes.len() * 2 + 4);
                out.push_str("BX'");
                for byte in bytes {
                    let _ = write!(out, "{byte:02X}");
                }
                out.push('\'');
                out
            }
            Self::Cast(text, data_type) => format!("CAST({} AS {data_type})", crate::conn::lit(text)),
            Self::Xml(text) => format!("XMLPARSE(DOCUMENT {} PRESERVE WHITESPACE)", crate::conn::lit(text)),
        }
    }
}

/// Runs `sql` with the `?` markers filled by `params` and returns the rows it affected and, when it
/// returns a result set (`SELECT .. FROM FINAL TABLE (..)`), its rows as text.
///
/// This is the one place that sends a parameterized statement. The client has no bound parameters
/// yet, so the parameters are written into the text as escaped, typed literals (`Param::literal`:
/// quotes doubled, hex for binary, `CAST` for typed text). When it has, bind them here and drop
/// `splice`. A statement is at most 2 MB of text, which bounds a literal LOB value.
pub(crate) fn exec_params(
    conn: &mut Connection,
    sql: &str,
    params: &[Param],
) -> Result<(u64, Vec<Vec<String>>), DrdaError> {
    let text = splice(sql, params);
    let mut cursor = conn.query(&text)?;
    if cursor.columns().is_empty() {
        return Ok((cursor.rows_affected().unwrap_or(0), Vec::new()));
    }
    let mut found = Vec::new();
    cursor.for_each(|row| {
        found.push(
            row.iter()
                .map(|value| if matches!(value, Value::Null) { String::new() } else { value.to_string() })
                .collect(),
        );
    })?;
    Ok((found.len() as u64, found))
}

/// `sql` with each `?` outside a quoted name replaced by the literal of the next parameter.
fn splice(sql: &str, params: &[Param]) -> String {
    let mut out = String::with_capacity(sql.len() + params.len() * 8);
    let mut params = params.iter();
    let mut quoted = false;
    for ch in sql.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                out.push(ch);
            }
            '?' if !quoted => match params.next() {
                Some(param) => out.push_str(&param.literal()),
                None => out.push(ch),
            },
            _ => out.push(ch),
        }
    }
    out
}

fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    if digits.len() % 2 != 0 || !digits.is_ascii() {
        return None;
    }
    digits
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some((high * 16 + low) as u8)
        })
        .collect()
}

/// How a column takes its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Other,
    Number,
    Bool,
    Binary,
    Date,
    Time,
    Timestamp,
    Xml,
}

fn kind_of(column: Option<&ColumnInfo>) -> Kind {
    let Some(column) = column else { return Kind::Other };
    if column.data_type.ends_with("FOR BIT DATA") {
        return Kind::Binary;
    }
    match column.base_type.as_str() {
        "SMALLINT" | "INTEGER" | "BIGINT" | "DECIMAL" | "REAL" | "DOUBLE" | "DECFLOAT" => Kind::Number,
        "BOOLEAN" => Kind::Bool,
        "BINARY" | "VARBINARY" | "BLOB" => Kind::Binary,
        "DATE" => Kind::Date,
        "TIME" => Kind::Time,
        "TIMESTAMP" => Kind::Timestamp,
        "XML" => Kind::Xml,
        _ => Kind::Other,
    }
}

/// The text of a temporal value in the one form Db2 reads: a `T` between date and time is a space,
/// a trailing `Z` is dropped, a `DATE` keeps its date.
fn temporal_text(kind: Kind, text: &str) -> String {
    let mut text = text.trim().trim_end_matches('Z').trim_end().to_owned();
    if text.len() > 10 && text.is_char_boundary(10) && text.as_bytes()[10] == b'T' {
        text.replace_range(10..11, " ");
    }
    match kind {
        Kind::Date if text.len() > 10 && text.is_char_boundary(10) => text.truncate(10),
        Kind::Timestamp if text.len() == 10 => text.push_str(" 00:00:00"),
        _ => {}
    }
    text
}

/// `text` is a number written the way SQL reads it.
fn is_number(text: &str) -> bool {
    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    let mut digits = 0;
    let mut chars = body.chars().peekable();
    let mut seen_point = false;
    while let Some(ch) = chars.peek() {
        match ch {
            '0'..='9' => digits += 1,
            '.' if !seen_point => seen_point = true,
            _ => break,
        }
        chars.next();
    }
    if digits == 0 {
        return false;
    }
    match chars.next() {
        None => true,
        Some('e' | 'E') => {
            let exponent: String = chars.collect();
            let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(&exponent);
            !exponent.is_empty() && exponent.chars().all(|ch| ch.is_ascii_digit())
        }
        Some(_) => false,
    }
}

/// The parameter for `value` written to `column` (`None` when the table's columns are unknown).
fn to_param(value: &Json, name: &str, column: Option<&ColumnInfo>) -> Result<Param, BackendError> {
    if column.is_some_and(|column| column.user_type) {
        return Err(BackendError::with_code(
            codes::MUTATION_VALUE_NOT_EDITABLE,
            format!("column `{name}` ({}) cannot be written through text", column.map_or("", |c| c.data_type.as_str())),
        ));
    }
    let data_type = column.map_or(String::new(), |column| column.data_type.clone());
    match (kind_of(column), value) {
        (Kind::Binary, Json::String(text)) => {
            return parse_hex(text)
                .map(Param::Bytes)
                .ok_or_else(|| invalid_value(name, "a binary column takes `0x` followed by an even number of hex digits"))
        }
        (Kind::Binary, _) => return Err(invalid_value(name, "a binary column takes `0x` followed by hex digits")),
        (Kind::Xml, Json::String(text)) => return Ok(Param::Xml(text.clone())),
        (kind @ (Kind::Date | Kind::Time | Kind::Timestamp), Json::String(text)) => {
            return Ok(Param::Cast(temporal_text(kind, text), data_type))
        }
        (Kind::Bool, Json::Bool(flag)) => return Ok(Param::Bool(*flag)),
        (Kind::Bool, Json::String(text)) => return Ok(Param::Cast(text.trim().to_owned(), data_type)),
        (Kind::Number, Json::String(text)) => {
            let text = text.trim();
            if !is_number(text) {
                return Err(invalid_value(name, format!("`{text}` is not a number")));
            }
            return Ok(number(text, &data_type));
        }
        (Kind::Number, Json::Number(n)) => return Ok(number(&n.to_string(), &data_type)),
        _ => {}
    }
    Ok(match value {
        Json::Bool(flag) => Param::Int(i64::from(*flag)),
        Json::Number(number) => match number.as_i64() {
            Some(int) => Param::Int(int),
            None => Param::Number(number.to_string()),
        },
        Json::String(text) => Param::Text(text.clone()),
        other => Param::Text(other.to_string()),
    })
}

/// A number literal; one with an exponent is an approximate literal to SQL, so it goes through
/// `CAST` to keep the column's exactness (`DECIMAL`, `DECFLOAT`).
fn number(text: &str, data_type: &str) -> Param {
    if text.contains(['e', 'E']) && !data_type.is_empty() {
        Param::Cast(text.to_owned(), data_type.to_owned())
    } else {
        Param::Number(text.to_owned())
    }
}

/// One statement of a mutation: its text, parameters and what it must touch.
#[derive(Debug, PartialEq)]
pub(crate) struct Statement {
    pub sql: String,
    pub params: Vec<Param>,
    pub op: SqlRowOp,
    /// The primary key columns the insert leaves to the server, read back with `FINAL TABLE`.
    pub returning: Vec<String>,
}

/// The table's column called `name`: exactly, else the only one called so in upper case. `None`
/// when the table's columns are unknown (empty), an error when it has no such column.
fn find<'a>(columns: &'a [ColumnInfo], name: &str) -> Result<Option<&'a ColumnInfo>, BackendError> {
    if columns.is_empty() {
        return Ok(None);
    }
    columns
        .iter()
        .find(|column| column.name == name)
        .or_else(|| columns.iter().find(|column| column.name == name.to_uppercase()))
        .or_else(|| columns.iter().find(|column| column.name.eq_ignore_ascii_case(name)))
        .map(Some)
        .ok_or_else(|| bad_request(format!("the table has no column `{name}`")))
}

fn column_name(column: Option<&ColumnInfo>, name: &str) -> String {
    column.map_or_else(|| name.to_owned(), |column| column.name.clone())
}

/// The `WHERE` of a keyed change; a `null` key value is `IS NULL`.
fn push_where(
    sql: &mut String,
    params: &mut Vec<Param>,
    key: &Map<String, Json>,
    columns: &[ColumnInfo],
) -> Result<(), BackendError> {
    sql.push_str(" WHERE ");
    for (index, (name, value)) in key.iter().enumerate() {
        if index > 0 {
            sql.push_str(" AND ");
        }
        let column = find(columns, name)?;
        push_ident(sql, &column_name(column, name));
        if value.is_null() {
            sql.push_str(" IS NULL");
        } else {
            params.push(to_param(value, name, column)?);
            sql.push_str(" = ?");
        }
    }
    Ok(())
}

pub(crate) fn statement(
    change: &SqlRowChange,
    table: &str,
    columns: &[ColumnInfo],
    wants_keys: bool,
) -> Result<Statement, BackendError> {
    let mut sql = String::new();
    let mut params = Vec::new();
    let mut returning = Vec::new();
    match change.op {
        SqlRowOp::Insert => {
            sql.push_str("INSERT INTO ");
            sql.push_str(table);
            if change.values.is_empty() {
                // Db2 has no `DEFAULT VALUES`: the first column takes its default.
                let first = columns
                    .first()
                    .ok_or_else(|| bad_request("an insert without values needs the table's columns"))?;
                sql.push_str(" (");
                push_ident(&mut sql, &first.name);
                sql.push_str(") VALUES (DEFAULT)");
            } else {
                sql.push_str(" (");
                let mut values = String::new();
                for (index, (name, value)) in change.values.iter().enumerate() {
                    let column = find(columns, name)?;
                    if index > 0 {
                        sql.push_str(", ");
                        values.push_str(", ");
                    }
                    push_ident(&mut sql, &column_name(column, name));
                    if value.is_null() {
                        values.push_str("NULL");
                    } else {
                        params.push(to_param(value, name, column)?);
                        values.push('?');
                    }
                }
                let _ = write!(sql, ") VALUES ({values})");
            }
            if wants_keys {
                returning = columns
                    .iter()
                    .filter(|column| column.primary_key)
                    .filter(|column| !change.values.keys().any(|name| name.eq_ignore_ascii_case(&column.name)))
                    .map(|column| column.name.clone())
                    .collect();
                if !returning.is_empty() {
                    let mut list = String::new();
                    for (index, name) in returning.iter().enumerate() {
                        if index > 0 {
                            list.push_str(", ");
                        }
                        push_ident(&mut list, name);
                    }
                    sql = format!("SELECT {list} FROM FINAL TABLE ({sql})");
                }
            }
        }
        SqlRowOp::Update => {
            if change.key.is_empty() {
                return Err(bad_request("an update needs the row's key"));
            }
            if change.values.is_empty() {
                return Err(bad_request("an update needs at least one changed value"));
            }
            sql.push_str("UPDATE ");
            sql.push_str(table);
            sql.push_str(" SET ");
            for (index, (name, value)) in change.values.iter().enumerate() {
                let column = find(columns, name)?;
                if index > 0 {
                    sql.push_str(", ");
                }
                push_ident(&mut sql, &column_name(column, name));
                if value.is_null() {
                    sql.push_str(" = NULL");
                } else {
                    params.push(to_param(value, name, column)?);
                    sql.push_str(" = ?");
                }
            }
            push_where(&mut sql, &mut params, &change.key, columns)?;
        }
        SqlRowOp::Delete => {
            if change.key.is_empty() {
                return Err(bad_request("a delete needs the row's key"));
            }
            sql.push_str("DELETE FROM ");
            sql.push_str(table);
            push_where(&mut sql, &mut params, &change.key, columns)?;
        }
    }
    Ok(Statement {
        sql,
        params,
        op: change.op,
        returning,
    })
}

/// How one change's row count is judged: `None` when it is as the contract wants.
fn refusal(op: SqlRowOp, affected: u64) -> Option<(&'static str, &'static str)> {
    match (op, affected) {
        (_, 0) => Some((
            codes::MUTATION_NO_ROWS_AFFECTED,
            "the change affected no row (the row is gone, or the key matches none)",
        )),
        (SqlRowOp::Update | SqlRowOp::Delete, 2..) => Some((
            codes::MUTATION_IDENTITY_NOT_UNIQUE,
            "the key matches more than one row; nothing was changed",
        )),
        _ => None,
    }
}

/// Where the mutation's transaction stands, kept outside the failing call so it can still be
/// undone.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tx {
    None,
    /// The mutation opened a transaction.
    Own,
    /// The user's transaction is open; a savepoint was set.
    Joined,
}

enum RunError {
    Drda(DrdaError),
    Other(BackendError),
}

impl From<DrdaError> for RunError {
    fn from(error: DrdaError) -> Self {
        Self::Drda(error)
    }
}

impl From<BackendError> for RunError {
    fn from(error: BackendError) -> Self {
        Self::Other(error)
    }
}

pub(crate) fn mutate(
    connection: &Db2Connection,
    request: &MutationRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<MutationOutcome, BackendError> {
    if request.kind == "create_database" {
        return Err(BackendError::with_code(
            codes::MUTATION_UNSUPPORTED,
            "Db2 has no CREATE DATABASE through a connection; create the database with the db2 command line",
        ));
    }
    let table = request
        .object
        .as_deref()
        .filter(|table| !table.is_empty())
        .ok_or_else(|| bad_request("a row change needs the table (`object`)"))?
        .to_owned();
    let schema = if request.identity.is_null() {
        None
    } else {
        serde_json::from_value::<SqlTableIdentity>(request.identity.clone())
            .map_err(|error| bad_request(format!("`identity` must be {{\"schema\": ..}}: {error}")))?
            .schema
    }
    .filter(|schema| !schema.is_empty());
    let changes: Vec<SqlRowChange> = match request.kind.as_str() {
        "insert" | "update" | "delete" => {
            let change: SqlRowChange = serde_json::from_value(request.payload.clone())
                .map_err(|error| bad_request(format!("payload is not a row change: {error}")))?;
            if change.op.kind() != request.kind {
                return Err(bad_request(format!(
                    "the change is a `{}` but the request kind is `{}`",
                    change.op.kind(),
                    request.kind
                )));
            }
            vec![change]
        }
        "batch" => {
            let batch: SqlBatch = serde_json::from_value(request.payload.clone())
                .map_err(|error| bad_request(format!("payload is not a batch: {error}")))?;
            if batch.changes.is_empty() {
                return Err(bad_request("a batch needs at least one change"));
            }
            batch.changes
        }
        other => {
            return Err(BackendError::with_code(
                codes::MUTATION_UNSUPPORTED,
                format!("unknown mutation kind `{other}`"),
            ))
        }
    };
    let wants_keys = request.wants_inserted_keys();

    let guard = connection.lock(Area::Mutation)?;
    let mut active = operation.activate(guard)?;
    if active.cancel_requested() {
        return Err(Failure::Cancelled.error(Area::Mutation));
    }
    let mut conn = active
        .conn
        .take()
        .ok_or_else(|| BackendError::with_code(Area::Mutation.not_connected(), "connection closed"))?;
    let in_user_txn = active.user_txn;
    let mut tx = Tx::None;
    let mut commit_sent = false;
    let mut inserted_keys = Vec::new();
    let _running = connection.calls.start();
    let cancelled = || active.cancel_requested();
    // The table's names and columns are read on this session, inside the call that holds it.
    let result = run(
        &mut conn,
        schema.as_deref(),
        &table,
        &changes,
        wants_keys,
        in_user_txn,
        &mut tx,
        &mut commit_sent,
        &mut inserted_keys,
        &cancelled,
    );
    match result {
        Ok(affected) => {
            active.conn = Some(conn);
            let outcome = MutationOutcome::new(affected);
            Ok(if wants_keys { outcome.with_inserted_keys(inserted_keys) } else { outcome })
        }
        Err(RunError::Other(error)) => {
            let undone = undo(&mut conn, tx);
            Err(finish_failure(&mut active, conn, undone, error))
        }
        Err(RunError::Drda(error)) => match Failure::of(Area::Mutation, active.cancel_requested(), &error) {
            Failure::Lost(error) => {
                // The connection is gone; whether a COMMIT got through is unknown.
                active.mark_broken();
                if commit_sent {
                    return Err(BackendError::with_code(
                        codes::MUTATION_COMMIT_UNKNOWN,
                        "the connection was lost while committing; the change may or may not have been applied",
                    ));
                }
                Err(error)
            }
            other => {
                let undone = undo(&mut conn, tx);
                let error = other.error(Area::Mutation);
                Err(finish_failure(&mut active, conn, undone, error))
            }
        },
    }
}

/// Puts the session back after a failed mutation, or closes it when the rollback failed.
fn finish_failure<G>(
    active: &mut engine_driver_kit::ActiveOperation<'_, G>,
    conn: Connection,
    undone: bool,
    error: BackendError,
) -> BackendError
where
    G: std::ops::DerefMut<Target = crate::conn::ConnState>,
{
    if undone {
        active.conn = Some(conn);
        error
    } else {
        // The session may still hold half a change: do not reuse it.
        active.mark_broken();
        BackendError::with_code(
            Area::Mutation.not_connected(),
            format!("{}; the rollback failed, so the connection was closed", error.message),
        )
    }
}

/// Rolls back what the mutation started; `false` when that failed.
fn undo(conn: &mut Connection, tx: Tx) -> bool {
    match tx {
        Tx::None => true,
        Tx::Own => conn.rollback().is_ok(),
        Tx::Joined => conn.execute(&format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}")).is_ok(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    conn: &mut Connection,
    schema: Option<&str>,
    table: &str,
    changes: &[SqlRowChange],
    wants_keys: bool,
    in_user_txn: bool,
    tx: &mut Tx,
    commit_sent: &mut bool,
    inserted_keys: &mut Vec<Map<String, Json>>,
    cancelled: &dyn Fn() -> bool,
) -> Result<u64, RunError> {
    let Some(found) = catalog::resolve(conn, Area::Mutation, schema, table)? else {
        return Err(RunError::Other(BackendError::with_code(
            codes::MUTATION_FAILED,
            format!("table `{}` does not exist", table),
        )));
    };
    if found.kind != 'T' {
        return Err(RunError::Other(BackendError::with_code(
            codes::MUTATION_FAILED,
            format!("`{table}` is not a base table: it cannot be edited"),
        )));
    }
    let columns = catalog::columns(conn, Area::Mutation, &found.schema, &found.name)?;
    let mut qualified = String::new();
    crate::sql::push_qualified(&mut qualified, Some(&found.schema), &found.name);
    let statements = changes
        .iter()
        .map(|change| statement(change, &qualified, &columns, wants_keys))
        .collect::<Result<Vec<_>, _>>()?;

    let started = if in_user_txn {
        conn.execute(&format!("SAVEPOINT {SAVEPOINT} ON ROLLBACK RETAIN CURSORS"))?;
        Tx::Joined
    } else {
        Tx::Own
    };
    *tx = started;

    let mut affected_total = 0_u64;
    for statement in statements {
        // A cancel that came before the statement started has nothing to interrupt: the server only
        // stops a statement that is running.
        if cancelled() {
            return Err(RunError::Other(Failure::Cancelled.error(Area::Mutation)));
        }
        let (affected, returned) = exec_params(conn, &statement.sql, &statement.params)?;
        if let Some((code, message)) = refusal(statement.op, affected) {
            return Err(RunError::Other(BackendError::with_code(code, message)));
        }
        if wants_keys && statement.op == SqlRowOp::Insert {
            let mut key = Map::new();
            if let Some(row) = returned.first() {
                for (name, cell) in statement.returning.iter().zip(row) {
                    key.insert(name.clone(), Json::String(cell.clone()));
                }
            }
            inserted_keys.push(key);
        }
        affected_total += affected;
    }
    if started == Tx::Own {
        *commit_sent = true;
        conn.commit()?;
        *commit_sent = false;
        *tx = Tx::None;
    }
    Ok(affected_total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn column(name: &str, base: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: base.into(),
            base_type: base.split('(').next().unwrap().into(),
            nullable: true,
            primary_key: false,
            identity: false,
            generated: false,
            generated_kind: None,
            generated_text: None,
            default: None,
            comment: None,
            user_type: false,
        }
    }

    fn change(value: serde_json::Value) -> SqlRowChange {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn an_insert_marks_values_and_writes_null_as_a_literal() {
        let columns = [column("A", "INTEGER"), column("B", "VARCHAR(10)")];
        let built = statement(&change(json!({"op": "insert", "values": {"a": 1, "b": null}})), "\"S\".\"T\"", &columns, false).unwrap();
        assert_eq!(built.sql, "INSERT INTO \"S\".\"T\" (\"A\", \"B\") VALUES (?, NULL)");
        assert_eq!(built.params, [Param::Number("1".into())]);
        let empty = statement(&change(json!({"op": "insert"})), "\"S\".\"T\"", &columns, false).unwrap();
        assert_eq!(empty.sql, "INSERT INTO \"S\".\"T\" (\"A\") VALUES (DEFAULT)");
    }

    #[test]
    fn server_filled_keys_are_read_back_with_final_table() {
        let mut id = column("ID", "INTEGER");
        id.primary_key = true;
        let columns = [id, column("B", "VARCHAR(10)")];
        let built = statement(&change(json!({"op": "insert", "values": {"b": "x"}})), "T", &columns, true).unwrap();
        assert_eq!(built.sql, "SELECT \"ID\" FROM FINAL TABLE (INSERT INTO T (\"B\") VALUES (?))");
        assert_eq!(built.returning, ["ID"]);
        // A key the caller gave is not read back.
        let given = statement(&change(json!({"op": "insert", "values": {"id": 1}})), "T", &columns, true).unwrap();
        assert!(given.returning.is_empty() && given.sql.starts_with("INSERT"));
    }

    #[test]
    fn an_update_and_a_delete_key_by_column_and_a_null_key_is_is_null() {
        let columns = [column("ID", "INTEGER"), column("QTY", "INTEGER")];
        let update = statement(
            &change(json!({"op": "update", "key": {"id": 7, "qty": null}, "values": {"qty": 5}})),
            "T",
            &columns,
            false,
        )
        .unwrap();
        assert_eq!(update.sql, "UPDATE T SET \"QTY\" = ? WHERE \"ID\" = ? AND \"QTY\" IS NULL");
        assert_eq!(update.params, [Param::Number("5".into()), Param::Number("7".into())]);
        assert!(statement(&change(json!({"op": "update", "key": {}, "values": {"qty": 1}})), "T", &columns, false).is_err());
        assert!(statement(&change(json!({"op": "delete", "key": {"nope": 1}})), "T", &columns, false).is_err());
    }

    #[test]
    fn parameters_are_spliced_as_escaped_typed_literals_outside_quoted_names() {
        let sql = "UPDATE \"T?\" SET \"A\" = ?, \"B\" = ?, \"C\" = ?, \"D\" = ? WHERE \"E\" = ?";
        let text = splice(
            sql,
            &[
                Param::Text("O'Brien ? \"x\"".into()),
                Param::Bytes(vec![0xDE, 0xAD]),
                Param::Cast("2024-02-29 13:14:15".into(), "TIMESTAMP(6)".into()),
                Param::Bool(true),
                Param::Int(-3),
            ],
        );
        assert_eq!(
            text,
            "UPDATE \"T?\" SET \"A\" = 'O''Brien ? \"x\"', \"B\" = BX'DEAD', \"C\" = CAST('2024-02-29 13:14:15' AS TIMESTAMP(6)), \"D\" = TRUE WHERE \"E\" = -3"
        );
        assert_eq!(Param::Xml("<a/>".into()).literal(), "XMLPARSE(DOCUMENT '<a/>' PRESERVE WHITESPACE)");
    }

    #[test]
    fn values_follow_the_column_type() {
        let blob = column("R", "BLOB(10)");
        assert_eq!(to_param(&json!("0xDEAD"), "r", Some(&blob)).unwrap(), Param::Bytes(vec![0xDE, 0xAD]));
        assert_eq!(
            to_param(&json!("dead"), "r", Some(&blob)).unwrap_err().code.as_deref(),
            Some(codes::MUTATION_INVALID_VALUE)
        );
        let bit = column("R", "VARCHAR(4) FOR BIT DATA");
        assert!(matches!(to_param(&json!("0x01"), "r", Some(&bit)).unwrap(), Param::Bytes(_)));
        let decimal = column("D", "DECIMAL(10,2)");
        assert_eq!(to_param(&json!("12.50"), "d", Some(&decimal)).unwrap(), Param::Number("12.50".into()));
        assert_eq!(
            to_param(&json!("1e3"), "d", Some(&decimal)).unwrap(),
            Param::Cast("1e3".into(), "DECIMAL(10,2)".into())
        );
        assert!(to_param(&json!("12; DROP TABLE t"), "d", Some(&decimal)).is_err());
        let date = column("D", "DATE");
        assert_eq!(to_param(&json!("2024-02-29T00:00:00Z"), "d", Some(&date)).unwrap(), Param::Cast("2024-02-29".into(), "DATE".into()));
        let ts = column("T", "TIMESTAMP(6)");
        assert_eq!(
            to_param(&json!("2024-02-29"), "t", Some(&ts)).unwrap(),
            Param::Cast("2024-02-29 00:00:00".into(), "TIMESTAMP(6)".into())
        );
        assert_eq!(to_param(&json!(true), "b", Some(&column("B", "BOOLEAN"))).unwrap(), Param::Bool(true));
        assert_eq!(to_param(&json!(true), "b", Some(&column("B", "SMALLINT"))).unwrap(), Param::Int(1));
        let mut object = column("O", "\"APP\".\"MONEY\"");
        object.user_type = true;
        assert_eq!(
            to_param(&json!("x"), "o", Some(&object)).unwrap_err().code.as_deref(),
            Some(codes::MUTATION_VALUE_NOT_EDITABLE)
        );
        // A multi-byte character at byte 10 is not a char boundary: no panic.
        assert_eq!(temporal_text(Kind::Timestamp, "2024-02-2\u{e9}1:14"), "2024-02-2\u{e9}1:14");
    }

    #[test]
    fn numbers_are_checked_before_they_reach_the_text() {
        for good in ["1", "-1.5", "+2", ".5", "1e10", "1.5E-3"] {
            assert!(is_number(good), "{good}");
        }
        for bad in ["", "-", "1 2", "1e", "1;", "0x10", "NaN", "--1"] {
            assert!(!is_number(bad), "{bad}");
        }
    }

    #[test]
    fn row_counts_are_judged_by_the_contract() {
        assert_eq!(refusal(SqlRowOp::Insert, 0).unwrap().0, codes::MUTATION_NO_ROWS_AFFECTED);
        assert_eq!(refusal(SqlRowOp::Update, 2).unwrap().0, codes::MUTATION_IDENTITY_NOT_UNIQUE);
        assert!(refusal(SqlRowOp::Insert, 1).is_none());
        assert!(refusal(SqlRowOp::Delete, 1).is_none());
    }
}
