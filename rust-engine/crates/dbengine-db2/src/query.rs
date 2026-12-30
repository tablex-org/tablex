//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * `sql::analyze` decides what the text is: units sent one by one (SQL without its `;`, a
//!   compound block as written). Only a single pure read is pageable. When it has a top-level
//!   `ORDER BY` and nothing that cannot be followed by `OFFSET`, the server pages it
//!   (`OFFSET n ROWS FETCH FIRST limit+1 ROWS ONLY`); otherwise it runs as written and the rows
//!   before `offset` are skipped as they arrive (never buffered). At `limit + 1` rows the rest is
//!   not read: the cursor is closed, so `SELECT * FROM big_table` is not read to its end for a page
//!   of 200. Anything else runs once: `offset > 0` is refused with `query.not_pageable`.
//! * A script's page is the rows of its LAST statement that has a result set.
//! * `limit == 0` is the default page of 200 rows, pages are capped at 100 000, and at most one
//!   page (+1 lookahead row) is ever buffered.
//! * Dangerous statements need `payload.confirmed == true` (`query.confirmation_required`).
//! * `payload.read_only` refuses before anything runs what could write (anything but a pure read,
//!   transaction control, a compound block), and rolls the unit of work back when the run ends, so
//!   even a function that writes leaves nothing behind. Db2 has no read-only transaction to open.
//! * The client never commits by itself and Db2 has no autocommit on the wire, so the driver
//!   commits after every statement, unless the user manages a transaction (`BEGIN TRANSACTION`,
//!   `START TRANSACTION` or `SAVEPOINT` until `COMMIT`/`ROLLBACK`): a query is committed too, so the
//!   session holds no locks between calls. `BEGIN TRANSACTION` sends nothing (Db2 starts a unit of
//!   work with the first statement), `COMMIT` and `ROLLBACK` are the client's commands.
//! * A statement without a result set reports the rows it affected.

use crate::conn::{Area, Db2Connection, Failure};
use crate::convert::Collector;
use crate::sql::{analyze, lex_options, tx_effect, with_offset_fetch, Analysis, TxEffect};
use engine_drda::{Connection, Error as DrdaError};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use std::borrow::Cow;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
/// No page is larger than this, whatever the request asks.
const MAX_PAGE_ROWS: u64 = 100_000;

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

/// Why `execute` stopped.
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

/// Runs `request` on the connection and returns the page.
pub(crate) fn open_query(
    connection: &Db2Connection,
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
    let read_only = flag(request, "read_only");
    if read_only {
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
        read_only,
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
    let result = execute(&mut conn, &job, &mut user_txn, &cancelled);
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
        Err(RunError::Drda(error)) => match Failure::of(Area::Query, active.cancel_requested(), &error) {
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
                Err(other.error(Area::Query))
            }
        },
    }
}

/// One result set being read: its rows so far and how many to skip.
struct Set {
    collector: Collector,
    skip: u64,
    /// A row past the page was seen.
    more: bool,
}

fn execute(
    conn: &mut Connection,
    job: &Job<'_>,
    user_txn: &mut bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, RunError> {
    let result = run(conn, job, user_txn, cancelled);
    if job.read_only && !*user_txn && result.is_ok() {
        // Whatever a function the text calls may have written is undone with the run.
        conn.rollback()?;
    }
    result
}

fn run(
    conn: &mut Connection,
    job: &Job<'_>,
    user_txn: &mut bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Outcome, RunError> {
    let lex = lex_options();
    let pageable = job.analysis.pageable && !job.run_to_end;
    let mut kept: Option<Set> = None;
    let mut affected = 0_u64;
    for unit in &job.analysis.units {
        // A cancel that came before this statement started has nothing to interrupt: the server
        // only stops a statement that is running.
        if cancelled() {
            return Err(Failure::Cancelled.error(Area::Query).into());
        }
        let text = &job.sql[unit.range.clone()];
        let effect = tx_effect(text, &lex);
        // Db2 has no BEGIN, and COMMIT and ROLLBACK are commands of the client, not dynamic statements.
        match effect {
            TxEffect::Begin => {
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
            TxEffect::Opens | TxEffect::None => {}
        }
        let (statement, skip, server_paged) = if pageable && job.offset > 0 {
            match with_offset_fetch(text, &lex, job.offset, job.limit) {
                Some(paged) => (Cow::Owned(paged), 0, true),
                None => (Cow::Borrowed(text), job.offset, false),
            }
        } else {
            (Cow::Borrowed(text), 0, false)
        };
        // Only a statement the client pages may be stopped at the page's end.
        let stop_at_page_end = pageable && !server_paged;
        let mut cursor = conn.query(&statement)?;
        if cursor.columns().is_empty() {
            affected = cursor.rows_affected().unwrap_or(0);
            drop(cursor);
            if effect == TxEffect::Opens {
                *user_txn = true;
            }
            // The client never commits: what a statement wrote is committed, unless the user keeps
            // the transaction open.
            if !*user_txn && !job.read_only {
                conn.commit()?;
            }
            continue;
        }
        let mut current = Set {
            collector: Collector::new(cursor.columns(), job.limit),
            skip,
            more: false,
        };
        let mut failed: Option<BackendError> = None;
        let mut stop = false;
        while !stop && failed.is_none() {
            let more = cursor.fetch(|row| {
                if failed.is_some() || stop {
                    return;
                }
                if current.skip > 0 {
                    current.skip -= 1;
                } else if (current.collector.rows() as u64) < job.limit {
                    if let Err(error) = current.collector.push_row(row) {
                        failed = Some(error);
                    }
                } else {
                    current.more = true;
                    stop = stop_at_page_end;
                }
            })?;
            if !more {
                break;
            }
        }
        if let Some(error) = failed {
            return Err(error.into());
        }
        // Closes a cursor that was stopped at the page's end: the server frees it.
        cursor.close()?;
        kept = Some(current);
        if !*user_txn && !job.read_only {
            conn.commit()?;
        }
    }
    match kept {
        Some(set) => {
            let truncated = set.more && pageable;
            let (batch, columns) = set.collector.finish()?;
            Ok(Outcome::Rows {
                batch,
                columns,
                truncated,
            })
        }
        None => Ok(Outcome::Command { affected_rows: affected }),
    }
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
