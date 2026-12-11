//! Explain on Firebird: the plan is no statement's result. The server has no `EXPLAIN`; a client prepares the statement and asks for
//! its plan, and the driver does that in `describe_object` with `{"kind": "plan", "sql": ..}` (nothing is executed, on the metadata
//! attachment: it never waits behind a running statement, and a manual transaction of the tab neither sees it nor is changed by it).
//! The answer is `{legacy, explained, truncated}`; `engine_plan` turns it into the same plan tree every other server's Explain shows.
//!
//! The run is a tab's run like any other Explain (`start_sql_run`: the status, the Error Log, the lost-connection handling); only the
//! worker differs, so this takes over where `run_driver_sql_query` would open a query.

use std::sync::Arc;

use super::drivers::{DriverQueryError, ExplainRun, ExplainRunError, SqlRun};
use super::transaction::Reporting;
use super::*;
use engine_plan::{Plan, PlanRows};

/// The one row `engine_plan` reads a Firebird plan from (`PlanFormat::Describe`): what `describe_object` answered, as text.
fn plan_rows(answer: &serde_json::Value) -> PlanRows {
    let text = |key: &str| answer.get(key).and_then(serde_json::Value::as_str).map(str::to_owned);
    let truncated = answer.get("truncated").and_then(serde_json::Value::as_bool).unwrap_or(false);
    PlanRows {
        columns: ["legacy", "explained", "truncated"].map(String::from).to_vec(),
        rows: vec![vec![text("legacy"), text("explained"), Some(truncated.to_string())]],
    }
}

/// Asks the driver for the plan of `sql` and reads it. Blocking.
fn read_plan(session: &engine_driver_host::SharedDriverSession, explain: ExplainRun, sql: &str) -> Result<Plan, ExplainRunError> {
    let answer = session
        .describe_object(&serde_json::json!({ "kind": "plan", "sql": sql }))
        .map_err(|error| ExplainRunError::Query(DriverQueryError::Driver(error)))?;
    Plan::parse(explain.dialect, explain.mode, &plan_rows(&answer)).map_err(ExplainRunError::Plan)
}

impl AppRoot {
    /// The Explain run of a Firebird tab: asks for the plan off the UI thread and lands it as `finish_explain_run` does for every
    /// other server.
    pub(super) fn run_firebird_plan(
        &mut self,
        run: crate::query::QueryRunId,
        request: SqlRun,
        explain: ExplainRun,
        session: Arc<engine_driver_host::SharedDriverSession>,
        reporting: Reporting,
        cx: &mut Context<Self>,
    ) {
        let tab_id = request.tab_id;
        let sql = request.sql.clone();
        let work = cx.background_executor().spawn(async move { smol::unblock(move || read_plan(&session, explain, &sql)).await });
        let task = cx.spawn(async move |this, cx| {
            let outcome = work.await;
            let _ = this.update(cx, |this, cx| {
                // Asking for a plan only reads (an Estimate: nothing runs), so a session that was lost under it reconnects and the
                // plan is asked for again, once, as a read run does. (Smart commit has nothing to undo here: it never switches a
                // tab for an Explain, and nothing is sent in the tab's transaction.)
                if let Err(ExplainRunError::Query(error)) = &outcome {
                    if this.retry_run_after_loss(run, &request, error, reporting.route, cx) {
                        return;
                    }
                }
                this.transactions_report(reporting, |this| this.finish_explain_run(run, request, explain, outcome, cx));
                this.release_own_session_if_unwanted(tab_id, cx);
                cx.notify();
            });
        });
        self.query_tasks.tasks.insert(tab_id, task);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_plan::{ExplainDialect, ExplainMode};

    #[test]
    fn the_answer_of_describe_object_becomes_the_row_the_plan_parser_reads() {
        let answer = serde_json::json!({ "legacy": "PLAN (T NATURAL)", "explained": null, "truncated": false });
        let rows = plan_rows(&answer);
        assert_eq!(rows.rows, [[Some("PLAN (T NATURAL)".to_owned()), None, Some("false".to_owned())]]);
        let plan = Plan::parse(ExplainDialect::Firebird, ExplainMode::Estimate, &rows).unwrap();
        assert_eq!((plan.nodes.len(), plan.nodes[1].operation.as_str()), (2, "NATURAL"));
        // A statement with no plan, and an answer of another shape, are an empty one: an error, not a crash.
        let none = plan_rows(&serde_json::json!({ "legacy": null, "explained": null }));
        assert!(Plan::parse(ExplainDialect::Firebird, ExplainMode::Estimate, &none).is_err());
        assert!(Plan::parse(ExplainDialect::Firebird, ExplainMode::Estimate, &plan_rows(&serde_json::json!("x"))).is_err());
        let cut = plan_rows(&serde_json::json!({ "legacy": null, "explained": "Select Expression\n    -> Table \"T\" Full Scan", "truncated": true }));
        assert_eq!(Plan::parse(ExplainDialect::Firebird, ExplainMode::Estimate, &cut).unwrap().warnings.len(), 1);
    }
}
