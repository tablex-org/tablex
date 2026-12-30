//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * `sql::analyze` decides what the text is: units sent one by one (SQL without its terminator, a
//!   PSQL block as written; `SET TERM` is read, not sent). Only a single pure read is pageable. When it
//!   has a top-level `ORDER BY` and nothing that cannot be followed by `OFFSET`, the server pages it
//!   (`OFFSET n ROWS FETCH FIRST limit+1 ROWS ONLY`); otherwise it runs as written and the rows before
//!   `offset` are skipped as they arrive (never buffered). At `limit + 1` rows the rest is not read: the
//!   cursor is closed, so `SELECT * FROM big_table` is not read to its end for a page of 200. Anything
//!   else runs once: `offset > 0` is refused with `query.not_pageable`.
//! * A script's page is the rows of its LAST statement that has a result set (`SELECT`, a selectable
//!   `EXECUTE BLOCK`, `EXECUTE PROCEDURE` or `INSERT .. RETURNING` with output).
//! * `limit == 0` is the default page of 200 rows, pages are capped at 100 000, and at most one page
//!   (+1 lookahead row) is ever buffered.
//! * Dangerous statements need `payload.confirmed == true` (`query.confirmation_required`).
//! * `payload.read_only` refuses before anything runs what could write (anything but a pure read,
//!   transaction control, a PSQL block) and runs in a `READ ONLY` transaction: Firebird refuses a write
//!   of anything the text calls, so nothing is left behind. Inside the user's own transaction, whose mode
//!   cannot change, the text runs in a savepoint that is rolled back to, so what it wrote is undone (a
//!   generator it advanced is not).
//! * A page after the first (`offset > 0`) runs the same way (read only), so that a selectable procedure
//!   that writes is not run again for every page: the server refuses it and the page is
//!   `query.not_pageable`.
//! * Every statement runs in a transaction of its own (read committed, record versions, wait on locks)
//!   that is committed after it, unless the user manages one (`SET TRANSACTION`, `START TRANSACTION`,
//!   `SAVEPOINT` until `COMMIT`/`ROLLBACK`): then the statements run in it. `COMMIT` and `ROLLBACK`
//!   (with `RETAIN`) are the client's commands; `SET TRANSACTION` opens the transaction with its
//!   options (`sql::transaction_options`).
//! * A statement without a result set reports the rows it affected.

use crate::conn::{is_read_only_violation, next_savepoint, read_only, read_write, Area, FbConnection, Failure};
use crate::convert::Collector;
use crate::sql::{analyze, lex_options, transaction_options, tx_effect, with_offset_fetch, Analysis, TxEffect};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::sql::{classify, SqlLexOptions};
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use rsfbclient::{ColumnDesc, Execute, FbError, SimpleConnection, StatementRun};
use std::borrow::Cow;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
/// No page is larger than this, whatever the request asks.
const MAX_PAGE_ROWS: u64 = 100_000;
/// Rows read at a time while skipping to `offset`, and while draining a result.
const SKIP_CHUNK: u64 = 1000;

/// The page size a request's `limit` stands for.
pub(crate) fn page_rows(limit: u64) -> u64 {
    match limit {
        0 => DEFAULT_PAGE_ROWS,
        limit => limit.min(MAX_PAGE_ROWS),
    }
}

fn flag(request: &QueryRequest, name: &str) -> bool {
    request.payload.get(name).and_then(serde_json::Value::as_bool) == Some(true)
}

enum Outcome {
    Rows {
        batch: arrow_array::RecordBatch,
        columns: Vec<PageColumn>,
        truncated: bool,
    },
    Command {
        affected_rows: u64,
    },
}

struct Job<'a> {
    sql: &'a str,
    analysis: &'a Analysis,
    offset: u64,
    limit: u64,
    run_to_end: bool,
    read_only: bool,
}

