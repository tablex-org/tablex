//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * A statement that only reads runs through `jobs.query`, and its result pages are decoded as they are fetched. A single
//!   read is pageable: a `SELECT`/`WITH` without a `LIMIT`, `OFFSET` or `FOR` of its own gets `LIMIT n+1 OFFSET m`
//!   appended, anything else is paged here. At most one page (+1 lookahead row) is held, and never more than
//!   [`MAX_PAGE_BYTES`].
//! * Anything that may write runs once, as a job of a known id (`job::write`). A write that was sent and got no answer is
//!   `query.commit_unknown`.
//! * A script is one job: its statements run as BigQuery runs them (with its variables and transactions), and the page is
//!   that of its last `SELECT`.
//! * `payload.read_only` takes reads only, and BigQuery's dry run must also call the text a `SELECT`.
//! * `payload.run_to_end` sends the statement as written: the job runs it whole; the rows past `limit` are not fetched.
//! * `kind: "sql_estimate"` (capability `query.sql_estimate`) is a dry run alone: one row `bytes`, `accuracy`,
//!   `statement_type`. Nothing runs.

use crate::api::{ApiError, Area};
use crate::dialect::{split, Script, Statement};
use crate::job::{self, JobRef, WriteError};
use crate::types::{Column, Ty};
use crate::Connection;
use arrow_array::RecordBatch;
use arrow_schema::{Field, Schema};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::{batch_with_row_count, BackendError, OperationGuard, QueryOutput};
use engine_gcloud::Failure;
use serde_json::{json, Value};
use std::sync::Arc;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
const MAX_PAGE_ROWS: u64 = 100_000;
/// What a page may weigh before the query is stopped with `query.reply_too_large`.
pub(crate) const MAX_PAGE_BYTES: usize = 256 * 1024 * 1024;

pub(crate) fn page_rows(limit: u64) -> usize {
    match limit {
        0 => DEFAULT_PAGE_ROWS as usize,
        limit => limit.min(MAX_PAGE_ROWS) as usize,
    }
}

/// The columns of a result, filled row by row.
pub(crate) struct Rows {
    names: Vec<String>,
    types: Vec<Ty>,
    columns: Vec<Column>,
    /// Rows to drop first, and to keep after them.
    skip: usize,
    keep: usize,
    kept: usize,
    bytes: usize,
}

impl Rows {
    /// From the `fields` of the result's schema.
    pub(crate) fn new(fields: &[Value], skip: usize, keep: usize) -> Self {
        let names = fields.iter().map(|field| field["name"].as_str().unwrap_or_default().to_owned()).collect();
        let types: Vec<Ty> = fields.iter().map(Ty::of).collect();
        let columns = types.iter().map(Column::new).collect();
        Self { names, types, columns, skip, keep, kept: 0, bytes: 0 }
    }

    /// Whether nothing after what is in is needed.
    pub(crate) fn full(&self) -> bool {
        self.kept >= self.keep
    }

    /// One row as the API writes it: `{"f":[{"v":..}, ..]}`.
    pub(crate) fn push(&mut self, row: &Value) -> Result<(), BackendError> {
        if self.skip > 0 {
            self.skip -= 1;
            return Ok(());
        }
        let cells = row["f"].as_array().filter(|cells| cells.len() == self.types.len());
        let cells = cells.ok_or_else(|| Area::Query.error("failed", "the server sent a row that is not whole"))?;
        for (at, cell) in cells.iter().enumerate() {
            self.bytes += self.columns[at]
                .append(&self.types[at], &cell["v"])
                .map_err(|reason| Area::Query.error("failed", format!("column `{}`: {reason}", self.names[at])))?;
        }
        self.kept += 1;
        if self.bytes > MAX_PAGE_BYTES {
            return Err(BackendError::with_code(
                "query.reply_too_large",
                format!("the page is larger than {} MiB; select less or lower the page size", MAX_PAGE_BYTES / (1024 * 1024)),
            ));
        }
        Ok(())
    }

    /// The first `take` kept rows, and whether there is one more.
    pub(crate) fn finish(mut self, take: usize) -> Result<(RecordBatch, Vec<PageColumn>, bool), BackendError> {
        let fields: Vec<Field> =
            self.names.iter().zip(&self.types).map(|(name, ty)| Field::new(name, ty.arrow(), true)).collect();
        let arrays = self.columns.iter_mut().map(Column::finish).collect();
        let batch = batch_with_row_count(Arc::new(Schema::new(fields)), arrays, self.kept)?;
        let columns = self
            .names
            .iter()
            .zip(&self.types)
            .enumerate()
            .map(|(index, (name, ty))| PageColumn { id: index.to_string(), name: name.clone(), data_type: ty.label(), nullable: true })
            .collect();
        Ok((batch.slice(0, self.kept.min(take)), columns, self.kept > take))
    }
}

