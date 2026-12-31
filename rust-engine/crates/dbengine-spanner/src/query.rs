//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * A read runs in a single-use read-only transaction, where the server refuses any write, and its
//!   rows are decoded as the result stream brings them. A single read is pageable: a `SELECT`/`WITH`
//!   without a `LIMIT`, `OFFSET` or `FOR` of its own gets `LIMIT n+1 OFFSET m` appended, anything else
//!   is paged here and stopped once the page is full. At most one page (+1 lookahead row) is held,
//!   and never more than [`MAX_PAGE_BYTES`].
//! * DML runs once, in a read-write transaction of its own (`txn`); `THEN RETURN` / `RETURNING` rows
//!   are its page. DDL goes to `updateDdl` (`ddl`). There is no transaction across statements, so
//!   `BEGIN` and `COMMIT` are refused.
//! * A script runs its statements in order, each by itself; the page is the last one that returned
//!   rows. What ran before a failing statement stays.
//! * `EXPLAIN <statement>` asks for the plan (`queryMode: PLAN`), `EXPLAIN ANALYZE <query>` profiles
//!   it (`PROFILE`); the page is one cell, the reply's `stats` as JSON
//!   (`queryPlan.planNodes`, `queryStats`).
//! * `payload.read_only` takes reads and `EXPLAIN` of reads only.
//! * `payload.run_to_end` runs the statement as written and to its end: no `LIMIT` is appended and
//!   the whole stream is read, the rows past `limit` dropped as they come.

use crate::api::{Api, ApiError, Area};
use crate::dialect::{split, Class, Dialect, Script, Statement};
use engine_gcloud::Failure;
use crate::stream::ResultStream;
use crate::txn::{self, Stop, TxnError};
use crate::types::{Column, Ty};
use crate::{ddl, Connection};
use arrow_array::RecordBatch;
use arrow_schema::{Field, Schema};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::{batch_with_row_count, BackendError, OperationGuard, QueryOutput};
use serde_json::{json, Value};
use std::sync::Arc;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
const MAX_PAGE_ROWS: u64 = 100_000;
/// What a page may weigh before the query is stopped with `query.reply_too_large`.
pub(crate) const MAX_PAGE_BYTES: usize = 256 * 1024 * 1024;
const PLAN_COLUMN: &str = "QUERY PLAN";

pub(crate) fn page_rows(limit: u64) -> usize {
    match limit {
        0 => DEFAULT_PAGE_ROWS as usize,
        limit => limit.min(MAX_PAGE_ROWS) as usize,
    }
}

/// The columns of a result, filled row by row from the stream's flat list of values.
pub(crate) struct Rows {
    names: Vec<String>,
    types: Vec<Ty>,
    columns: Vec<Column>,
    /// Rows to drop first, and to keep after them.
    skip: usize,
    keep: usize,
    seen: usize,
    kept: usize,
    /// The column the next value belongs to.
    at: usize,
    bytes: usize,
}

impl Rows {
    /// From the result's `metadata`; no columns for a statement that returns no rows.
    pub(crate) fn new(metadata: &Value, skip: usize, keep: usize) -> Self {
        let mut names = Vec::new();
        let mut types = Vec::new();
        for (index, field) in metadata["rowType"]["fields"].as_array().into_iter().flatten().enumerate() {
            let name = field["name"].as_str().unwrap_or_default();
            names.push(if name.is_empty() { format!("$col{}", index + 1) } else { name.to_owned() });
            types.push(Ty::parse(&field["type"]));
        }
        let columns = types.iter().map(Column::new).collect();
        Self { names, types, columns, skip, keep, seen: 0, kept: 0, at: 0, bytes: 0 }
    }

    pub(crate) fn width(&self) -> usize {
        self.types.len()
    }

    /// Whether nothing after what is in is needed.
    pub(crate) fn full(&self) -> bool {
        self.width() > 0 && self.kept >= self.keep && self.at == 0
    }

    pub(crate) fn push(&mut self, values: &[Value]) -> Result<(), BackendError> {
        let width = self.width();
        if width == 0 {
            return match values.is_empty() {
                true => Ok(()),
                false => Err(Area::Query.error("failed", "the server sent values without their columns")),
            };
        }
        for value in values {
            if self.seen >= self.skip && self.kept < self.keep {
                self.bytes += self.columns[self.at]
                    .append(&self.types[self.at], value)
                    .map_err(|reason| Area::Query.error("failed", format!("column `{}`: {reason}", self.names[self.at])))?;
            }
            self.at += 1;
            if self.at == width {
                self.at = 0;
                if self.seen >= self.skip && self.kept < self.keep {
                    self.kept += 1;
                }
                self.seen += 1;
            }
        }
        if self.bytes > MAX_PAGE_BYTES {
            return Err(BackendError::with_code(
                "query.reply_too_large",
                format!("the page is larger than {} MiB; select less or lower the page size", MAX_PAGE_BYTES / (1024 * 1024)),
            ));
        }
        Ok(())
    }

