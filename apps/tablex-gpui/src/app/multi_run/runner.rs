//! The scheduler of Run on Databases: the same statements run on many targets (a database or schema of a connection), each on a session of
//! its own, a few at a time. No window and no driver: the sessions are a trait (`TargetSession`), so the rules are proved on fakes.
//!
//! * **Parallel, bounded.** `parallel` worker threads take the targets in order; a target waits for a free worker, so at most that many
//!   sessions are open and running at once.
//! * **Per target.** A target opens its session, runs the statements one after the other, and stops at the first statement that fails
//!   (that target's own failure: the statements after it do not run there). Its answer is what it did: statements run, rows changed, the
//!   last result set it returned, the time, or why it failed.
//! * **The error policy.** `Stop`: the first target that fails stops the run: no target that has not started is started (it is
//!   `Skipped`), the ones running finish their statement list. `Continue`: every target is tried.
//! * **Manual transactions.** A transaction is begun on each session before its statements. A target that succeeds keeps its session open
//!   and waits for the one decision for all (`end_transactions`: commit all or roll back all); one that fails is rolled back at once.
//! * **Cancel.** Flags the run and cancels the statement each session is running through its own control; targets that had not started
//!   are `Cancelled`, and open transactions are rolled back.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::app::data_transfer::Namespace;
use crate::app::file_run::run::OnError;
use crate::app::structure_edit::apply::ApplyControl;
use crate::grid_arrow::ArrowGridSource;

/// Targets run at a time unless the user chooses another number.
pub(in crate::app) const DEFAULT_PARALLEL: usize = 4;
/// The most the user can ask for.
pub(in crate::app) const MAX_PARALLEL: usize = 16;
/// Rows of a result set a target keeps for its grid.
pub(in crate::app) const KEPT_ROWS: u64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct Settings {
    pub(in crate::app) on_error: OnError,
    /// A transaction on each target, ended for all of them at once at the end.
    pub(in crate::app) transaction: bool,
    pub(in crate::app) parallel: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self { on_error: OnError::Stop, transaction: false, parallel: DEFAULT_PARALLEL }
    }
}

/// Why a statement did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum RunFailure {
    Cancelled,
    /// The server (or the session) refused it, in its own words.
    Failed(String),
    /// Sent, and no answer said whether it was applied: the run stops, whatever the policy.
    Unconfirmed(String),
}

/// What a statement did.
#[derive(Debug, Clone)]
pub(in crate::app) struct Outcome {
    /// Its rows, when it returned a result set (the first [`KEPT_ROWS`]).
    pub(in crate::app) grid: Option<ArrowGridSource>,
    /// The rows it changed, when it returned no result set.
    pub(in crate::app) affected: u64,
}

/// One target's session.
pub(in crate::app) trait TargetSession: Send {
    /// Opens the transaction (manual mode).
    fn begin(&mut self) -> Result<(), RunFailure>;
    fn run(&mut self, sql: &str) -> Result<Outcome, RunFailure>;
    fn commit(&mut self) -> Result<(), String>;
    /// `true` when the server confirmed it.
    fn rollback(&mut self) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Status {
    Waiting,
    Running,
    Done,
    Failed(String),
    /// A statement of it was sent, and whether it was applied is not known.
    Unconfirmed(String),
    /// Not started: an earlier target failed and the run stops at the first error.
    Skipped,
    Cancelled,
}

/// The state of a target's transaction (manual mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Tx {
    /// No transaction (autocommit, or the target never ran).
    None,
    /// Waiting for the decision: the session is held open.
    Open,
    Committed,
    RolledBack,
    /// The commit was refused (the server's words): nothing of this target was kept.
    CommitFailed(String),
}

#[derive(Debug, Clone)]
pub(in crate::app) struct TargetResult {
    pub(in crate::app) status: Status,
    pub(in crate::app) tx: Tx,
    /// Statements that ran.
    pub(in crate::app) statements: usize,
    /// Rows changed by the statements without a result set.
    pub(in crate::app) affected: u64,
    /// The last result set a statement returned.
    pub(in crate::app) grid: Option<ArrowGridSource>,
    started: Option<Instant>,
    /// Final once the target ended.
    ended: Option<Duration>,
}