/// How the rows of a result are cut.
#[derive(Clone, Copy)]
struct Window {
    skip: usize,
    take: usize,
    /// One row past the page is looked for.
    lookahead: bool,
}

impl Window {
    fn keep(self) -> usize {
        self.take + usize::from(self.lookahead)
    }

    /// What one reply of the server may hold of it.
    fn max_results(self) -> u64 {
        self.skip.saturating_add(self.keep()).min(MAX_PAGE_ROWS as usize + 1) as u64
    }
}

/// The error of a read. An interruption nobody asked for is told apart from a failure.
fn read_error(error: ApiError, cancel_requested: bool) -> BackendError {
    if cancel_requested || error.cancelled() {
        return Area::Query.error("cancelled", "operation cancelled");
    }
    let broken = matches!(&error, ApiError::Transport(Failure::NoReply(_))) || error.server().is_some_and(|server| server.reason == "stopped");
    if broken {
        return Area::Query.error("interrupted", format!("the read stopped before its end: {}", error.message())).retryable();
    }
    error.into_backend(Area::Query)
}

/// Why a job that may write ended in failure, or has no answer.
fn write_error(error: WriteError) -> BackendError {
    match error {
        WriteError::NotRun(error) if error.cancelled() => Area::Query.error("cancelled", "operation cancelled; nothing was sent"),
        WriteError::NotRun(error) => error.into_backend(Area::Query),
        WriteError::Unknown { job, reason } => Area::Query.error(
            "commit_unknown",
            format!("the statement was sent and may or may not have run (job {job}): {reason}; check the data before running it again"),
        ),
    }
}