impl Job<'_> {
    /// The text runs where nothing may be written: when the caller asks for it (`read_only`), and
    /// when it is a page after the first (a page that is read again must not repeat what the text
    /// writes).
    fn read_only_scope(&self) -> bool {
        self.read_only || self.offset > 0
    }
}

/// Why `execute` stopped.
enum RunError {
    Fb(FbError),
    Other(BackendError),
}

impl From<FbError> for RunError {
    fn from(error: FbError) -> Self {
        Self::Fb(error)
    }
}

impl From<BackendError> for RunError {
    fn from(error: BackendError) -> Self {
        Self::Other(error)
    }
}

/// Runs `request` on the connection and returns the page.
pub(crate) fn open_query(
    connection: &FbConnection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput, BackendError> {
    if request.kind != "sql" && request.kind != "sql_query" {
        return Err(BackendError::with_code("query.unsupported", "driver accepts kind=sql"));
    }
    let sql = request
        .payload
        .get("sql")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if sql.trim().is_empty() {
        return Err(BackendError::with_code("query.bad_request", "missing SQL payload"));
    }
    let analysis = analyze(sql, &lex_options());
    let read_only_run = flag(request, "read_only");
    if read_only_run {
        if let Some(why) = &analysis.read_only_refusal {
            return Err(BackendError::with_code(codes::QUERY_READ_ONLY_VIOLATION, why.clone()));
        }
    }
    if let Some(reason) = analysis.danger {
        if !flag(request, "confirmed") {
            return Err(BackendError::with_code(codes::QUERY_CONFIRMATION_REQUIRED, reason));
        }
    }
    if !analysis.pageable && request.offset > 0 {
        return Err(BackendError::with_code(
            codes::QUERY_NOT_PAGEABLE,
            "only a single read-only statement can be paged; this statement runs once, at offset 0",
        ));
    }
    if analysis.units.is_empty() {
        return Ok(QueryOutput::command_complete(0, ()));
    }
    let job = Job {
        sql,
        analysis: &analysis,
        offset: request.offset,
        limit: page_rows(request.limit),
        run_to_end: flag(request, "run_to_end"),
        read_only: read_only_run,
    };
    let guard = connection.lock(Area::Query)?;
    // `active` owns the connection guard: the operation stops being active before the
    // connection is released.
    let mut active = operation.activate(guard)?;
    if active.cancel_requested() {
        return Err(Failure::Cancelled.error(Area::Query));
    }
    let mut conn = active
        .conn
        .take()
        .ok_or_else(|| BackendError::with_code(Area::Query.not_connected(), "connection closed"))?;
    let mut user_txn = active.user_txn;
    let _running = connection.calls.start();
    let cancelled = || active.cancel_requested();
    let result = run(&mut conn, &job, &mut user_txn, &cancelled);
    active.user_txn = user_txn;
    match result {
        Ok(outcome) => {
            active.conn = Some(conn);
            match outcome {
                Outcome::Command { affected_rows } => Ok(QueryOutput::command_complete(affected_rows, ())),
                // A statement that "succeeded" while a cancel was requested did not produce
                // the rows the caller asked for.
                Outcome::Rows { .. } if active.cancel_requested() => Err(Failure::Cancelled.error(Area::Query)),
                Outcome::Rows {
                    batch,
                    columns,
                    truncated,
                } => Ok(QueryOutput {
                    batch,
                    columns,
                    total_count: None,
                    total_is_exact: false,
                    flags: PageFlags {
                        truncated,
                        cancelled: false,
                        read_only: true,
                    },
                    context: (),
                }),
            }
        }
        Err(RunError::Other(error)) => {
            // A cancel between statements or a result that cannot be collected leaves a write of the run
            // pending: undo it, or the next statement's commit would make it final.
            if !user_txn {
                let _ = conn.rollback();
            }
            active.conn = Some(conn);
            Err(error)
        }
        Err(RunError::Fb(error)) => match Failure::of(Area::Query, active.cancel_requested(), conn.is_attached(), &error) {
            Failure::Lost(error) => {
                // A lost connection is closed for good: every later call says so.
                active.mark_broken();
                Err(error)
            }
            other => {
                // Outside the user's transaction nothing of the failed run stays pending.
                if !user_txn {
                    let _ = conn.rollback();
                }
                active.conn = Some(conn);
                // A page after the first runs read only, so that what the text writes is never
                // repeated: a text that writes cannot be paged.
                Err(if job.offset > 0 && is_read_only_violation(&error) {
                    BackendError::with_code(
                        codes::QUERY_NOT_PAGEABLE,
                        "this statement writes (the server refused it in a read-only transaction), so it cannot be paged: it runs once, at offset 0",
                    )
                } else {
                    other.error(Area::Query)
                })
            }
        },
    }
}

/// The rows of one result set being read.
struct Page {
    collector: Collector,
    /// A row past the page was seen.
    more: bool,
}

fn bad(message: impl Into<String>) -> RunError {
    RunError::Other(BackendError::with_code("query.bad_request", message))
}

fn run(
    conn: &mut SimpleConnection,
    job: &Job<'_>,
    user_txn: &mut bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, RunError> {
    let lex = lex_options();
    let pageable = job.analysis.pageable && !job.run_to_end;
    let mut kept: Option<Page> = None;
    let mut affected = 0_u64;
    for unit in &job.analysis.units {
        // A cancel that came before this statement started has nothing to interrupt: the server
        // only stops a statement that is running.
        if cancelled() {
            return Err(Failure::Cancelled.error(Area::Query).into());
        }
        let text = &job.sql[unit.range.clone()];
        let effect = tx_effect(text, &lex);
        // `SET TRANSACTION` is an isql command, `COMMIT` and `ROLLBACK` are not dynamic SQL: the
        // client does them.
        match effect {
            TxEffect::Begin => {
                if *user_txn {
                    return Err(bad("a transaction is already open: COMMIT or ROLLBACK it first"));
                }
                let configuration = transaction_options(text, &lex, if job.read_only { read_only() } else { read_write() }).map_err(bad)?;
                conn.begin_transaction_config(configuration)?;
                *user_txn = true;
                continue;
            }
            TxEffect::Commit => {
                conn.commit()?;
                *user_txn = false;
                continue;
            }
            TxEffect::Rollback => {
                conn.rollback()?;
                *user_txn = false;
                continue;
            }
            TxEffect::CommitRetain => {
                conn.commit_retaining()?;
                continue;
            }
            TxEffect::RollbackRetain => {
                conn.rollback_retaining()?;
                continue;
            }
            TxEffect::Opens | TxEffect::None => {}
        }
        if !*user_txn {
            conn.begin_transaction_config(if job.read_only_scope() { read_only() } else { read_write() })?;
        }
        // A text that must not write but runs in the user's own transaction (whose mode cannot be
        // changed) runs inside a savepoint that is rolled back to afterwards: whatever the text
        // wrote (a selectable procedure that writes) is undone and the user's work stays. A generator
        // is not transactional: a `GEN_ID` it called is not undone.
        let savepoint = if *user_txn && job.read_only_scope() && effect == TxEffect::None {
            let name = format!("tablex_read_only_{}", next_savepoint());
            conn.execute(&format!("SAVEPOINT {name}"), ())?;
            Some(name)
        } else {
            None
        };
        let ran = run_unit(conn, job, text, effect, &lex, pageable, user_txn, cancelled, &mut kept, &mut affected);
        if let Some(name) = savepoint {
            let undone = conn
                .execute(&format!("ROLLBACK TO SAVEPOINT {name}"), ())
                .and_then(|_| conn.execute(&format!("RELEASE SAVEPOINT {name}"), ()));
            // A failed statement is what is reported; a good one whose writes could not be undone is not good.
            if ran.is_ok() {
                undone?;
            }
        }
        ran?;
        // What the statement wrote is committed, unless the user keeps the transaction open.
        if !*user_txn {
            conn.commit()?;
        }
    }
    match kept {
        Some(page) => {
            let truncated = page.more && pageable;
            let (batch, columns) = page.collector.finish()?;
            Ok(Outcome::Rows {
                batch,
                columns,
                truncated,
            })
        }
        None => Ok(Outcome::Command { affected_rows: affected }),
    }
}

/// Runs one statement of the text (its transaction is open) and keeps its rows or the rows it affected.
#[allow(clippy::too_many_arguments)]
fn run_unit(
    conn: &mut SimpleConnection,
    job: &Job<'_>,
    text: &str,
    effect: TxEffect,
    lex: &SqlLexOptions,
    pageable: bool,
    user_txn: &mut bool,
    cancelled: &dyn Fn() -> bool,
    kept: &mut Option<Page>,
    affected: &mut u64,
) -> Result<(), RunError> {
    // A statement the lexer does not know for a read is prepared once, and run the way the server
    // classifies it.
    let ran = if classify(text, lex).pageable {
        StatementRun::Select
    } else {
        conn.run_statement(text)?
    };
    match ran {
        StatementRun::Select => {
            let (statement, skip) = if pageable && job.offset > 0 {
                match with_offset_fetch(text, lex, job.offset, job.limit) {
                    Some(paged) => (Cow::Owned(paged), 0),
                    None => (Cow::Borrowed(text), job.offset),
                }
            } else {
                (Cow::Borrowed(text), 0)
            };
            // Whatever is not paged is a script's statement: read to its end.
            *kept = Some(read_page(conn, &statement, skip, job.limit, !pageable, cancelled)?);
        }
        StatementRun::Row(columns, row) => {
            let mut collector = Collector::new(&columns, job.limit);
            collector.push_row(&row)?;
            *kept = Some(Page { collector, more: false });
        }
        StatementRun::Affected(rows) => {
            *affected = rows as u64;
            if effect == TxEffect::Opens {
                *user_txn = true;
            }
        }
    }
    Ok(())
}

/// Opens a cursor on `statement`, skips `skip` rows, keeps `limit` and reports whether a row follows.
/// With `drain` the cursor is read to its end (the rest dropped), as a script's statement must be;
/// without it the cursor is closed at the page's end and the server frees it.
fn read_page(
    conn: &mut SimpleConnection,
    statement: &str,
    skip: u64,
    limit: u64,
    drain: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Page, RunError> {
    let mut query = conn.query_paged(statement, Vec::new())?;
    let descriptors: Vec<ColumnDesc> = query.column_descriptors().to_vec();
    let mut collector = Collector::new(&descriptors, limit);
    let mut more = true;
    let mut to_skip = skip;
    // The rows before the page are passed over without reading their blobs.
    while to_skip > 0 && more {
        let chunk = to_skip.min(SKIP_CHUNK) as usize;
        let skipped = query.skip(chunk)?;
        to_skip -= skipped as u64;
        more = skipped == chunk;
        if cancelled() {
            return Err(Failure::Cancelled.error(Area::Query).into());
        }
    }
    let mut has_more = false;
    if more {
        let (rows, ahead) = query.fetch(limit as usize)?;
        for row in &rows {
            collector.push_row(row)?;
        }
        has_more = ahead;
        // A failure found while reading ahead is the statement's: not a page that "has more".
        query.check_error()?;
        // The rest of a script's result is dropped, its blobs unread.
        while drain && has_more {
            let skipped = query.skip(SKIP_CHUNK as usize)?;
            if cancelled() {
                return Err(Failure::Cancelled.error(Area::Query).into());
            }
            has_more = skipped == SKIP_CHUNK as usize;
        }
    }
    // Closes a cursor that was stopped at the page's end: the server frees it.
    query.close()?;
    Ok(Page { collector, more: has_more })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_sizes_default_and_cap() {
        assert_eq!(page_rows(0), 200);
        assert_eq!(page_rows(7), 7);
        assert_eq!(page_rows(10_000_000), 100_000);
    }
}