    /// The first `take` kept rows, and whether there is one more.
    pub(crate) fn finish(mut self, dialect: Dialect, take: usize) -> Result<(RecordBatch, Vec<PageColumn>, bool), BackendError> {
        let fields: Vec<Field> =
            self.names.iter().zip(&self.types).map(|(name, ty)| Field::new(name, ty.arrow(), true)).collect();
        let arrays = self.columns.iter_mut().map(Column::finish).collect();
        let batch = batch_with_row_count(Arc::new(Schema::new(fields)), arrays, self.kept)?;
        let columns = self
            .names
            .iter()
            .zip(&self.types)
            .enumerate()
            .map(|(index, (name, ty))| PageColumn {
                id: index.to_string(),
                name: name.clone(),
                data_type: ty.label(dialect),
                nullable: true,
            })
            .collect();
        Ok((batch.slice(0, self.kept.min(take)), columns, self.kept > take))
    }
}

/// Reads `stream` into rows cut as `skip` and `keep` say; `stop_full` drops the rest of a read.
fn collect(
    stream: &mut ResultStream,
    skip: usize,
    keep: usize,
    stop_full: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Rows, Stop> {
    let mut rows: Option<Rows> = None;
    while let Some(values) = stream.next(cancelled)? {
        // A part that holds only a token may come before the one that names the columns.
        if rows.is_none() && values.is_empty() && stream.summary().metadata.is_null() {
            continue;
        }
        let rows = rows.get_or_insert_with(|| Rows::new(&stream.summary().metadata, skip, keep));
        rows.push(&values).map_err(Stop::Refused)?;
        if stop_full && rows.full() {
            break;
        }
    }
    let summary = stream.summary();
    let rows = match rows {
        Some(rows) => rows,
        // DML that returns no rows, answered with its count alone.
        None if !summary.stats["rowCountExact"].is_null() => Rows::new(&summary.metadata, skip, keep),
        None => return Err(Stop::Api(ApiError::Protocol("the server sent no result".into()))),
    };
    // Checked here, inside a write's transaction, so that nothing is committed with it.
    if rows.at != 0 {
        return Err(Stop::Api(ApiError::Protocol("the result stopped before its end: inside a row".into())));
    }
    Ok(rows)
}

/// The error of a read. An interruption nobody asked for is told apart from a failure.
fn read_error(error: ApiError, cancel_requested: bool) -> BackendError {
    if cancel_requested || error.cancelled() {
        return Area::Query.error("cancelled", "operation cancelled");
    }
    let broken = matches!(&error, ApiError::Transport(Failure::NoReply(_))) || error.status() == "CANCELLED";
    if broken {
        return Area::Query.error("interrupted", format!("the read stopped before its end: {}", error.message())).retryable();
    }
    error.into_backend(Area::Query)
}

fn stop_error(stop: Stop, cancel_requested: bool) -> BackendError {
    match stop {
        Stop::Api(error) => read_error(error, cancel_requested),
        Stop::Refused(error) => error,
    }
}

fn txn_error(error: TxnError, cancel_requested: bool) -> BackendError {
    match error {
        TxnError::Stopped(Stop::Api(error)) if error.cancelled() || cancel_requested => {
            Area::Query.error("cancelled", "operation cancelled; nothing was changed")
        }
        TxnError::Stopped(Stop::Api(error)) => error.into_backend(Area::Query),
        TxnError::Stopped(Stop::Refused(error)) => error,
        TxnError::CommitUnknown(error) => Area::Query.error(
            "commit_unknown",
            format!("the change was sent to be committed and may or may not have been applied: {}", error.message()),
        ),
    }
}

/// What one statement produced.
enum Outcome {
    Rows { batch: RecordBatch, columns: Vec<PageColumn>, truncated: bool },
    Changed,
}

/// How one statement's rows are cut.
#[derive(Clone, Copy)]
struct Window {
    offset: u64,
    take: usize,
    pageable: bool,
    /// Read the whole stream, however few rows are kept.
    to_end: bool,
}

fn body(sql: &str) -> Value {
    json!({ "sql": sql })
}

fn single_use(mut body: Value) -> Value {
    body["transaction"] = json!({ "singleUse": { "readOnly": { "strong": true } } });
    body
}

fn read(connection: &Connection, statement: &Statement, window: Window, cancelled: &dyn Fn() -> bool) -> Result<Outcome, BackendError> {
    let Window { offset, take, pageable, to_end } = window;
    let keep = take.saturating_add(usize::from(pageable));
    let (sql, skip) = match pageable && statement.takes_limit {
        true => (statement.limited(keep as u64, offset), 0),
        false => (statement.sql.clone(), usize::try_from(offset).unwrap_or(usize::MAX)),
    };
    let request = single_use(body(&sql));
    let api = &connection.api;
    let mut stream = api
        .in_session(cancelled, |session| api.execute(session, &request, cancelled))
        .map_err(|error| read_error(error, cancelled()))?;
    let rows = collect(&mut stream, skip, keep, !to_end, cancelled).map_err(|stop| stop_error(stop, cancelled()))?;
    if rows.width() == 0 {
        return Ok(Outcome::Changed);
    }
    let (batch, columns, more) = rows.finish(connection.dialect, take)?;
    Ok(Outcome::Rows { batch, columns, truncated: pageable && more })
}

fn write(connection: &Connection, statement: &Statement, take: usize, cancelled: &dyn Fn() -> bool) -> Result<(Outcome, u64), BackendError> {
    let request = body(&statement.sql);
    let (rows, changed) = txn::run(&connection.api, true, cancelled, |txn| {
        let mut stream = txn.execute(request.clone())?;
        let rows = collect(&mut stream, 0, take, false, cancelled)?;
        txn.finished(&stream);
        let changed = match txn::row_count(&stream.summary().stats) {
            Some(count) => count,
            // A `CALL` changes no rows itself, and a `WITH` that returns columns may only be a locking read.
            None if statement.verb == "CALL" || (statement.verb == "WITH" && rows.width() > 0) => 0,
            None => return Err(Stop::Api(ApiError::Protocol("the server did not say how many rows changed".into()))),
        };
        Ok((rows, changed))
    })
    .map_err(|error| txn_error(error, cancelled()))?;
    if rows.width() == 0 {
        return Ok((Outcome::Changed, changed));
    }
    let (batch, columns, _) = rows.finish(connection.dialect, take)?;
    Ok((Outcome::Rows { batch, columns, truncated: false }, changed))
}

/// The reply's `stats`, which must hold a plan (or, profiled, its statistics).
fn plan_text(stats: &Value) -> Result<String, BackendError> {
    let nodes = stats["queryPlan"]["planNodes"].as_array().is_some_and(|nodes| !nodes.is_empty());
    if !nodes {
        return Err(Area::Query.error("failed", "the server returned no query plan (the Spanner emulator returns none)"));
    }
    Ok(stats.to_string())
}

fn explain(
    connection: &Connection,
    statement: &Statement,
    profile: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, BackendError> {
    let mut request = body(&statement.sql);
    request["queryMode"] = if profile { "PROFILE" } else { "PLAN" }.into();
    let drain = |stream: &mut ResultStream| -> Result<Value, ApiError> {
        while stream.next(cancelled)?.is_some() {}
        Ok(stream.summary().stats.clone())
    };
    let api = &connection.api;
    let stats = match statement.class {
        Class::Query => {
            let request = single_use(request);
            api.in_session(cancelled, |session| api.execute(session, &request, cancelled))
                .and_then(|mut stream| drain(&mut stream))
                .map_err(|error| read_error(error, cancelled()))?
        }
        // A write is planned in a transaction that is then rolled back.
        Class::Dml if !profile => txn::run(api, false, cancelled, |txn| {
            let mut stream = txn.execute(request.clone())?;
            Ok(drain(&mut stream)?)
        })
        .map_err(|error| txn_error(error, cancelled()))?,
        Class::Dml => {
            return Err(Area::Query.error(
                "unsupported",
                "profiling runs the statement: EXPLAIN ANALYZE takes a query only (EXPLAIN shows a write's plan)",
            ))
        }
        _ => return Err(Area::Query.error("unsupported", "only a query or a DML statement has a plan")),
    };
    let text = plan_text(&stats)?;
    let mut column = Column::new(&Ty::String);
    column
        .append(&Ty::String, &Value::String(text))
        .map_err(|reason| Area::Query.error("failed", reason))?;
    let schema = Schema::new(vec![Field::new(PLAN_COLUMN, arrow_schema::DataType::Utf8, false)]);
    let batch = batch_with_row_count(Arc::new(schema), vec![column.finish()], 1)?;
    let columns = vec![PageColumn { id: "0".into(), name: PLAN_COLUMN.into(), data_type: "JSON".into(), nullable: false }];
    Ok(Outcome::Rows { batch, columns, truncated: false })
}

fn flag(request: &QueryRequest, name: &str) -> bool {
    request.payload.get(name).and_then(Value::as_bool) == Some(true)
}

/// Everything that can be refused before anything is sent.
fn plan<'a>(connection_database: &str, dialect: Dialect, request: &'a QueryRequest) -> Result<(Script, bool), BackendError> {
    let refused = |code: &'static str, message: &str| Err(BackendError::with_code(code, message));
    if request.kind != "sql" && request.kind != "sql_query" {
        return refused("query.unsupported", "driver accepts kind=sql");
    }
    if request.database.as_deref().is_some_and(|database| !database.is_empty() && database != connection_database) {
        return refused("query.unsupported", "a Spanner connection is one database: connect to the other one to query it");
    }
    let sql: &'a str = request.payload.get("sql").and_then(Value::as_str).unwrap_or_default();
    let script = split(sql, dialect).map_err(|reason| BackendError::with_code("query.failed", reason))?;
    if script.statements.is_empty() {
        return refused("query.bad_request", "missing SQL payload");
    }
    if flag(request, "read_only") && !script.statements.iter().all(Statement::reads_only) {
        return refused(codes::QUERY_READ_ONLY_VIOLATION, "a read-only execution takes queries (and EXPLAIN of them) only");
    }
    if script.statements.iter().any(|statement| statement.class == Class::Transaction) {
        return refused(
            "query.unsupported",
            "Spanner aborts a transaction that is idle for about 10 seconds, so tablex runs each statement in one of its own: \
             BEGIN, COMMIT, ROLLBACK and SET TRANSACTION are not available",
        );
    }
    if let (Some(reason), false) = (script.danger, flag(request, "confirmed")) {
        return refused(codes::QUERY_CONFIRMATION_REQUIRED, reason);
    }
    let pageable = !flag(request, "run_to_end") && matches!(script.statements.as_slice(), [only] if only.class == Class::Query);
    if request.offset > 0 && !pageable {
        return refused(codes::QUERY_NOT_PAGEABLE, "only a single query can be paged; this statement runs once, at offset 0");
    }
    Ok((script, pageable))
}

pub(crate) fn open_query(
    connection: &Connection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput, BackendError> {
    let (script, pageable) = plan(&connection.database, connection.dialect, request)?;
    connection.check_open(Area::Query)?;
    let window = Window { offset: request.offset, take: page_rows(request.limit), pageable, to_end: flag(request, "run_to_end") };
    let guard = connection.lock(Area::Query)?;
    let active = operation.activate(guard)?;
    let cancelled = || active.cancel_requested();
    let api: &Api = &connection.api;
    let total = script.statements.len();
    let mut rows = None;
    let mut changed = 0_u64;
    let mut wrote = false;
    for (index, statement) in script.statements.iter().enumerate() {
        let mut run = || -> Result<Outcome, BackendError> {
            if cancelled() {
                return Err(Area::Query.error("cancelled", "operation cancelled"));
            }
            match &statement.class {
                Class::Query => read(connection, statement, window, &cancelled),
                Class::Dml => write(connection, statement, window.take, &cancelled).map(|(outcome, count)| {
                    changed += count;
                    outcome
                }),
                Class::Ddl => ddl::apply(api, &statement.sql, &cancelled).map(|()| Outcome::Changed),
                Class::Explain { profile, statement } => explain(connection, statement, *profile, &cancelled),
                Class::Transaction => unreachable!("refused before anything ran"),
            }
        };
        let outcome = run().map_err(|mut error| {
            if total > 1 {
                let before = if wrote { "; the changes of the statements before it are applied" } else { "" };
                error.message = format!("statement {} of {total}: {}{before}", index + 1, error.message);
                // A script that changed something must not be run again as a whole.
                error.retryable = error.retryable && !wrote;
            }
            error
        })?;
        wrote |= matches!(statement.class, Class::Dml | Class::Ddl);
        if matches!(outcome, Outcome::Rows { .. }) {
            rows = Some(outcome);
        }
    }
    Ok(match rows {
        Some(Outcome::Rows { batch, columns, truncated }) => QueryOutput {
            batch,
            columns,
            total_count: None,
            total_is_exact: false,
            flags: PageFlags { truncated, cancelled: false, read_only: true },
            context: (),
        },
        _ => QueryOutput::command_complete(changed, ()),
    })
}
