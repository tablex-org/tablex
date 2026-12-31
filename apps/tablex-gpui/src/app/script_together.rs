//! Run Queries at Once: the queries of a script run at the same time, each with its result, for reads that do not depend on each other.
//!
//! A session of a driver runs one statement at a time, so the queries run on up to [`AT_ONCE`] sessions of their own, opened for the run
//! and closed at its end. That is why it is a command of its own and not how every script runs: another session does not see the tab's
//! temporary tables, its `SET`, or what an open transaction has changed, and only statements that read may run in any order. What the run
//! did is shown as a script's: a tab per result, in the order of the text, and Statistics.
//!
//! * A session that cannot be opened (the server's limit) leaves its share to the others; the run fails only when none opens.
//! * "On error in a script": Stop starts no further query, and those running finish; Continue runs them all.
//! * The query timeout is each query's own. Cancel, closing the tab, and anything else that ends the run cancels what is on its way.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::drivers::SqlRun;
use super::file_run::executor::DriverExecutor;
use super::file_run::run::Failure;
use super::structure_edit::apply::{sqlite_is_in_memory, ApplyControl};
use super::*;
use crate::connections::ConnectionKind;
use crate::script_run::{one_line, StatementOutcome};
use crate::settings::OnScriptError;

/// Queries that run at the same time.
const AT_ONCE: usize = 4;
/// How often the queries' time limits are looked at.
const LIMIT_CHECK: Duration = Duration::from_millis(250);

/// A session that runs one query at a time.
trait Reader {
    fn read(&mut self, sql: &str, control: Arc<ApplyControl>) -> Result<StatementOutcome, Failure>;
}

type OpenReader = Box<dyn FnOnce() -> Result<Box<dyn Reader>, String> + Send>;

#[derive(Default)]
struct Slot {
    started: Option<Instant>,
    timed_out: bool,
    ended: Option<(Duration, StatementOutcome)>,
}

struct Shared {
    slots: Mutex<Vec<Slot>>,
    controls: Vec<Arc<ApplyControl>>,
    next: AtomicUsize,
    /// No further query starts.
    stop: AtomicBool,
    /// Every session is closed.
    over: AtomicBool,
    /// Why a session could not be opened.
    refused: Mutex<Option<String>>,
}

impl Shared {
    fn new(queries: usize) -> Arc<Self> {
        Arc::new(Self {
            slots: Mutex::new((0..queries).map(|_| Slot::default()).collect()),
            controls: (0..queries).map(|_| Arc::default()).collect(),
            next: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            over: AtomicBool::new(false),
            refused: Mutex::new(None),
        })
    }

    fn slots(&self) -> MutexGuard<'_, Vec<Slot>> {
        self.slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A query is left to start.
    fn has_work(&self) -> bool {
        !self.stop.load(Ordering::SeqCst) && self.next.load(Ordering::SeqCst) < self.controls.len()
    }

    /// The next query, which starts now.
    fn take(&self) -> Option<usize> {
        // Under the lock, so a stop and a start cannot pass each other: `settled` counts what has started.
        let mut slots = self.slots();
        if self.stop.load(Ordering::SeqCst) {
            return None;
        }
        let at = self.next.fetch_add(1, Ordering::SeqCst);
        slots.get_mut(at)?.started = Some(Instant::now());
        Some(at)
    }

    fn end(&self, at: usize, outcome: StatementOutcome, on_error: OnScriptError) {
        let mut slots = self.slots();
        if matches!(outcome, StatementOutcome::Failed { .. }) && on_error == OnScriptError::Stop {
            self.stop.store(true, Ordering::SeqCst);
        }
        let slot = &mut slots[at];
        slot.ended = Some((slot.started.map(|started| started.elapsed()).unwrap_or_default(), outcome));
    }

    /// Nothing runs and nothing will start: the results can be shown, whether or not the sessions are closed.
    fn settled(&self) -> bool {
        let slots = self.slots();
        let stopped = self.stop.load(Ordering::SeqCst);
        self.over.load(Ordering::SeqCst) || slots.iter().all(|slot| slot.ended.is_some() || (stopped && slot.started.is_none()))
    }

    fn done(&self) -> usize {
        self.slots().iter().filter(|slot| slot.ended.is_some()).count()
    }

    /// The queries that have run for `limit` and were not stopped for it yet.
    fn overdue(&self, limit: Duration) -> Vec<Arc<ApplyControl>> {
        let mut overdue = Vec::new();
        for (slot, control) in self.slots().iter_mut().zip(&self.controls) {
            if !slot.timed_out && slot.ended.is_none() && slot.started.is_some_and(|started| started.elapsed() >= limit) {
                slot.timed_out = true;
                overdue.push(Arc::clone(control));
            }
        }
        overdue
    }