impl TargetResult {
    fn new() -> Self {
        Self { status: Status::Waiting, tx: Tx::None, statements: 0, affected: 0, grid: None, started: None, ended: None }
    }

    /// How long the target has been running, or ran.
    pub(in crate::app) fn elapsed(&self) -> Option<Duration> {
        self.ended.or_else(|| self.started.map(|started| started.elapsed()))
    }
}

/// How a target gets its session: its index, where, and the control that cancels what it runs.
pub(in crate::app) type OpenSession<'a> = dyn Fn(usize, &Namespace, Arc<ApplyControl>) -> Result<Box<dyn TargetSession>, String> + Sync + 'a;

/// A run that is going or done: shared by the worker threads and the window.
pub(in crate::app) struct Run {
    targets: Vec<Namespace>,
    results: Mutex<Vec<TargetResult>>,
    /// The sessions kept open for the decision on their transactions.
    sessions: Mutex<Vec<Option<Box<dyn TargetSession>>>>,
    controls: Vec<Arc<ApplyControl>>,
    cancelled: AtomicBool,
    stop: AtomicBool,
    next: AtomicUsize,
    /// Every target ended (or was skipped).
    finished: AtomicBool,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Run {
    pub(in crate::app) fn new(targets: Vec<Namespace>) -> Arc<Self> {
        let count = targets.len();
        Arc::new(Self {
            targets,
            results: Mutex::new((0..count).map(|_| TargetResult::new()).collect()),
            sessions: Mutex::new((0..count).map(|_| None).collect()),
            controls: (0..count).map(|_| Arc::new(ApplyControl::default())).collect(),
            cancelled: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            next: AtomicUsize::new(0),
            finished: AtomicBool::new(false),
        })
    }

    pub(in crate::app) fn targets(&self) -> &[Namespace] {
        &self.targets
    }

    pub(in crate::app) fn snapshot(&self) -> Vec<TargetResult> {
        locked(&self.results).clone()
    }

    pub(in crate::app) fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    /// Sessions that wait for the decision on their transaction.
    pub(in crate::app) fn open_transactions(&self) -> usize {
        locked(&self.sessions).iter().flatten().count()
    }

    /// Stops the run: no target starts from now on, and the statement each session runs is cancelled through the driver. Blocks on those
    /// driver calls: run it off the UI thread.
    pub(in crate::app) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        for control in &self.controls {
            control.cancel();
        }
    }

    fn update(&self, at: usize, change: impl FnOnce(&mut TargetResult)) {
        change(&mut locked(&self.results)[at]);
    }
}

/// Runs `statements` on every target of `run`, `settings.parallel` at a time, until all have ended. Blocking: call it off the UI thread.
/// `notify` is told whenever a target's state changed (it must be cheap: the window coalesces it).
pub(in crate::app) fn execute(run: &Run, statements: &[String], settings: &Settings, open: &OpenSession<'_>, notify: &(dyn Fn() + Sync)) {
    let workers = settings.parallel.clamp(1, MAX_PARALLEL).min(run.targets.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| worker(run, statements, settings, open, notify));
        }
    });
    // A cancelled run keeps nothing: the targets that finished before the cancel (their transaction parked) go back too.
    if run.cancelled.load(Ordering::SeqCst) {
        end_transactions(run, false, notify);
    }
    run.finished.store(true, Ordering::SeqCst);
    notify();
}

fn worker(run: &Run, statements: &[String], settings: &Settings, open: &OpenSession<'_>, notify: &(dyn Fn() + Sync)) {
    loop {
        let at = run.next.fetch_add(1, Ordering::SeqCst);
        if at >= run.targets.len() {
            return;
        }
        if run.cancelled.load(Ordering::SeqCst) {
            run.update(at, |result| result.status = Status::Cancelled);
        } else if run.stop.load(Ordering::SeqCst) {
            run.update(at, |result| result.status = Status::Skipped);
        } else {
            run_target(run, at, statements, settings, open, notify);
        }
        notify();
    }
}

/// A target that did not finish: why, and its session when it still has one (to roll its transaction back).
type Interrupted = (RunFailure, Option<Box<dyn TargetSession>>);

