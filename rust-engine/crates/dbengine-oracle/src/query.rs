//! Query execution under the shared SQL contract (`engine_driver_api::sql`).
//!
//! * `sql::analyze` decides what the text is: units sent one by one (SQL without its `;`, a
//!   PL/SQL block as written, a `/` line ends a unit). Only a single pure read is pageable. When
//!   it has a top-level `ORDER BY` and nothing that cannot be followed by `OFFSET`, the server
//!   pages it (`OFFSET n ROWS FETCH NEXT limit+1 ROWS ONLY`, Oracle 12c and later); otherwise it
//!   runs as written and the rows before `offset` are skipped as they arrive (never buffered). At
//!   `limit + 1` rows the rest is not read: the cursor is closed, so `SELECT * FROM big_table`
//!   is not read to its end for a page of 200. Anything else runs once: `offset > 0` is refused
//!   with `query.not_pageable`.
//! * A script's page is the rows of its LAST statement that has a result set.
//! * `limit == 0` is the default page of 200 rows, pages are capped at 100 000, and at most one
//!   page (+1 lookahead row) is ever buffered.
//! * Dangerous statements need `payload.confirmed == true` (`query.confirmation_required`).
//! * `payload.read_only` runs the text in a `SET TRANSACTION READ ONLY` scope (rolled back at
//!   the end) and refuses before anything runs what the scope does not stop: transaction
//!   control, a script with a write, PL/SQL.
//! * Oracle has no autocommit on the wire, so the driver commits every statement that is not a
//!   query, unless the user manages a transaction (`SET TRANSACTION`, `SAVEPOINT` until
//!   `COMMIT`/`ROLLBACK`).
//! * A statement without a result set reports the rows it affected.

use crate::conn::{Area, Failure, OraConnection};
use crate::convert::Collector;
use crate::sql::{analyze, lex_options, tx_effect, unit_text, with_offset_fetch, Analysis, TxEffect};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageColumn, PageFlags, QueryRequest};
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use oracledb::Connection;
use std::borrow::Cow;

/// Rows of a page when the request says `limit: 0`.
const DEFAULT_PAGE_ROWS: u64 = 200;
/// No page is larger than this, whatever the request asks.
const MAX_PAGE_ROWS: u64 = 100_000;
/// Rows the client asks the server for in one round trip.
const MAX_FETCH_ROWS: u64 = 5000;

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

/// Runs `request` on the connection and returns the page.
pub(crate) fn open_query(
    connection: &OraConnection,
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
    active.arm();
    if active.cancel_requested() {
        return Err(Failure::Cancelled.error(Area::Query));
    }
    let conn = active
        .conn
        .take()
        .ok_or_else(|| BackendError::with_code(Area::Query.not_connected(), "connection closed"))?;
    let mut user_txn = active.user_txn;
    let result = execute(&conn, &job, &mut user_txn);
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
            active.conn = Some(conn);
            Err(error)
        }
        Err(RunError::Ora(error)) => match Failure::of(Area::Query, active.cancel_requested(), &error) {
            Failure::Lost(error) => {
                // A lost connection is closed for good: every later call says so.
                active.mark_broken();
                Err(error)
            }
            other => {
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

fn execute(conn: &Connection, job: &Job<'_>, user_txn: &mut bool) -> Result<Outcome, RunError> {
    // A read-only scope needs a transaction of its own: inside one the user manages, the text
    // was already checked and only reads can run.
    let scoped = job.read_only && !*user_txn && conn.execute("SET TRANSACTION READ ONLY", &[]).is_ok();
    let result = run(conn, job, user_txn);
    if scoped {
        let _ = conn.rollback();
    }
    result
}

fn run(conn: &Connection, job: &Job<'_>, user_txn: &mut bool) -> Result<Outcome, RunError> {
    let lex = lex_options();
    let pageable = job.analysis.pageable && !job.run_to_end;
    let mut kept: Option<Set> = None;
    let mut affected = 0_u64;
    for unit in &job.analysis.units {
        let text = unit_text(job.sql, unit);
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
        let fetch = u32::try_from(job.limit.saturating_add(1).clamp(100, MAX_FETCH_ROWS)).unwrap_or(100);
        let prepared = conn.statement(&statement)?.fetch_array_size(fetch).prefetch_rows(fetch).build()?;
        if prepared.is_query() {
            let cursor = prepared.query(&[])?;
            let mut current = Set {
                collector: Collector::new(cursor.columns(), job.limit),
                skip,
                more: false,
            };
            for row in cursor {
                let row = row?;
                if current.skip > 0 {
                    current.skip -= 1;
                } else if (current.collector.rows() as u64) < job.limit {
                    current.collector.push_row(&row)?;
                } else {
                    current.more = true;
                    if stop_at_page_end {
                        break;
                    }
                }
            }
            kept = Some(current);
        } else {
            let mut prepared = prepared;
            affected = prepared.execute(&[])?.rows_affected();
            match tx_effect(text, &lex) {
                TxEffect::Opens => *user_txn = true,
                TxEffect::Ends => *user_txn = false,
                TxEffect::None => {}
            }
            // Oracle has no autocommit on the wire: what a statement wrote is committed, unless
            // the user keeps the transaction open.
            if !*user_txn {
                conn.commit()?;
            }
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