    fn timed_out(&self, at: usize) -> bool {
        self.slots()[at].timed_out
    }

    /// How each query ended, in the order of the script; `None` for one that did not start. One still on its way is cancelled.
    fn take_outcomes(&self) -> Vec<Option<(Duration, StatementOutcome)>> {
        let mut refused = self.refused.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        self.slots()
            .iter_mut()
            .map(|slot| match (slot.ended.take(), slot.started) {
                (Some(ended), _) => Some(ended),
                (None, Some(started)) => Some((started.elapsed(), StatementOutcome::Failed { message: String::new(), cancelled: true, fatal: true })),
                // Left behind with nothing cancelled: no session was there to take it.
                (None, None) if !self.stop.load(Ordering::SeqCst) => refused.take().map(|message| (Duration::ZERO, StatementOutcome::Failed { message, cancelled: false, fatal: true })),
                (None, None) => None,
            })
            .collect()
    }
}

/// The queries of a script that run at once. Dropped before they ended, it cancels them.
pub(crate) struct Together {
    shared: Arc<Shared>,
    started: Instant,
}

impl std::fmt::Debug for Together {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Together").field("done", &self.shared.done()).finish_non_exhaustive()
    }
}

impl Together {
    /// Queries that have ended.
    pub(crate) fn done(&self) -> usize {
        self.shared.done()
    }

    /// What the queries did, and the time the run took.
    pub(crate) fn outcomes(&self) -> (Vec<Option<(Duration, StatementOutcome)>>, Duration) {
        (self.shared.take_outcomes(), self.started.elapsed())
    }
}

impl Drop for Together {
    fn drop(&mut self) {
        {
            let _slots = self.shared.slots();
            self.shared.stop.store(true, Ordering::SeqCst);
        }
        if !self.shared.over.load(Ordering::SeqCst) {
            // A cancel asks the driver, which can take a while.
            let shared = Arc::clone(&self.shared);
            smol::unblock(move || shared.controls.iter().for_each(|control| control.cancel())).detach();
        }
    }
}

/// Runs `queries` on the sessions `readers` open, one thread each; returns when all of them are closed. `tick` is called whenever a query
/// has ended.
fn execute(shared: &Shared, queries: &[String], readers: Vec<OpenReader>, on_error: OnScriptError, limit_text: &str, tick: &(dyn Fn() + Sync)) {
    std::thread::scope(|scope| {
        for open in readers {
            scope.spawn(move || {
                if !shared.has_work() {
                    return;
                }
                let mut reader = match open() {
                    Ok(reader) => reader,
                    Err(message) => {
                        *shared.refused.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(message);
                        return;
                    }
                };
                while let Some(at) = shared.take() {
                    let (outcome, lost) = match reader.read(&queries[at], Arc::clone(&shared.controls[at])) {
                        Ok(outcome) => (outcome, false),
                        Err(Failure::Cancelled) if shared.timed_out(at) => (StatementOutcome::Failed { message: limit_text.to_owned(), cancelled: false, fatal: false }, false),
                        Err(Failure::Cancelled) => (StatementOutcome::Failed { message: String::new(), cancelled: true, fatal: true }, false),
                        Err(Failure::Lost(message)) => (StatementOutcome::Failed { message, cancelled: false, fatal: true }, true),
                        Err(Failure::Rejected(message) | Failure::Unconfirmed(message)) => (StatementOutcome::Failed { message, cancelled: false, fatal: false }, false),
                    };
                    shared.end(at, outcome, on_error);
                    tick();
                    if lost {
                        return;
                    }
                }
            });
        }
    });
    shared.over.store(true, Ordering::SeqCst);
    tick();
}

struct DriverReader {
    executor: DriverExecutor,
    limit: u64,
    read_only: bool,
}

impl Reader for DriverReader {
    fn read(&mut self, sql: &str, control: Arc<ApplyControl>) -> Result<StatementOutcome, Failure> {
        self.executor.read(sql, self.limit, self.read_only, control)
    }
}

impl AppRoot {
    /// Whether the tab has queries that can run at once: a SQL editor (the consoles of Redis and MongoDB run commands and scripts).
    pub(super) fn runs_queries_at_once(&self, tab_id: u64) -> bool {
        // Not on a kind the agent crate does not know (see [`Self::together_problem`]).
        self.tab_connection_kind(tab_id).is_none_or(|kind| engine_agent::ConnectionKind::from_driver_id(kind.driver_id()).is_some())
            && self.workspace.tab(tab_id).is_some_and(|tab| RunKind::of_tab(tab) == RunKind::Sql && !tab.query_mode.is_mongo() && !tab.query_mode.is_table_data())
    }