/// Opens the target's session and runs the statements on it. The session comes back when all of them ran.
fn drive(run: &Run, at: usize, statements: &[String], settings: &Settings, open: &OpenSession<'_>, control: &Arc<ApplyControl>) -> Result<Box<dyn TargetSession>, Interrupted> {
    let mut session = open(at, &run.targets[at], Arc::clone(control)).map_err(|message| (RunFailure::Failed(message), None))?;
    if settings.transaction {
        if let Err(failure) = session.begin() {
            return Err((failure, Some(session)));
        }
    }
    for sql in statements {
        if control.is_cancelled() {
            return Err((RunFailure::Cancelled, Some(session)));
        }
        match session.run(sql) {
            Ok(outcome) => run.update(at, |result| {
                result.statements += 1;
                result.affected += outcome.affected;
                if outcome.grid.is_some() {
                    result.grid = outcome.grid;
                }
            }),
            Err(failure) => return Err((failure, Some(session))),
        }
    }
    Ok(session)
}

fn run_target(run: &Run, at: usize, statements: &[String], settings: &Settings, open: &OpenSession<'_>, notify: &(dyn Fn() + Sync)) {
    let started = Instant::now();
    run.update(at, |result| {
        result.status = Status::Running;
        result.started = Some(started);
    });
    notify();
    let outcome = drive(run, at, statements, settings, open, &run.controls[at]);
    let ended = started.elapsed();
    match outcome {
        Ok(mut session) if settings.transaction => {
            // Success: the transaction waits for the decision for all targets, unless the run was cancelled: then nothing of it is kept.
            // `cancelled` is read with the sessions locked, so a cancel that comes now is either seen here or finds this session parked
            // (`end_transactions` after `cancel` takes the same lock).
            let mut held = locked(&run.sessions);
            if run.cancelled.load(Ordering::SeqCst) {
                drop(held);
                let rolled_back = session.rollback();
                run.update(at, |result| {
                    result.status = Status::Cancelled;
                    result.ended = Some(ended);
                    if rolled_back {
                        result.tx = Tx::RolledBack;
                    }
                });
            } else {
                held[at] = Some(session);
                drop(held);
                run.update(at, |result| {
                    result.status = Status::Done;
                    result.tx = Tx::Open;
                    result.ended = Some(ended);
                });
            }
        }
        Ok(_) => run.update(at, |result| {
            result.status = Status::Done;
            result.ended = Some(ended);
        }),
        Err((failure, session)) => {
            // What this target did is not kept: its transaction goes back at once, without waiting for the others.
            let rolled_back = match session {
                Some(mut session) if settings.transaction => Some(session.rollback()),
                _ => None,
            };
            let status = match &failure {
                RunFailure::Cancelled => Status::Cancelled,
                RunFailure::Failed(message) => Status::Failed(message.clone()),
                RunFailure::Unconfirmed(message) => Status::Unconfirmed(message.clone()),
            };
            if matches!(failure, RunFailure::Unconfirmed(_)) || matches!(failure, RunFailure::Failed(_)) && settings.on_error == OnError::Stop {
                run.stop.store(true, Ordering::SeqCst);
            }
            run.update(at, |result| {
                result.status = status;
                result.ended = Some(ended);
                if rolled_back == Some(true) {
                    result.tx = Tx::RolledBack;
                }
            });
        }
    }
}

