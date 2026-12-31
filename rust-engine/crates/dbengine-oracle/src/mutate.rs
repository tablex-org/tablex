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
//! There is no `create_database`: an Oracle connection is to one database, and a schema is a
//! user.
//!
//! A mutation is its own transaction, committed at the end; `batch` is all-or-nothing. When the
//! user opened a transaction (`SET TRANSACTION`, `SAVEPOINT`) the mutation joins it through a
//! savepoint and rolls back to that savepoint on failure, never committing or rolling back the
//! user's work. If a rollback itself fails the connection is closed: the session may hold half a
//! change.
//!
//! Each change reports its row count; zero rows is `mutation.no_rows_affected`, more than one
//! `mutation.identity_not_unique`, and both roll everything back. A `null` key value matches SQL
//! NULL (`IS NULL`). A key column named `ROWID` that the table has no column of is the row's
//! `ROWID`.
//!
//! Column and table names are found as the catalog prints them, else as a user types them
//! (`catalog::resolve`: `qty` for `QTY`). Values are JSON scalars bound as statement parameters
//! (never spliced into SQL): booleans are 1 and 0 (a `BOOLEAN` column takes a boolean),
//! integers are integers, other numbers their decimal text, strings strings, arrays and objects
//! JSON text. The columns' types are read first because binary columns (`RAW`, `LONG RAW`,
//! `BLOB`) take `0x` + hex digits (bound as the real bytes, anything else is
//! `mutation.invalid_value`), temporal columns are written through `TO_DATE`/`TO_TIMESTAMP`
//! with one fixed format (`YYYY-MM-DD hh:mm:ss[.fff][ +hh:mm]`, a `T` between date and time is
//! read as a space), and object, collection and `BFILE` columns cannot be written through text
//! (`mutation.value_not_editable`).
//!
//! A batch that asks for `report_inserted_keys` gets, per insert, the primary key columns the insert left to the
//! server and whose value can be read as text (numbers, text, `RAW`).

use crate::catalog::{self, ColumnInfo};
use crate::conn::{Area, Failure, OraConnection};
use crate::sql::push_ident;
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp, SqlTableIdentity};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use oracledb::{Connection, ToDbValue};
use serde_json::Value as Json;
use std::fmt::Write;

const SAVEPOINT: &str = "tablex_mutation";

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

fn invalid_value(column: &str, message: impl std::fmt::Display) -> BackendError {
    BackendError::with_code(codes::MUTATION_INVALID_VALUE, format!("column `{column}`: {message}"))
}

/// One bound parameter.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Param {
    Bool(bool),
    Int(i64),
    Text(String),
    Bytes(Vec<u8>),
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

/// How a temporal column is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Temporal {
    Date,
    Timestamp,
    Zoned,
}

fn temporal(column: Option<&ColumnInfo>) -> Option<Temporal> {
    let base = column?.base_type.as_str();
    if base == "DATE" {
        Some(Temporal::Date)
    } else if base.starts_with("TIMESTAMP") && base.contains("TIME ZONE") {
        Some(Temporal::Zoned)
    } else if base.starts_with("TIMESTAMP") {
        Some(Temporal::Timestamp)
    } else {
        None
    }
}

/// The text of a temporal value in the one form the statement's format reads: a `T` between
/// date and time is a space, a missing time is midnight, a missing fraction is `.0`, a missing
/// offset is `+00:00`, a trailing `Z` is `+00:00`.
fn temporal_text(kind: Temporal, text: &str) -> String {
    let mut text = text.trim().to_owned();
    let mut zone = String::new();
    if let Some(stripped) = text.strip_suffix('Z') {
        zone = "+00:00".into();
        text = stripped.trim_end().to_owned();
    }
    if text.len() > 10 && text.as_bytes()[10] == b'T' {
        text.replace_range(10..11, " ");
    }
    if text.len() == 10 {
        text.push_str(" 00:00:00");
    }
    if kind == Temporal::Date {
        return text;
    }
    // The clock ends where an offset begins (`+`, `-` or a space after the time of day).
    if let Some(at) = text.get(11..).and_then(|tail| tail.find(['+', '-', ' '])) {
        zone = text[11 + at..].trim().to_owned();
        text.truncate(11 + at);
    }
    if !text.contains('.') {
        text.push_str(".0");
    }
    if kind == Temporal::Zoned {
        text.push(' ');
        text.push_str(if zone.is_empty() { "+00:00" } else { &zone });
    }
    text
}