/// The result of `job`, from its first page `reply` on; `None` when it has no columns (DDL, DML).
fn collect(
    connection: &Connection,
    job: &JobRef,
    mut reply: Value,
    window: Window,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<Rows>, BackendError> {
    let Some(fields) = reply["schema"]["fields"].as_array().filter(|fields| !fields.is_empty()) else {
        return Ok(None);
    };
    let mut rows = Rows::new(fields, window.skip, window.keep());
    let mut before: Option<String> = None;
    loop {
        for row in reply["rows"].as_array().into_iter().flatten() {
            if rows.full() {
                break;
            }
            rows.push(row)?;
        }
        let Some(token) = reply["pageToken"].as_str().filter(|token| !token.is_empty() && !rows.full()) else {
            return Ok(Some(rows));
        };
        if cancelled() {
            return Err(Area::Query.error("cancelled", "operation cancelled"));
        }
        if before.as_deref() == Some(token) {
            return Err(Area::Query.error("failed", "the server's result does not move on"));
        }
        before = Some(token.to_owned());
        reply = job::next_page(&connection.api, job, token, window.max_results(), cancelled)
            .map_err(|error| read_error(error, cancelled()))?;
    }
}

/// What a run produced.
enum Outcome {
    Rows(Rows),
    Changed(u64),
}

fn count(job: &Value) -> u64 {
    job["statistics"]["query"]["numDmlAffectedRows"].as_str().and_then(|count| count.parse().ok()).unwrap_or(0)
}

/// The job of the last `SELECT` among a script's statements.
fn last_select(children: &[Value]) -> Option<JobRef> {
    let number = |text: &Value| text.as_str().and_then(|text| text.parse::<u64>().ok()).unwrap_or(0);
    children
        .iter()
        .filter(|child| child["statistics"]["query"]["statementType"] == "SELECT")
        // Statements of one millisecond are told apart by the number their job's id ends in.
        .max_by_key(|child| {
            let index = child["jobReference"]["jobId"].as_str().and_then(|id| id.rsplit('_').next());
            (number(&child["statistics"]["creationTime"]), index.and_then(|index| index.parse::<u64>().ok()))
        })
        .and_then(JobRef::of)
}

/// The rows of a finished job, fetched from its start.
fn results(connection: &Connection, job: &JobRef, window: Window, cancelled: &dyn Fn() -> bool) -> Result<Option<Rows>, BackendError> {
    let reply = job::finished(&connection.api, job, Value::Null, window.max_results(), cancelled)
        .map_err(|error| read_error(error, cancelled()))?;
    collect(connection, job, reply, window, cancelled)
}

/// The fields of a request that say what runs, for `jobs.query` and `jobs.insert` alike.
pub(crate) fn query_fields(connection: &Connection, sql: &str, dataset: Option<&str>) -> Value {
    let mut fields = json!({ "query": sql, "useLegacySql": false });
    if let Some(dataset) = dataset {
        fields["defaultDataset"] = json!({ "projectId": connection.api.project, "datasetId": dataset });
    }
    if let Some(bytes) = connection.max_bytes_billed {
        fields["maximumBytesBilled"] = bytes.to_string().into();
    }
    fields
}

/// Runs a text that only reads.
fn read(
    connection: &Connection,
    query: &Value,
    script: bool,
    window: Window,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, BackendError> {
    let api = &connection.api;
    let failed = |error| read_error(error, cancelled());
    let (job, reply) = job::read(api, query, window.max_results(), cancelled).map_err(failed)?;
    // A script's own result is its last statement's; the last `SELECT` is asked of its jobs.
    if script {
        let children = job::get(api, &job, cancelled).and_then(|parent| job::children(api, &parent, cancelled)).map_err(failed)?;
        if let Some(child) = last_select(&children) {
            let rows = results(connection, &child, window, cancelled)?;
            return Ok(rows.map_or(Outcome::Changed(0), Outcome::Rows));
        }
    }
    Ok(collect(connection, &job, reply, window, cancelled)?.map_or(Outcome::Changed(0), Outcome::Rows))
}

/// Runs a text that may write, once.
fn write(
    connection: &Connection,
    query: Value,
    script: bool,
    window: Window,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, BackendError> {
    let api = &connection.api;
    let done = job::write(api, query, cancelled).map_err(write_error)?;
    let error = &done["status"]["errorResult"];
    if !error.is_null() {
        let error = crate::api::job_error(error);
        let earlier = if script { "; the statements of the script before the failing one may have been applied" } else { "" };
        if error.reason == "stopped" {
            return Err(Area::Query.error("interrupted", format!("the job was stopped: {}{earlier}", error.message)));
        }
        return Err(Area::Query.error("failed", format!("{}{earlier}", error.sentence())));
    }
    // From here on the statement has run: a failure to read its result must say so.
    let applied = |mut error: BackendError| {
        error.message = format!("the statement ran and its changes are applied, but its result could not be read: {}", error.message);
        error.retryable = false;
        error
    };
    let children = job::children(api, &done, cancelled).map_err(|error| applied(read_error(error, cancelled())))?;
    let changed = match children.is_empty() {
        true => count(&done),
        false => children.iter().map(count).sum(),
    };
    let shown = match last_select(&children) {
        Some(child) => Some(child),
        None if children.is_empty() && done["statistics"]["query"]["statementType"] == "SELECT" => JobRef::of(&done),
        None => None,
    };
    let rows = match shown {
        Some(job) => results(connection, &job, window, cancelled).map_err(applied)?,
        None => None,
    };
    Ok(rows.map_or(Outcome::Changed(changed), Outcome::Rows))
}

fn flag(request: &QueryRequest, name: &str) -> bool {
    request.payload.get(name).and_then(Value::as_bool) == Some(true)
}

fn refused(code: &'static str, message: impl Into<String>) -> BackendError {
    BackendError::with_code(code, message)
}

/// The text of the request, on the connection's project.
fn sql_of<'a>(project: &str, request: &'a QueryRequest) -> Result<&'a str, BackendError> {
    if request.database.as_deref().is_some_and(|database| !database.is_empty() && database != project) {
        return Err(refused("query.unsupported", "a BigQuery connection is one project: connect to the other one to query it"));
    }
    let sql = request.payload.get("sql").and_then(Value::as_str).unwrap_or_default().trim_ascii();
    match sql.is_empty() {
        true => Err(refused("query.bad_request", "missing SQL payload")),
        false => Ok(sql),
    }
}

/// Everything that can be refused before anything is sent.
fn plan(project: &str, request: &QueryRequest) -> Result<(Script, bool), BackendError> {
    let sql = sql_of(project, request)?;
    let script = split(sql).map_err(|reason| refused("query.failed", reason))?;
    if script.statements.is_empty() {
        return Err(refused("query.bad_request", "missing SQL payload"));
    }
    if flag(request, "read_only") && !script.statements.iter().all(|statement| statement.reads) {
        return Err(refused(codes::QUERY_READ_ONLY_VIOLATION, "a read-only execution takes queries only"));
    }
    if let (Some(reason), false) = (script.danger, flag(request, "confirmed")) {
        return Err(refused(codes::QUERY_CONFIRMATION_REQUIRED, reason));
    }
    let pageable = !flag(request, "run_to_end") && matches!(script.statements.as_slice(), [only] if only.reads);
    if request.offset > 0 && !pageable {
        return Err(refused(codes::QUERY_NOT_PAGEABLE, "only a single query can be paged; this statement runs once, at offset 0"));
    }
    Ok((script, pageable))
}

/// The dataset unqualified names are in: the tab's, else the address's.
fn dataset<'a>(connection: &'a Connection, request: &'a QueryRequest) -> Option<&'a str> {
    let asked = request.payload.get("schema").and_then(Value::as_str).filter(|schema| !schema.is_empty());
    asked.or(connection.dataset.as_deref())
}

fn page(rows: Rows, take: usize, pageable: bool) -> Result<QueryOutput, BackendError> {
    let (batch, columns, more) = rows.finish(take)?;
    Ok(QueryOutput {
        batch,
        columns,
        total_count: None,
        total_is_exact: false,
        flags: PageFlags { truncated: pageable && more, cancelled: false, read_only: true },
        context: (),
    })
}

/// The one row of an estimate, from a dry run's `Job`.
fn estimate_rows(job: &Value) -> Result<Rows, BackendError> {
    let statistics = &job["statistics"]["query"];
    let bytes = statistics["totalBytesProcessed"].as_str().or_else(|| job["statistics"]["totalBytesProcessed"].as_str());
    let accuracy = statistics["totalBytesProcessedAccuracy"].as_str().filter(|accuracy| !accuracy.is_empty());
    let fields = [
        json!({ "name": "bytes", "type": "INT64" }),
        json!({ "name": "accuracy", "type": "STRING" }),
        json!({ "name": "statement_type", "type": "STRING" }),
    ];
    let mut rows = Rows::new(&fields, 0, 1);
    rows.push(&json!({"f": [{"v": bytes}, {"v": accuracy.unwrap_or("UNKNOWN")}, {"v": statistics["statementType"]}]}))?;
    Ok(rows)
}

fn estimate(
    connection: &Connection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput, BackendError> {
    let sql = sql_of(&connection.api.project, request)?;
    if request.offset > 0 {
        return Err(refused(codes::QUERY_NOT_PAGEABLE, "an estimate is one row"));
    }
    connection.check_open(Area::Query)?;
    let guard = connection.lock(Area::Query)?;
    let active = operation.activate(guard)?;
    let cancelled = || active.cancel_requested();
    let query = query_fields(connection, sql, dataset(connection, request));
    let job = job::dry_run(&connection.api, &query, &cancelled).map_err(|error| read_error(error, cancelled()))?;
    page(estimate_rows(&job)?, 1, false)
}

pub(crate) fn open_query(
    connection: &Connection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput, BackendError> {
    match request.kind.as_str() {
        "sql" | "sql_query" => {}
        "sql_estimate" => return estimate(connection, request, operation),
        _ => return Err(refused("query.unsupported", "driver accepts kind=sql and sql_estimate")),
    }
    let (script, pageable) = plan(&connection.api.project, request)?;
    connection.check_open(Area::Query)?;
    let take = page_rows(request.limit);
    let offset = usize::try_from(request.offset).unwrap_or(usize::MAX);
    let mut window = Window { skip: offset, take, lookahead: pageable };
    let reads = script.statements.iter().all(|statement| statement.reads);
    let single: Option<&Statement> = match script.statements.as_slice() {
        [only] => Some(only),
        _ => None,
    };
    // A script goes as it was written; one statement goes without its `;`.
    let sql = match single {
        Some(statement) if pageable && statement.takes_limit => {
            window.skip = 0;
            statement.limited(window.keep() as u64, request.offset)
        }
        Some(statement) => statement.sql.clone(),
        None => sql_of(&connection.api.project, request)?.to_owned(),
    };
    let guard = connection.lock(Area::Query)?;
    let active = operation.activate(guard)?;
    let cancelled = || active.cancel_requested();
    if cancelled() {
        return Err(Area::Query.error("cancelled", "operation cancelled"));
    }
    let query = query_fields(connection, &sql, dataset(connection, request));
    if flag(request, "read_only") {
        // The server's own word on what the text is, beside the lexer's.
        let job = job::dry_run(&connection.api, &query, &cancelled).map_err(|error| read_error(error, cancelled()))?;
        let kind = job["statistics"]["query"]["statementType"].as_str().unwrap_or_default();
        if kind != "SELECT" {
            let kind = if kind.is_empty() { "of no stated type" } else { kind };
            return Err(refused(
                codes::QUERY_READ_ONLY_VIOLATION,
                format!("a read-only execution takes one SELECT: BigQuery calls this text {kind}"),
            ));
        }
    }
    let outcome = match reads {
        true => read(connection, &query, single.is_none(), window, &cancelled)?,
        false => write(connection, query, single.is_none(), window, &cancelled)?,
    };
    match outcome {
        Outcome::Rows(rows) => page(rows, take, pageable),
        Outcome::Changed(changed) => Ok(QueryOutput::command_complete(changed, ())),
    }
}