/// Commits (`commit`) or rolls back every transaction that waits for the decision. Blocking: call it off the UI thread.
pub(in crate::app) fn end_transactions(run: &Run, commit: bool, notify: &(dyn Fn() + Sync)) {
    let held: Vec<(usize, Box<dyn TargetSession>)> = locked(&run.sessions).iter_mut().enumerate().filter_map(|(at, slot)| slot.take().map(|session| (at, session))).collect();
    for (at, mut session) in held {
        let tx = if commit {
            match session.commit() {
                Ok(()) => Tx::Committed,
                Err(message) => {
                    // A refused commit leaves the transaction open on the server: roll it back, so nothing is kept half way.
                    let _ = session.rollback();
                    Tx::CommitFailed(message)
                }
            }
        } else if session.rollback() {
            Tx::RolledBack
        } else {
            Tx::CommitFailed("the rollback was not confirmed".to_owned())
        };
        run.update(at, |result| result.tx = tx);
        notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{ArrayRef, RecordBatch, StringArray};

    pub(super) fn grid_of(values: &[&str]) -> ArrowGridSource {
        let column: ArrayRef = Arc::new(StringArray::from(values.to_vec()));
        let batch = RecordBatch::try_from_iter([("value", column)]).expect("a batch");
        ArrowGridSource::new(vec![Arc::new(batch)])
    }

    fn targets(count: usize) -> Vec<Namespace> {
        (0..count).map(|at| Namespace { connection: "c".into(), database: format!("db{at}"), schema: String::new() }).collect()
    }

    /// What the fakes did, shared.
    #[derive(Default)]
    struct World {
        log: Mutex<Vec<String>>,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    /// A fake session: the statement `fail_on` (a substring) fails on the targets in `failing`; every statement takes `delay`.
    #[derive(Clone)]
    struct Plan {
        failing: Vec<usize>,
        fail_on: &'static str,
        delay: Duration,
        refuse_open: Vec<usize>,
        refuse_commit: Vec<usize>,
        /// Statements wait here until cancelled.
        hang: bool,
    }

    impl Default for Plan {
        fn default() -> Self {
            Self { failing: Vec::new(), fail_on: "BOOM", delay: Duration::ZERO, refuse_open: Vec::new(), refuse_commit: Vec::new(), hang: false }
        }
    }

    struct Fake {
        at: usize,
        world: Arc<World>,
        plan: Plan,
        control: Arc<ApplyControl>,
    }

    impl Fake {
        fn note(&self, text: String) {
            self.world.log.lock().unwrap().push(format!("{}:{text}", self.at));
        }
    }

    impl TargetSession for Fake {
        fn begin(&mut self) -> Result<(), RunFailure> {
            self.note("begin".into());
            Ok(())
        }

        fn run(&mut self, sql: &str) -> Result<Outcome, RunFailure> {
            self.note(sql.to_owned());
            let now = self.world.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.world.max_in_flight.fetch_max(now, Ordering::SeqCst);
            let started = Instant::now();
            let result = loop {
                if self.control.is_cancelled() {
                    break Err(RunFailure::Cancelled);
                }
                if !self.plan.hang && started.elapsed() >= self.plan.delay {
                    break if self.plan.failing.contains(&self.at) && sql.contains(self.plan.fail_on) { Err(RunFailure::Failed(format!("target {} refused {sql}", self.at))) } else { Ok(()) };
                }
                std::thread::sleep(Duration::from_millis(2));
            };
            self.world.in_flight.fetch_sub(1, Ordering::SeqCst);
            result.map(|()| if sql.starts_with("SELECT") { Outcome { grid: Some(grid_of(&[sql])), affected: 0 } } else { Outcome { grid: None, affected: 2 } })
        }

        fn commit(&mut self) -> Result<(), String> {
            self.note("commit".into());
            if self.plan.refuse_commit.contains(&self.at) {
                Err("deferred constraint failed".into())
            } else {
                Ok(())
            }
        }

        fn rollback(&mut self) -> bool {
            self.note("rollback".into());
            true
        }
    }

    fn run_with(count: usize, statements: &[&str], settings: Settings, plan: Plan) -> (Arc<Run>, Arc<World>) {
        let world = Arc::new(World::default());
        let run = Run::new(targets(count));
        let opener_world = Arc::clone(&world);
        let open = move |at: usize, _: &Namespace, control: Arc<ApplyControl>| -> Result<Box<dyn TargetSession>, String> {
            if plan.refuse_open.contains(&at) {
                return Err(format!("could not connect to db{at}"));
            }
            Ok(Box::new(Fake { at, world: Arc::clone(&opener_world), plan: plan.clone(), control }))
        };
        let statements: Vec<String> = statements.iter().map(|sql| (*sql).to_owned()).collect();
        execute(&run, &statements, &settings, &open, &|| {});
        (run, world)
    }

    fn statuses(run: &Run) -> Vec<Status> {
        run.snapshot().into_iter().map(|result| result.status).collect()
    }

    #[test]
    fn every_target_runs_the_statements_in_order_and_reports_what_it_did() {
        let (run, world) = run_with(3, &["UPDATE t SET a = 1", "SELECT 1"], Settings::default(), Plan::default());
        assert!(run.is_finished());
        for result in run.snapshot() {
            assert_eq!((result.status.clone(), result.statements, result.affected, result.tx.clone()), (Status::Done, 2, 2, Tx::None));
            assert!(result.grid.is_some(), "the last result set is kept");
            assert!(result.elapsed().is_some());
        }
        // On each target the statements went in order.
        let log = world.log.lock().unwrap().clone();
        for at in 0..3 {
            let mine: Vec<&String> = log.iter().filter(|line| line.starts_with(&format!("{at}:"))).collect();
            assert_eq!(mine, [&format!("{at}:UPDATE t SET a = 1"), &format!("{at}:SELECT 1")]);
        }
    }

    #[test]
    fn at_most_parallel_sessions_run_at_once_and_all_targets_still_run() {
        let plan = Plan { delay: Duration::from_millis(25), ..Plan::default() };
        let (run, world) = run_with(10, &["SELECT 1"], Settings { parallel: 4, ..Settings::default() }, plan.clone());
        assert!(statuses(&run).iter().all(|status| *status == Status::Done));
        let most = world.max_in_flight.load(Ordering::SeqCst);
        assert!((2..=4).contains(&most), "ran {most} at a time with 4 allowed");
        let (_, serial) = run_with(5, &["SELECT 1"], Settings { parallel: 1, ..Settings::default() }, plan);
        assert_eq!(serial.max_in_flight.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_statement_stops_that_target_and_not_the_statements_of_the_others_when_continuing() {
        let plan = Plan { failing: vec![1], ..Plan::default() };
        let (run, world) = run_with(3, &["SELECT 1", "BOOM", "SELECT 2"], Settings { on_error: OnError::Continue, parallel: 1, ..Settings::default() }, plan);
        let results = run.snapshot();
        assert_eq!(results[0].status, Status::Done);
        assert_eq!(results[1].status, Status::Failed("target 1 refused BOOM".into()));
        assert_eq!((results[1].statements, results[2].status.clone(), results[2].statements), (1, Status::Done, 3), "the statements after the failure did not run on target 1, the others went on");
        assert!(!world.log.lock().unwrap().iter().any(|line| line == "1:SELECT 2"));
    }

    #[test]
    fn stop_on_the_first_error_skips_the_targets_that_had_not_started() {
        let plan = Plan { failing: vec![1], ..Plan::default() };
        let (run, _) = run_with(5, &["BOOM"], Settings { on_error: OnError::Stop, parallel: 1, ..Settings::default() }, plan);
        assert_eq!(statuses(&run), [Status::Done, Status::Failed("target 1 refused BOOM".into()), Status::Skipped, Status::Skipped, Status::Skipped]);
    }

    #[test]
    fn with_several_workers_the_targets_already_running_finish_when_one_fails() {
        // Target 0 fails at once while 1 is still running its (slow) statements: 1 finishes, 2 and the rest never start.
        let plan = Plan { failing: vec![0], delay: Duration::from_millis(40), ..Plan::default() };
        let (run, _) = run_with(6, &["BOOM", "SELECT 1"], Settings { on_error: OnError::Stop, parallel: 2, ..Settings::default() }, plan);
        let found = statuses(&run);
        assert!(matches!(found[0], Status::Failed(_)));
        assert_eq!(found[1], Status::Done, "{found:?}");
        assert!(found[3..].iter().all(|status| *status == Status::Skipped), "{found:?}");
    }

    #[test]
    fn a_session_that_cannot_be_opened_fails_its_target_with_the_reason() {
        let plan = Plan { refuse_open: vec![1], ..Plan::default() };
        let (run, world) = run_with(3, &["SELECT 1"], Settings { on_error: OnError::Continue, parallel: 1, ..Settings::default() }, plan);
        assert_eq!(statuses(&run), [Status::Done, Status::Failed("could not connect to db1".into()), Status::Done]);
        assert!(!world.log.lock().unwrap().iter().any(|line| line.starts_with("1:")));
    }

    #[test]
    fn a_manual_transaction_begins_first_keeps_the_successes_open_and_rolls_a_failure_back_at_once() {
        let plan = Plan { failing: vec![1], ..Plan::default() };
        let (run, world) = run_with(3, &["UPDATE t SET a = 1", "BOOM"], Settings { on_error: OnError::Continue, transaction: true, parallel: 1 }, plan);
        let results = run.snapshot();
        assert_eq!((results[1].status.clone(), results[1].tx.clone()), (Status::Failed("target 1 refused BOOM".into()), Tx::RolledBack));
        // Target 0 and 2 would fail on BOOM too? No: only target 1 does; the others finished and wait.
        assert_eq!((results[0].status.clone(), results[0].tx.clone()), (Status::Done, Tx::Open));
        assert_eq!(run.open_transactions(), 2);
        let log = world.log.lock().unwrap().clone();
        assert_eq!(log.iter().position(|line| line == "0:begin"), Some(0), "BEGIN before the first statement: {log:?}");
        assert!(log.iter().position(|line| line == "1:rollback") > log.iter().position(|line| line == "1:BOOM"));
        assert!(!log.iter().any(|line| line.ends_with("commit")), "nothing is committed before the decision");
    }

    #[test]
    fn commit_all_commits_every_open_transaction_and_says_which_commit_was_refused() {
        let plan = Plan { refuse_commit: vec![2], ..Plan::default() };
        let (run, world) = run_with(3, &["UPDATE t SET a = 1"], Settings { transaction: true, ..Settings::default() }, plan);
        assert_eq!(run.open_transactions(), 3);
        end_transactions(&run, true, &|| {});
        let results = run.snapshot();
        assert_eq!((results[0].tx.clone(), results[1].tx.clone()), (Tx::Committed, Tx::Committed));
        assert_eq!(results[2].tx, Tx::CommitFailed("deferred constraint failed".into()));
        assert_eq!(run.open_transactions(), 0, "the sessions are let go");
        assert!(world.log.lock().unwrap().iter().any(|line| line == "2:rollback"), "a refused commit is rolled back");
        // Nothing waits any more: a second decision does nothing.
        end_transactions(&run, true, &|| {});
        assert_eq!(world.log.lock().unwrap().iter().filter(|line| line.ends_with("commit")).count(), 3);
    }

    #[test]
    fn roll_back_all_ends_every_open_transaction_with_a_rollback() {
        let (run, world) = run_with(3, &["UPDATE t SET a = 1"], Settings { transaction: true, ..Settings::default() }, Plan::default());
        end_transactions(&run, false, &|| {});
        assert!(run.snapshot().iter().all(|result| result.tx == Tx::RolledBack && result.status == Status::Done));
        assert_eq!(world.log.lock().unwrap().iter().filter(|line| line.ends_with("rollback")).count(), 3);
        assert!(!world.log.lock().unwrap().iter().any(|line| line.ends_with("commit")));
    }

    #[test]
    fn cancel_stops_the_statements_that_run_and_the_targets_that_wait_and_rolls_the_transactions_back() {
        let plan = Plan { hang: true, ..Plan::default() };
        let world = Arc::new(World::default());
        let run = Run::new(targets(6));
        let opener_world = Arc::clone(&world);
        let open = move |at: usize, _: &Namespace, control: Arc<ApplyControl>| -> Result<Box<dyn TargetSession>, String> { Ok(Box::new(Fake { at, world: Arc::clone(&opener_world), plan: plan.clone(), control })) };
        let statements = vec!["SELECT 1".to_owned()];
        let settings = Settings { transaction: true, parallel: 2, ..Settings::default() };
        std::thread::scope(|scope| {
            scope.spawn(|| execute(&run, &statements, &settings, &open, &|| {}));
            // Two sessions are running their hanging statement.
            let started = Instant::now();
            while world.in_flight.load(Ordering::SeqCst) < 2 && started.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(2));
            }
            run.cancel();
        });
        assert!(run.is_finished());
        let found = statuses(&run);
        assert!(found.iter().all(|status| *status == Status::Cancelled), "{found:?}");
        assert!(run.snapshot().iter().filter(|result| result.statements == 0).count() == 6);
        // The two that ran were rolled back; nothing is left open.
        assert_eq!(run.open_transactions(), 0);
        assert_eq!(world.log.lock().unwrap().iter().filter(|line| line.ends_with("rollback")).count(), 2);
        assert!(run.snapshot().iter().filter(|result| result.tx == Tx::RolledBack).count() == 2);
    }

    /// A session whose statement cancels the run and still succeeds: the cancel arrives as the target finishes its last statement.
    struct CancelsAsItEnds {
        run: Arc<Run>,
        rollbacks: Arc<AtomicUsize>,
    }

    impl TargetSession for CancelsAsItEnds {
        fn begin(&mut self) -> Result<(), RunFailure> {
            Ok(())
        }

        fn run(&mut self, _: &str) -> Result<Outcome, RunFailure> {
            self.run.cancel();
            Ok(Outcome { grid: None, affected: 1 })
        }

        fn commit(&mut self) -> Result<(), String> {
            Ok(())
        }

        fn rollback(&mut self) -> bool {
            self.rollbacks.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    #[test]
    fn a_target_that_finishes_just_after_the_cancel_rolls_back_instead_of_waiting_open_for_a_commit_all() {
        let run = Run::new(targets(3));
        let rollbacks = Arc::new(AtomicUsize::new(0));
        let open = {
            let (run, rollbacks) = (Arc::clone(&run), Arc::clone(&rollbacks));
            move |_: usize, _: &Namespace, _: Arc<ApplyControl>| -> Result<Box<dyn TargetSession>, String> { Ok(Box::new(CancelsAsItEnds { run: Arc::clone(&run), rollbacks: Arc::clone(&rollbacks) })) }
        };
        execute(&run, &["UPDATE t SET a = 1".to_owned()], &Settings { transaction: true, parallel: 1, ..Settings::default() }, &open, &|| {});
        let results = run.snapshot();
        assert_eq!((results[0].status.clone(), results[0].tx.clone()), (Status::Cancelled, Tx::RolledBack), "its own transaction went back");
        assert!(results[1..].iter().all(|result| result.status == Status::Cancelled && result.tx == Tx::None), "the rest never started");
        assert_eq!(run.open_transactions(), 0, "nothing waits for a decision");
        end_transactions(&run, true, &|| {});
        assert_eq!(rollbacks.load(Ordering::SeqCst), 1);
        assert!(run.snapshot().iter().all(|result| result.tx != Tx::Committed), "a later Commit all has nothing to commit");
    }

    #[test]
    fn a_cancel_rolls_back_the_targets_that_had_already_finished_and_waited() {
        // Target 0 finishes and waits; target 1 hangs until the cancel (which comes from the test once target 0 waits).
        let world = Arc::new(World::default());
        let run = Run::new(targets(2));
        let rollbacks = Arc::new(AtomicUsize::new(0));
        struct FirstDoneSecondHangs {
            inner: Fake,
            rollbacks: Arc<AtomicUsize>,
        }
        impl TargetSession for FirstDoneSecondHangs {
            fn begin(&mut self) -> Result<(), RunFailure> {
                self.inner.begin()
            }
            fn run(&mut self, sql: &str) -> Result<Outcome, RunFailure> {
                self.inner.run(sql)
            }
            fn commit(&mut self) -> Result<(), String> {
                self.inner.commit()
            }
            fn rollback(&mut self) -> bool {
                self.rollbacks.fetch_add(1, Ordering::SeqCst);
                true
            }
        }
        let open = {
            let (world, rollbacks) = (Arc::clone(&world), Arc::clone(&rollbacks));
            move |at: usize, _: &Namespace, control: Arc<ApplyControl>| -> Result<Box<dyn TargetSession>, String> {
                let plan = Plan { hang: at == 1, ..Plan::default() };
                Ok(Box::new(FirstDoneSecondHangs { inner: Fake { at, world: Arc::clone(&world), plan, control }, rollbacks: Arc::clone(&rollbacks) }))
            }
        };
        let statements = vec!["UPDATE t SET a = 1".to_owned()];
        let settings = Settings { transaction: true, parallel: 2, ..Settings::default() };
        std::thread::scope(|scope| {
            scope.spawn(|| execute(&run, &statements, &settings, &open, &|| {}));
            let started = Instant::now();
            while (run.open_transactions() < 1 || world.in_flight.load(Ordering::SeqCst) < 1) && started.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(2));
            }
            run.cancel();
        });
        assert_eq!(run.open_transactions(), 0);
        assert_eq!(rollbacks.load(Ordering::SeqCst), 2, "the one that waited and the one that was cut off");
        assert!(run.snapshot().iter().all(|result| result.tx == Tx::RolledBack));
    }

    #[test]
    fn no_target_at_all_ends_at_once() {
        let (run, _) = run_with(0, &["SELECT 1"], Settings::default(), Plan::default());
        assert!(run.is_finished() && run.snapshot().is_empty());
    }
}