/// The placeholder for parameter `n` written to a column.
fn placeholder(kind: Option<Temporal>, n: usize) -> String {
    match kind {
        None => format!(":{n}"),
        Some(Temporal::Date) => format!("TO_DATE(:{n}, 'YYYY-MM-DD HH24:MI:SS')"),
        Some(Temporal::Timestamp) => format!("TO_TIMESTAMP(:{n}, 'YYYY-MM-DD HH24:MI:SS.FF9')"),
        Some(Temporal::Zoned) => format!("TO_TIMESTAMP_TZ(:{n}, 'YYYY-MM-DD HH24:MI:SS.FF9 TZH:TZM')"),
    }
}

/// The parameter for `value` written to `column` (`None` when the table's columns are unknown).
fn to_param(value: &Json, name: &str, column: Option<&ColumnInfo>) -> Result<Param, BackendError> {
    let base = column.map_or("", |column| column.base_type.as_str());
    if column.is_some_and(|column| column.user_type) || base == "BFILE" || base == "XMLTYPE" {
        return Err(BackendError::with_code(
            codes::MUTATION_VALUE_NOT_EDITABLE,
            format!("column `{name}` ({base}) cannot be written through text"),
        ));
    }
    if matches!(base, "RAW" | "LONG RAW" | "BLOB") {
        let Json::String(text) = value else {
            return Err(invalid_value(name, "a binary column takes `0x` followed by hex digits"));
        };
        return parse_hex(text)
            .map(Param::Bytes)
            .ok_or_else(|| invalid_value(name, "a binary column takes `0x` followed by an even number of hex digits"));
    }
    if let (Some(kind), Json::String(text)) = (temporal(column), value) {
        return Ok(Param::Text(temporal_text(kind, text)));
    }
    Ok(match value {
        Json::Bool(flag) if base == "BOOLEAN" => Param::Bool(*flag),
        Json::Bool(flag) => Param::Int(i64::from(*flag)),
        Json::Number(number) => match number.as_i64() {
            Some(int) => Param::Int(int),
            // Decimal text, so a NUMBER column receives the digits the caller wrote.
            None => Param::Text(number.to_string()),
        },
        Json::String(text) => Param::Text(text.clone()),
        other => Param::Text(other.to_string()),
    })
}

/// One statement of a mutation: its text, parameters and what it must touch.
#[derive(Debug, PartialEq)]
pub(crate) struct Statement {
    pub sql: String,
    pub params: Vec<Param>,
    pub op: SqlRowOp,
    /// The key columns an insert returns, in the order of its `RETURNING`; their OUT binds follow `params`.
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
    key: &serde_json::Map<String, Json>,
    columns: &[ColumnInfo],
) -> Result<(), BackendError> {
    sql.push_str(" WHERE ");
    for (index, (name, value)) in key.iter().enumerate() {
        if index > 0 {
            sql.push_str(" AND ");
        }
        let column = find(columns, name).or_else(|error| {
            if name.eq_ignore_ascii_case("rowid") {
                Ok(None)
            } else {
                Err(error)
            }
        })?;
        if column.is_none() && name.eq_ignore_ascii_case("rowid") {
            // The row's own address, as the grid shows it.
            let Json::String(rowid) = value else {
                return Err(bad_request("a ROWID key is the ROWID text"));
            };
            params.push(Param::Text(rowid.clone()));
            let _ = write!(sql, "ROWID = CHARTOROWID(:{})", params.len());
            continue;
        }
        push_ident(sql, &column_name(column, name));
        if value.is_null() {
            sql.push_str(" IS NULL");
        } else {
            params.push(to_param(value, name, column)?);
            let _ = write!(sql, " = {}", placeholder(temporal(column), params.len()));
        }
    }
    Ok(())
}

/// How a key column of an insert is returned as the text a key is given in; `None` for a type whose text would depend on the
/// session's formats.
fn returned(column: &ColumnInfo) -> Option<String> {
    let mut name = String::new();
    push_ident(&mut name, &column.name);
    match column.base_type.as_str() {
        "NUMBER" => Some(format!("TO_CHAR({name})")),
        "VARCHAR2" | "NVARCHAR2" | "CHAR" | "NCHAR" => Some(name),
        "RAW" => Some(format!("'0x' || RAWTOHEX({name})")),
        _ => None,
    }
}