    /// Why `statements` cannot run at once on the tab's connection, in words.
    pub(super) fn together_problem(&self, tab_id: u64, statements: &[&str]) -> Option<String> {
        let connection = &self.workspace.tab(tab_id)?.connection_id;
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection))?;
        if saved.kind.is_file_database() && sqlite_is_in_memory(&saved.uri) {
            return Some(t!("script_run.at_once_in_memory").into_owned());
        }
        if !self.open_transaction_tabs([tab_id]).is_empty() {
            return Some(t!("script_run.at_once_transaction").into_owned());
        }
        // BigQuery: next — what only reads is judged by the agent crate, which does not know this kind yet.
        let Some(kind) = engine_agent::ConnectionKind::from_driver_id(saved.kind.driver_id()) else {
            return Some(t!("script_run.at_once_not_offered").into_owned());
        };
        let lex = self.sql_lex(tab_id);
        let at = statements.iter().position(|sql| !only_reads(sql, saved.kind, kind, &lex))?;
        Some(t!("script_run.at_once_not_a_read", number = at + 1, statement = one_line(statements[at], 60)).into_owned())
    }

    /// The script `run` of `request.tab_id` runs its queries at once.
    pub(super) fn start_together(&mut self, run: crate::query::QueryRunId, request: SqlRun, cx: &mut Context<Self>) {
        let tab_id = request.tab_id;
        let Some(queries) = self.workspace.runtime(tab_id).and_then(|runtime| runtime.script_run.as_ref()).map(|script| script.texts()) else { return };
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(&request.connection)).cloned() else { return };
        let mut readers: Vec<OpenReader> = Vec::new();
        for _ in 0..AT_ONCE.min(queries.len()) {
            let spec = match self.secondary_session_spec(&saved, &request.connection) {
                Ok(spec) => spec,
                Err(error) => return self.fail_pending_sql(tab_id, run, &error, cx),
            };
            let (kind, database) = (saved.kind, request.database.clone());
            let (limit, read_only) = (request.limit.max(0) as u64, request.read_only);
            readers.push(Box::new(move || {
                let executor = DriverExecutor::open_with(spec, kind, Some(database), None, Arc::default(), false).map_err(|error| error.to_string())?;
                Ok(Box::new(DriverReader { executor, limit, read_only }))
            }));
        }
        if !self.query_tasks.registry.register(tab_id, run) {
            return self.fail_pending_sql(tab_id, run, "Query task already exists", cx);
        }
        self.query_tasks.started_at.insert(tab_id, (run, Instant::now()));
        let shared = Shared::new(queries.len());
        if let Some(script) = self.workspace.runtime_mut(tab_id).and_then(|runtime| runtime.script_run.as_mut()) {
            script.together = Some(Together { shared: Arc::clone(&shared), started: Instant::now() });
        }
        let on_error = self.settings.editor.on_script_error;
        let limit = self.effective_for_tab(tab_id).query_timeout;
        let limit_text = limit.map(|limit| t!("app_dialogs.query_timed_out_after_s_change_the", p1 = limit.as_secs()).into_owned()).unwrap_or_default();
        let (tick, ticks) = smol::channel::bounded::<()>(1);
        let worker = Arc::clone(&shared);
        smol::unblock(move || {
            execute(&worker, &queries, readers, on_error, &limit_text, &|| {
                let _ = tick.try_send(());
            })
        })
        .detach();
        cx.spawn(async move |this, cx| loop {
            let timer = cx.background_executor().timer(LIMIT_CHECK);
            let ended = smol::future::or(async { ticks.recv().await.is_ok() }, async {
                timer.await;
                false
            })
            .await;
            if let Some(limit) = limit {
                let overdue = shared.overdue(limit);
                if !overdue.is_empty() {
                    smol::unblock(move || overdue.iter().for_each(|control| control.cancel())).detach();
                }
            }
            let settled = shared.settled();
            if ended || settled {
                let live = this.update(cx, |this, cx| this.together_moved(tab_id, run, settled, cx)).unwrap_or(false);
                if !live {
                    break;
                }
            }
        })
        .detach();
        self.notify_tab(tab_id, cx);
    }

    /// A query of the run ended, or all of them (`settled`): the count on screen, or the results. `false` when the run is over.
    fn together_moved(&mut self, tab_id: u64, run: crate::query::QueryRunId, settled: bool, cx: &mut Context<Self>) -> bool {
        if !self.is_script_run(tab_id, run) {
            return false;
        }
        self.notify_tab(tab_id, cx);
        if !settled {
            return true;
        }
        let Some(script) = self.workspace.runtime_mut(tab_id).and_then(|runtime| runtime.script_run.take()) else { return false };
        let target = script.target.clone();
        let view = script.finish();
        self.finish_query_timing(tab_id, run);
        for report in &view.reports {
            let request = SqlRun {
                tab_id,
                kind: RunKind::Sql,
                connection: target.connection.clone(),
                sql: report.sql.clone(),
                database: target.database.clone(),
                collection: target.collection.clone(),
                limit: target.limit,
                offset: 0,
                confirmed: false,
                read_only: target.read_only,
            };
            let took = report.duration.map(|took| took.as_millis().min(i64::MAX as u128) as i64);
            match &report.status {
                crate::script_run::StatementStatus::Ok => self.record_query_history(&request, report.rows.unwrap_or(0) as i64, took, cx),
                crate::script_run::StatementStatus::Error(message) => {
                    self.record_query_failure(&request, message, took, cx);
                    self.report_query_failure(tab_id, message);
                }
                _ => {}
            }
        }
        self.land_script(tab_id, Some(run), view, cx);
        false
    }
}