pub(crate) fn statement(change: &SqlRowChange, table: &str, columns: &[ColumnInfo], wants_keys: bool) -> Result<Statement, BackendError> {
    let mut sql = String::new();
    let mut params = Vec::new();
    let mut returning = Vec::new();
    match change.op {
        SqlRowOp::Insert => {
            sql.push_str("INSERT INTO ");
            sql.push_str(table);
            if change.values.is_empty() {
                // Oracle has no `DEFAULT VALUES`: the first column takes its default.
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
                        values.push_str(&placeholder(temporal(column), params.len()));
                    }
                }
                let _ = write!(sql, ") VALUES ({values})");
            }
            if wants_keys {
                let mut list = Vec::new();
                for column in columns.iter().filter(|column| column.primary_key) {
                    if change.values.keys().any(|name| name.eq_ignore_ascii_case(&column.name)) {
                        continue;
                    }
                    if let Some(text) = returned(column) {
                        list.push(text);
                        returning.push(column.name.clone());
                    }
                }
                if !list.is_empty() {
                    let into: Vec<String> = (1..=list.len()).map(|index| format!(":{}", params.len() + index)).collect();
                    let _ = write!(sql, " RETURNING {} INTO {}", list.join(", "), into.join(", "));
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
                    let _ = write!(sql, " = {}", placeholder(temporal(column), params.len()));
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
    Ok(Statement { sql, params, op: change.op, returning })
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
    Ora(oracledb::Error),
    Other(BackendError),
}

impl From<oracledb::Error> for RunError {
    fn from(error: oracledb::Error) -> Self {
        Self::Ora(error)
    }
}

impl From<BackendError> for RunError {
    fn from(error: BackendError) -> Self {
        Self::Other(error)
    }
}

pub(crate) fn mutate(
    connection: &OraConnection,
    request: &MutationRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<MutationOutcome, BackendError> {
    if request.kind == "create_database" {
        return Err(BackendError::with_code(
            codes::MUTATION_UNSUPPORTED,
            "Oracle has no CREATE DATABASE through a connection; create a user (a schema) instead",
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

    let guard = connection.lock(Area::Mutation)?;
    let mut active = operation.activate(guard)?;
    active.arm();
    if active.cancel_requested() {
        return Err(Failure::Cancelled.error(Area::Mutation));
    }
    let conn = active
        .conn
        .take()
        .ok_or_else(|| BackendError::with_code(Area::Mutation.not_connected(), "connection closed"))?;
    let in_user_txn = active.user_txn;
    let mut tx = Tx::None;
    let mut commit_sent = false;
    let wants_keys = request.wants_inserted_keys();
    let mut inserted_keys = Vec::new();
    let result = run(
        &conn,
        schema.as_deref(),
        &table,
        &changes,
        in_user_txn,
        &mut tx,
        &mut commit_sent,
        wants_keys,
        &mut inserted_keys,
    );
    match result {
        Ok(affected) => {
            active.conn = Some(conn);
            let outcome = MutationOutcome::new(affected);
            Ok(if wants_keys { outcome.with_inserted_keys(inserted_keys) } else { outcome })
        }
        Err(RunError::Other(error)) => {
            let undone = undo(&conn, tx);
            Err(finish_failure(&mut active, conn, undone, error))
        }
        Err(RunError::Ora(error)) => match Failure::of(Area::Mutation, active.cancel_requested(), &error) {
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
                let undone = undo(&conn, tx);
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
fn undo(conn: &Connection, tx: Tx) -> bool {
    match tx {
        Tx::None => true,
        Tx::Own => conn.rollback().is_ok(),
        Tx::Joined => conn.execute(&format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}"), &[]).is_ok(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    conn: &Connection,
    schema: Option<&str>,
    table: &str,
    changes: &[SqlRowChange],
    in_user_txn: bool,
    tx: &mut Tx,
    commit_sent: &mut bool,
    wants_keys: bool,
    inserted_keys: &mut Vec<serde_json::Map<String, Json>>,
) -> Result<u64, RunError> {
    let Some((owner, name, _)) = catalog::resolve(conn, Area::Mutation, schema, table)? else {
        return Err(RunError::Other(BackendError::with_code(
            codes::MUTATION_FAILED,
            format!("table `{}` does not exist", table),
        )));
    };
    let columns = catalog::columns(conn, Area::Mutation, &owner, &name)?;
    let mut qualified = String::new();
    crate::sql::push_qualified(&mut qualified, Some(&owner), &name);
    let statements = changes
        .iter()
        .map(|change| statement(change, &qualified, &columns, wants_keys))
        .collect::<Result<Vec<_>, _>>()?;

    let started = if in_user_txn {
        conn.execute(&format!("SAVEPOINT {SAVEPOINT}"), &[])?;
        Tx::Joined
    } else {
        Tx::Own
    };
    *tx = started;

    let mut affected_total = 0_u64;
    for statement in statements {
        let mut binds: Vec<Box<dyn ToDbValue>> = statement
            .params
            .into_iter()
            .map(|param| -> Box<dyn ToDbValue> {
                match param {
                    Param::Bool(value) => Box::new(value),
                    Param::Int(value) => Box::new(value),
                    Param::Text(value) => Box::new(value),
                    Param::Bytes(value) => Box::new(value),
                }
            })
            .collect();
        binds.extend(statement.returning.iter().map(|_| -> Box<dyn ToDbValue> { Box::new(oracledb::DB_TYPE_VARCHAR) }));
        let refs: Vec<&dyn ToDbValue> = binds.iter().map(|bind| bind.as_ref()).collect();
        let mut result = conn.execute(&statement.sql, &refs)?;
        let affected = result.rows_affected();
        if let Some((code, message)) = refusal(statement.op, affected) {
            return Err(RunError::Other(BackendError::with_code(code, message)));
        }
        if statement.op == SqlRowOp::Insert {
            let mut key = serde_json::Map::new();
            if !statement.returning.is_empty() {
                if let Some(row) = result.returned_data().into_iter().next() {
                    for (index, name) in statement.returning.into_iter().enumerate() {
                        if let Some(text) = row.get::<Option<String>>(index)? {
                            key.insert(name, Json::String(text));
                        }
                    }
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
            base_type: base.into(),
            nullable: true,
            primary_key: false,
            identity: false,
            generated: false,
            default: None,
            comment: None,
            user_type: false,
        }
    }

    fn change(value: serde_json::Value) -> SqlRowChange {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn an_insert_binds_values_and_writes_null_as_a_literal() {
        let columns = [column("A", "NUMBER"), column("B", "VARCHAR2")];
        let built = statement(
            &change(json!({"op": "insert", "values": {"a": 1, "b": null}})),
            "\"S\".\"T\"",
            &columns,
            false,
        )
        .unwrap();
        assert_eq!(built.sql, "INSERT INTO \"S\".\"T\" (\"A\", \"B\") VALUES (:1, NULL)");
        assert_eq!(built.params, [Param::Int(1)]);
        let empty = statement(&change(json!({"op": "insert"})), "\"S\".\"T\"", &columns, false).unwrap();
        assert_eq!(empty.sql, "INSERT INTO \"S\".\"T\" (\"A\") VALUES (DEFAULT)");
    }

    #[test]
    fn an_insert_returns_the_key_it_leaves_to_the_server_as_text() {
        let keyed = |name: &str, base: &str| ColumnInfo { primary_key: true, ..column(name, base) };
        let columns = [keyed("ID", "NUMBER"), keyed("CODE", "RAW"), keyed("AT", "DATE"), column("B", "VARCHAR2")];
        let built = statement(&change(json!({"op": "insert", "values": {"b": "x"}})), "T", &columns, true).unwrap();
        assert_eq!(built.sql, "INSERT INTO T (\"B\") VALUES (:1) RETURNING TO_CHAR(\"ID\"), '0x' || RAWTOHEX(\"CODE\") INTO :2, :3");
        assert_eq!(built.returning, ["ID", "CODE"]);
        let given = statement(&change(json!({"op": "insert", "values": {"id": 1, "code": "0x01"}})), "T", &columns, true).unwrap();
        assert!(!given.sql.contains("RETURNING") && given.returning.is_empty());
    }

    #[test]
    fn an_update_and_a_delete_key_by_column_and_a_null_key_is_is_null() {
        let columns = [column("ID", "NUMBER"), column("QTY", "NUMBER")];
        let update = statement(
            &change(json!({"op": "update", "key": {"id": 7, "qty": null}, "values": {"qty": 5}})),
            "T",
            &columns,
            false,
        )
        .unwrap();
        assert_eq!(update.sql, "UPDATE T SET \"QTY\" = :1 WHERE \"ID\" = :2 AND \"QTY\" IS NULL");
        assert_eq!(update.params, [Param::Int(5), Param::Int(7)]);
        let delete = statement(&change(json!({"op": "delete", "key": {"ROWID": "AAAbbbAAAAAAAAAAAA"}})), "T", &columns, false).unwrap();
        assert_eq!(delete.sql, "DELETE FROM T WHERE ROWID = CHARTOROWID(:1)");
        assert!(statement(&change(json!({"op": "update", "key": {}, "values": {"qty": 1}})), "T", &columns, false).is_err());
        assert!(statement(&change(json!({"op": "delete", "key": {"nope": 1}})), "T", &columns, false).is_err());
    }

    #[test]
    fn binary_values_are_bytes_and_other_text_is_refused() {
        let raw = column("R", "RAW");
        assert_eq!(to_param(&json!("0xDEAD"), "r", Some(&raw)).unwrap(), Param::Bytes(vec![0xDE, 0xAD]));
        assert_eq!(
            to_param(&json!("dead"), "r", Some(&raw)).unwrap_err().code.as_deref(),
            Some(codes::MUTATION_INVALID_VALUE)
        );
        let mut object = column("O", "MY_TYPE");
        object.user_type = true;
        assert_eq!(
            to_param(&json!("x"), "o", Some(&object)).unwrap_err().code.as_deref(),
            Some(codes::MUTATION_VALUE_NOT_EDITABLE)
        );
    }

    #[test]
    fn temporal_text_is_made_readable_by_one_format() {
        assert_eq!(temporal_text(Temporal::Date, "2024-02-29"), "2024-02-29 00:00:00");
        // A multi-byte character at byte 11 is not a char boundary: no panic.
        assert_eq!(temporal_text(Temporal::Timestamp, "2024-02-29\u{e9}1:14"), "2024-02-29\u{e9}1:14.0");
        assert_eq!(temporal_text(Temporal::Date, "2024-02-29T13:14:15"), "2024-02-29 13:14:15");
        assert_eq!(temporal_text(Temporal::Timestamp, "2024-02-29 13:14:15"), "2024-02-29 13:14:15.0");
        assert_eq!(temporal_text(Temporal::Timestamp, "2024-02-29 13:14:15.123"), "2024-02-29 13:14:15.123");
        assert_eq!(temporal_text(Temporal::Zoned, "2024-02-29 13:14:15"), "2024-02-29 13:14:15.0 +00:00");
        assert_eq!(temporal_text(Temporal::Zoned, "2024-02-29T13:14:15Z"), "2024-02-29 13:14:15.0 +00:00");
        assert_eq!(
            temporal_text(Temporal::Zoned, "2024-02-29 13:14:15.5 +07:00"),
            "2024-02-29 13:14:15.5 +07:00"
        );
        let date = column("D", "DATE");
        assert_eq!(temporal(Some(&date)), Some(Temporal::Date));
        assert_eq!(placeholder(temporal(Some(&date)), 3), "TO_DATE(:3, 'YYYY-MM-DD HH24:MI:SS')");
        assert_eq!(temporal(Some(&column("T", "TIMESTAMP(6) WITH LOCAL TIME ZONE"))), Some(Temporal::Zoned));
        assert_eq!(temporal(Some(&column("T", "TIMESTAMP(6)"))), Some(Temporal::Timestamp));
    }

    #[test]
    fn row_counts_are_judged_by_the_contract() {
        assert_eq!(refusal(SqlRowOp::Insert, 0).unwrap().0, codes::MUTATION_NO_ROWS_AFFECTED);
        assert_eq!(refusal(SqlRowOp::Update, 2).unwrap().0, codes::MUTATION_IDENTITY_NOT_UNIQUE);
        assert!(refusal(SqlRowOp::Insert, 1).is_none());
        assert!(refusal(SqlRowOp::Delete, 1).is_none());
    }
}