/// `sql` only reads, whatever the order it runs in, and leaves nothing behind in its session.
fn only_reads(sql: &str, kind: ConnectionKind, agent: engine_agent::ConnectionKind, lex: &engine_driver_kit::sql::SqlLexOptions) -> bool {
    use engine_agent::classify::{classify_sql, StatementClass};
    if classify_sql(sql, agent, lex).class != StatementClass::Read || engine_agent::functions::blocked_function(sql, agent, lex).is_some() {
        return false;
    }
    if matches!(kind, ConnectionKind::Kafka | ConnectionKind::Elasticsearch) {
        return true;
    }
    let read = engine_driver_kit::sql::classify(sql, lex);
    !read.changes_database && !read.opens_transaction && !read.ends_transaction
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;

    /// Sleeps for the milliseconds the query says; `fail` fails, `lost` loses the session, `wait` waits for its cancel.
    struct Fake {
        running: Arc<(AtomicUsize, AtomicUsize)>,
        cancel: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Reader for Fake {
        fn read(&mut self, sql: &str, control: Arc<ApplyControl>) -> Result<StatementOutcome, Failure> {
            let now = self.running.0.fetch_add(1, Ordering::SeqCst) + 1;
            self.running.1.fetch_max(now, Ordering::SeqCst);
            let answer = match sql {
                "fail" => Err(Failure::Rejected("no such table".into())),
                "lost" => Err(Failure::Lost("the connection is gone".into())),
                "wait" => {
                    let cancel = Arc::clone(&self.cancel);
                    let registered = control.register(Arc::new(move || {
                        *cancel.0.lock().unwrap() = true;
                        cancel.1.notify_all();
                    }));
                    if registered.is_ok() {
                        let _unused = self.cancel.1.wait_while(self.cancel.0.lock().unwrap(), |cancelled| !*cancelled).unwrap();
                    }
                    Err(Failure::Cancelled)
                }
                millis => {
                    std::thread::sleep(Duration::from_millis(millis.parse().unwrap()));
                    Ok(StatementOutcome::Command { affected: Some(millis.parse().unwrap()) })
                }
            };
            self.running.0.fetch_sub(1, Ordering::SeqCst);
            answer
        }
    }

    /// `sessions`: whether each opens. Returns how each query ended and the most that ran at the same time.
    fn run(queries: &[&str], sessions: &[bool], on_error: OnScriptError) -> (Vec<String>, usize) {
        let running = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let shared = Shared::new(queries.len());
        let readers = sessions
            .iter()
            .map(|&opens| {
                let fake = Fake { running: Arc::clone(&running), cancel: Arc::default() };
                Box::new(move || if opens { Ok(Box::new(fake) as Box<dyn Reader>) } else { Err("too many connections".to_owned()) }) as OpenReader
            })
            .collect();
        let queries: Vec<String> = queries.iter().map(|sql| (*sql).to_owned()).collect();
        execute(&shared, &queries, readers, on_error, "too slow", &|| {});
        assert!(shared.settled());
        (words(&shared), running.1.load(Ordering::SeqCst))
    }

    fn words(shared: &Shared) -> Vec<String> {
        shared
            .take_outcomes()
            .into_iter()
            .map(|ended| match ended {
                None => "skipped".to_owned(),
                Some((_, StatementOutcome::Failed { cancelled: true, .. })) => "cancelled".to_owned(),
                Some((_, StatementOutcome::Failed { message, .. })) => message,
                Some((_, StatementOutcome::Command { affected })) => affected.unwrap().to_string(),
                Some((_, StatementOutcome::Rows { .. })) => "rows".to_owned(),
            })
            .collect()
    }

    #[test]
    fn the_queries_overlap_and_their_answers_keep_the_order_of_the_script() {
        let (answers, most) = run(&["300", "10", "200", "5", "1", "2"], &[true; 4], OnScriptError::Stop);
        assert_eq!(answers, ["300", "10", "200", "5", "1", "2"]);
        assert!((2..=4).contains(&most), "{most}");
    }

    #[test]
    fn an_error_starts_no_further_query_or_the_rest_run_by_the_setting() {
        assert_eq!(run(&["1", "fail", "2", "3"], &[true], OnScriptError::Stop).0, ["1", "no such table", "skipped", "skipped"]);
        assert_eq!(run(&["1", "fail", "2", "3"], &[true], OnScriptError::Continue).0, ["1", "no such table", "2", "3"]);
    }

    #[test]
    fn a_session_that_does_not_open_or_is_lost_leaves_its_share_to_the_others() {
        assert_eq!(run(&["1", "2", "3"], &[false, true, false], OnScriptError::Stop).0, ["1", "2", "3"]);
        assert_eq!(run(&["1", "2"], &[false, false], OnScriptError::Stop).0, ["too many connections", "skipped"]);
        assert_eq!(run(&["lost", "50", "2"], &[true, true], OnScriptError::Continue).0, ["the connection is gone", "50", "2"]);
    }

    #[test]
    fn dropping_the_run_cancels_what_is_on_its_way_and_starts_nothing_more() {
        let shared = Shared::new(3);
        let fake = Fake { running: Arc::default(), cancel: Arc::default() };
        let worker = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || execute(&shared, &["wait".into(), "1".into(), "2".into()], vec![Box::new(move || Ok(Box::new(fake) as Box<dyn Reader>))], OnScriptError::Continue, "", &|| {})
        });
        while shared.slots()[0].started.is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let together = Together { shared: Arc::clone(&shared), started: Instant::now() };
        assert!(!shared.settled());
        drop(together);
        worker.join().unwrap();
        assert_eq!(words(&shared), ["cancelled", "skipped", "skipped"]);
    }

    #[test]
    fn a_query_past_its_time_limit_fails_and_the_next_one_runs() {
        let shared = Shared::new(2);
        let fake = Fake { running: Arc::default(), cancel: Arc::default() };
        let worker = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || execute(&shared, &["wait".into(), "1".into()], vec![Box::new(move || Ok(Box::new(fake) as Box<dyn Reader>))], OnScriptError::Continue, "too slow", &|| {})
        });
        let overdue = loop {
            let overdue = shared.overdue(Duration::from_millis(5));
            if !overdue.is_empty() {
                break overdue;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(shared.overdue(Duration::ZERO).is_empty(), "it is stopped once");
        overdue.iter().for_each(|control| control.cancel());
        worker.join().unwrap();
        assert_eq!(words(&shared), ["too slow", "1"]);
    }

    #[test]
    fn only_statements_that_read_run_at_once_whatever_the_kind() {
        let reads = |sql: &str, kind: ConnectionKind| only_reads(sql, kind, engine_agent::ConnectionKind::from_driver_id(kind.driver_id()).unwrap(), &super::super::data_transfer::order::session_lex_options(kind, None, None));
        use ConnectionKind::*;
        for kind in [Postgres, Sqlite, Mysql, Mariadb, Clickhouse, Duckdb, Mssql, Oracle, Db2, Firebird, Trino, Cassandra, Elasticsearch, Dynamodb, Spanner] {
            assert!(reads("SELECT id FROM items WHERE id = 1", kind), "{kind:?}");
            for sql in ["DELETE FROM items WHERE id = 1", "INSERT INTO items (id) VALUES (1)", "DROP TABLE items"] {
                assert!(!reads(sql, kind), "{kind:?} {sql}");
            }
        }
        for kind in [Postgres, Mysql, Mssql] {
            for sql in ["BEGIN", "COMMIT", "SET x = 1", "USE other"] {
                assert!(!reads(sql, kind), "{kind:?} {sql}");
            }
        }
        assert!(!reads("SELECT pg_terminate_backend(1)", Postgres));
        assert!(reads("SHOW TOPICS", Kafka) && !reads("DELETE TOPIC orders", Kafka));
        assert!(reads("GET orders/_search", Elasticsearch) && !reads("DELETE orders", Elasticsearch));
    }
}
