// Run on Databases: the real tab, opened from the editor's header button and the palette, over scripted sessions (a fake per target that
// logs every statement, can refuse one, can hang until cancelled and returns a result set for a SELECT) and the Postgres fixture's tree.
// The checkboxes, the Selects, Run, Cancel, Commit all and Roll back all, the confirmation of a Production connection and the close
// question are driven with real clicks. The rules of the scheduler are proved on fakes in `multi_run::runner`; one test at the end runs on
// the real SQLite driver, through the same worker, to prove a statement really goes to a session of its own.

use crate::app::command_palette::StaticAction;
use crate::app::data_transfer::Namespace;
use crate::app::multi_run::runner::{Outcome, RunFailure, Status, TargetSession, Tx};
use crate::app::multi_run::MultiRunView;
use crate::app::structure_edit::apply::ApplyControl;
use crate::grid_arrow::ArrowGridSource;

/// What the fakes did, shared.
#[derive(Default)]
struct MrWorld {
    /// `connection/label:statement` and `connection/label:begin|commit|rollback`.
    log: std::sync::Mutex<Vec<String>>,
    /// A target whose label contains the text refuses statements that contain the other text.
    refuse: std::sync::Mutex<Vec<(String, String)>>,
    /// Statements wait until the run is cancelled.
    hang: std::sync::atomic::AtomicBool,
    delay_ms: std::sync::atomic::AtomicU64,
    in_flight: std::sync::atomic::AtomicUsize,
    max_in_flight: std::sync::atomic::AtomicUsize,
}

struct MrFake {
    label: String,
    world: std::sync::Arc<MrWorld>,
    control: std::sync::Arc<ApplyControl>,
}

fn mr_grid() -> ArrowGridSource {
    use arrow_array::{ArrayRef, RecordBatch, StringArray};
    let column: ArrayRef = std::sync::Arc::new(StringArray::from(vec!["a", "b", "c"]));
    ArrowGridSource::new(vec![std::sync::Arc::new(RecordBatch::try_from_iter([("name", column)]).expect("a batch"))])
}

impl MrFake {
    fn note(&self, what: &str) {
        self.world.log.lock().unwrap().push(format!("{}:{what}", self.label));
    }
}

impl TargetSession for MrFake {
    fn begin(&mut self) -> Result<(), RunFailure> {
        self.note("begin");
        Ok(())
    }

    fn run(&mut self, sql: &str) -> Result<Outcome, RunFailure> {
        use std::sync::atomic::Ordering::SeqCst;
        self.note(sql);
        let now = self.world.in_flight.fetch_add(1, SeqCst) + 1;
        self.world.max_in_flight.fetch_max(now, SeqCst);
        let started = std::time::Instant::now();
        let delay = std::time::Duration::from_millis(self.world.delay_ms.load(SeqCst));
        let result = loop {
            if self.control.is_cancelled() {
                break Err(RunFailure::Cancelled);
            }
            if !self.world.hang.load(SeqCst) && started.elapsed() >= delay {
                let refused = self.world.refuse.lock().unwrap().iter().any(|(target, fragment)| self.label.contains(target.as_str()) && sql.contains(fragment.as_str()));
                break if refused { Err(RunFailure::Failed(format!("{} refused {sql}", self.label))) } else { Ok(()) };
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        self.world.in_flight.fetch_sub(1, SeqCst);
        result.map(|()| if sql.starts_with("SELECT") { Outcome { grid: Some(mr_grid()), affected: 0 } } else { Outcome { grid: None, affected: 3 } })
    }

    fn commit(&mut self) -> Result<(), String> {
        self.note("commit");
        Ok(())
    }

    fn rollback(&mut self) -> bool {
        self.note("rollback");
        true
    }
}

struct MrRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    world: std::sync::Arc<MrWorld>,
    /// The SQL editor tab.
    editor: u64,
}

const MR_SQL: &str = "UPDATE orders SET status = 'x' WHERE id = 1;\nSELECT 1";

/// The Postgres fixture with a SQL editor tab on its `warehouse.public`, and the fakes wired in.
fn mr_rig(cx: &mut TestAppContext) -> MrRig<'_> {
    let (app, visual, ..) = oa_pg(cx);
    let world = std::sync::Arc::new(MrWorld::default());
    let wired = world.clone();
    let editor = app.update(visual, |this, _| {
        // These tests run whole scripts (the default runs the statement at the cursor).
        let mut settings = (**this.settings).clone();
        settings.editor.run_scope = crate::settings::RunScope::All;
        *this.settings = std::sync::Arc::new(settings);
        this.multi_run_injected = Some(std::sync::Arc::new(move |namespace: &Namespace, control: std::sync::Arc<ApplyControl>| -> Result<Box<dyn TargetSession>, String> {
            Ok(Box::new(MrFake { label: format!("{}/{}", namespace.connection, namespace.label()), world: wired.clone(), control }))
        }));
        let id = this.workspace.open_query_tab_with_metadata("Query", TabMetadata { connection_id: OA_PG.into(), database: "warehouse".into(), schema: Some("public".into()), ..Default::default() });
        this.workspace.tab_mut(id).unwrap().sql = MR_SQL.into();
        id
    });
    settle(visual);
    MrRig { app, visual, world, editor }
}

impl MrRig<'_> {
    fn open(&mut self) -> gpui::Entity<MultiRunView> {
        let editor = self.editor;
        self.visual.update(|window, cx| self.app.update(cx, |this, cx| this.run_on_databases_from_tab(Some(editor), window, cx)));
        settle(self.visual);
        self.view()
    }

    fn view(&mut self) -> gpui::Entity<MultiRunView> {
        self.app.read_with(self.visual, |this, _| this.multi_runs.values().next().cloned().expect("a Run on Databases tab is open"))
    }

    fn tab(&mut self) -> u64 {
        self.app.read_with(self.visual, |this, _| this.multi_runs.keys().next().copied().expect("a Run on Databases tab is open"))
    }

    fn snapshot(&mut self) -> crate::app::multi_run::ViewSnapshot {
        let view = self.view();
        view.read_with(self.visual, |view, _| view.snapshot())
    }

    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    /// Checks every target of the tree.
    fn all(&mut self) -> usize {
        self.click("mr-all");
        self.snapshot().chosen.len()
    }

    fn pick(&mut self, selector: &'static str, index: usize) {
        self.click(selector);
        click_select_option(self.visual, selector, 22.0, index);
    }

    fn wait_ended(&mut self) {
        let view = self.view();
        wait_until(self.visual, "the run to end", |visual| view.read_with(visual, |view, _| {
            let snapshot = view.snapshot();
            !snapshot.busy && !snapshot.results.is_empty()
        }));
        settle(self.visual);
    }

    fn run(&mut self) {
        self.click("mr-run");
        self.wait_ended();
    }

    fn statuses(&mut self) -> Vec<Status> {
        self.snapshot().results.into_iter().map(|(status, ..)| status).collect()
    }

    fn txs(&mut self) -> Vec<Tx> {
        self.snapshot().results.into_iter().map(|(_, tx, ..)| tx).collect()
    }

    fn log(&self) -> Vec<String> {
        self.world.log.lock().unwrap().clone()
    }
}

#[gpui::test]
fn the_editor_header_and_the_palette_open_run_on_databases_for_the_statements_of_the_editor(cx: &mut TestAppContext) {
    let mut rig = mr_rig(cx);
    assert!(rig.visual.debug_bounds("run-on-databases").is_some(), "the editor's header offers it");
    rig.click("run-on-databases");
    let (kind, connection) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.connection_id.clone())
    });
    assert_eq!((kind, connection.as_str()), (TabKind::MultiRun, OA_PG));
    for selector in ["multi-run-view", "mr-statement", "mr-run", "mr-tree", "mr-all", "mr-none", "mr-on-error", "mr-parallel", "mr-transaction", "mr-results"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // Only the editor's own namespace is chosen to start with; the tree lists the connections' databases.
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.chosen, [Namespace { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() }]);
    assert!(snapshot.targets > 1, "the tree lists more than one target");
    assert!(!snapshot.busy && snapshot.results.is_empty());

    // The palette command, from the editor again.
    let tab = rig.tab();
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    rig.app.update(rig.visual, |this, _| this.workspace.activate_tab(this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::Query).map(|tab| tab.id).unwrap()));
    settle(rig.visual);
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::RunOnDatabases.run(this, window, cx)));
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::MultiRun);

    // An empty editor has nothing to run: it says so and opens nothing.
    let tab = rig.tab();
    rig.app.update(rig.visual, |this, cx| {
        this.close_tab(tab, cx);
        this.workspace.tab_mut(this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::Query).map(|tab| tab.id).unwrap()).unwrap().sql = "   ".into();
    });
    let editor = rig.editor;
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.run_on_databases_from_tab(Some(editor), window, cx)));
    settle(rig.visual);
    assert!(rig.app.read_with(rig.visual, |this, _| this.multi_runs.is_empty() && this.sidebar.notice.as_deref().is_some_and(|notice| notice.contains("statement"))));
}

#[gpui::test]
fn the_targets_are_a_tree_of_checkboxes_remembered_for_the_editor(cx: &mut TestAppContext) {
    let mut rig = mr_rig(cx);
    rig.open();
    let total = rig.all();
    assert!(total > 2, "every database and connection is chosen: {total}");
    // One target off: its checkbox, and the connection's box follows (it is checked only when all of its targets are).
    let first = rig.snapshot().chosen[0].clone();
    rig.click("mr-target-0-0");
    let after = rig.snapshot().chosen;
    assert_eq!(after.len(), total - 1);
    assert!(!after.contains(&first), "the first target of the first connection is off");
    rig.click("mr-none");
    assert!(rig.snapshot().chosen.is_empty());
    // With nothing chosen Run does nothing.
    rig.click("mr-run");
    assert!(rig.snapshot().results.is_empty() && rig.world.log.lock().unwrap().is_empty());
    // The connection's own checkbox takes all of its targets in or out.
    rig.click("mr-conn-0");
    let of_connection = rig.snapshot().chosen.len();
    assert!(of_connection >= 2 && rig.snapshot().chosen.iter().all(|namespace| namespace.connection == OA_PG), "the connection of the editor has several targets: {of_connection}");
    rig.click("mr-conn-0");
    assert!(rig.snapshot().chosen.is_empty());

    // Run on two targets; the choice is kept for the editor: closed and opened again, the same two are chosen.
    rig.click("mr-target-0-0");
    rig.click("mr-target-0-1");
    let chosen = rig.snapshot().chosen;
    assert_eq!(chosen.len(), 2);
    rig.run();
    let tab = rig.tab();
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    settle(rig.visual);
    let editor = rig.editor;
    rig.app.update(rig.visual, |this, _| this.workspace.activate_tab(editor));
    rig.open();
    assert_eq!(rig.snapshot().chosen, chosen, "remembered per editor tab");
}

#[gpui::test]
fn a_run_lists_every_target_with_its_status_rows_and_time_and_a_result_set_opens_in_a_grid(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::SeqCst;
    let mut rig = mr_rig(cx);
    rig.world.delay_ms.store(25, SeqCst);
    rig.open();
    let total = rig.all();
    rig.run();
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.results.len(), total);
    for (status, tx, statements, affected) in &snapshot.results {
        assert_eq!((status.clone(), tx.clone(), *statements, *affected), (Status::Done, Tx::None, 2, 3));
    }
    // At most 4 at a time (the default), and more than one: they run in parallel.
    let most = rig.world.max_in_flight.load(SeqCst);
    assert!((2..=4).contains(&most), "ran {most} at a time");
    // Each target ran both statements on its own session, in order.
    let log = rig.log();
    assert_eq!(log.iter().filter(|line| line.ends_with(":UPDATE orders SET status = 'x' WHERE id = 1")).count(), total);
    assert_eq!(log.iter().filter(|line| line.ends_with(":SELECT 1")).count(), total);
    assert!(rig.visual.debug_bounds("mr-result-0").is_some() && rig.visual.debug_bounds("mr-status-0").is_some());
    assert!(rig.visual.debug_bounds("mr-summary").is_some(), "the summary line");

    // A click shows what the target returned: the rows of its last result set, in a grid.
    assert!(rig.visual.debug_bounds("mr-grid").is_none());
    rig.click("mr-result-1");
    assert_eq!(rig.snapshot().selected, Some(1));
    assert!(rig.visual.debug_bounds("mr-grid").is_some(), "the result set of the target is shown");
}

#[gpui::test]
fn stop_at_the_first_error_skips_the_targets_that_had_not_started_and_continue_tries_every_one(cx: &mut TestAppContext) {
    let mut rig = mr_rig(cx);
    rig.open();
    let total = rig.all();
    // One at a time, so the order is the tree's; the second target refuses.
    rig.pick("mr-parallel", 0);
    assert_eq!(rig.snapshot().parallel, 1);
    let second = rig.snapshot().chosen[1].clone();
    rig.world.refuse.lock().unwrap().push((format!("{}/{}", second.connection, second.label()), "UPDATE".into()));
    rig.run();
    let found = rig.statuses();
    assert_eq!(found[0], Status::Done);
    assert!(matches!(&found[1], Status::Failed(message) if message.contains("refused UPDATE")), "{found:?}");
    assert!(found[2..].iter().all(|status| *status == Status::Skipped), "{found:?}");
    // The error is on its row and in its detail.
    rig.click("mr-result-1");
    assert!(rig.visual.debug_bounds("mr-detail-error").is_some());
    // Continue: every target is tried, the failed one still fails.
    rig.pick("mr-on-error", 1);
    assert!(rig.snapshot().on_error_continue);
    rig.run();
    let found = rig.statuses();
    assert_eq!(found.len(), total);
    assert!(matches!(&found[1], Status::Failed(_)) && found.iter().enumerate().all(|(at, status)| at == 1 || *status == Status::Done), "{found:?}");
    // The failure is in the Error Log.
    assert!(rig.app.read_with(rig.visual, |this, _| this.error_log.log.last().is_some_and(|entry| entry.message.contains("Run on Databases") && entry.message.contains("refused UPDATE"))));
}

#[gpui::test]
fn manual_transactions_wait_for_commit_all_or_roll_back_all_and_closing_asks(cx: &mut TestAppContext) {
    let mut rig = mr_rig(cx);
    rig.open();
    let total = rig.all();
    rig.click("mr-transaction");
    assert!(rig.snapshot().transaction);
    assert!(rig.visual.debug_bounds("mr-transaction-hint").is_some());
    rig.run();
    assert!(rig.txs().iter().all(|tx| *tx == Tx::Open), "every target keeps its transaction open");
    assert_eq!(rig.log().iter().filter(|line| line.ends_with(":begin")).count(), total);
    assert!(!rig.log().iter().any(|line| line.ends_with(":commit") || line.ends_with(":rollback")), "nothing is decided before the choice");
    assert!(rig.visual.debug_bounds("mr-commit").is_some() && rig.visual.debug_bounds("mr-rollback").is_some() && rig.visual.debug_bounds("mr-pending").is_some());

    // Commit all.
    rig.click("mr-commit");
    let view = rig.view();
    wait_until(rig.visual, "the commits", |visual| view.read_with(visual, |view, _| !view.snapshot().busy));
    settle(rig.visual);
    assert!(rig.txs().iter().all(|tx| *tx == Tx::Committed), "{:?}", rig.txs());
    assert_eq!(rig.log().iter().filter(|line| line.ends_with(":commit")).count(), total);
    assert!(rig.visual.debug_bounds("mr-commit").is_none(), "nothing waits any more");

    // A failing target is rolled back at once; the others wait, and Roll back all ends them.
    let second = rig.snapshot().chosen[1].clone();
    rig.world.refuse.lock().unwrap().push((format!("{}/{}", second.connection, second.label()), "SELECT".into()));
    rig.pick("mr-on-error", 1);
    rig.run();
    let txs = rig.txs();
    assert_eq!(txs[1], Tx::RolledBack, "{txs:?}");
    assert!(txs.iter().enumerate().all(|(at, tx)| at == 1 || *tx == Tx::Open));
    rig.click("mr-rollback");
    let view = rig.view();
    wait_until(rig.visual, "the rollbacks", |visual| view.read_with(visual, |view, _| !view.snapshot().busy));
    settle(rig.visual);
    assert!(rig.txs().iter().all(|tx| *tx == Tx::RolledBack));

    // Closing the tab with transactions open asks, and rolls them back.
    rig.world.refuse.lock().unwrap().clear();
    rig.run();
    assert!(rig.txs().iter().all(|tx| *tx == Tx::Open));
    let before = rig.log().iter().filter(|line| line.ends_with(":rollback")).count();
    let tab = rig.tab();
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.confirm_close_tab(tab, window, cx)));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("discard-pending-body").is_some(), "closing a tab with open transactions asks");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(rig.app.read_with(rig.visual, |this, _| this.workspace.tab(tab).is_some()), "kept");
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.confirm_close_tab(tab, window, cx)));
    settle(rig.visual);
    rig.click("discard-pending-confirm");
    assert!(rig.app.read_with(rig.visual, |this, _| this.workspace.tab(tab).is_none() && this.multi_runs.is_empty()));
    let world = rig.world.clone();
    wait_until(rig.visual, "the rollbacks of the closed tab", |_| world.log.lock().unwrap().iter().filter(|line| line.ends_with(":rollback")).count() >= before + total);
}

#[gpui::test]
fn cancel_all_stops_the_statements_that_run_and_the_targets_that_wait(cx: &mut TestAppContext) {
    use std::sync::atomic::Ordering::SeqCst;
    let mut rig = mr_rig(cx);
    rig.world.hang.store(true, SeqCst);
    rig.open();
    rig.all();
    rig.click("mr-run");
    let world = rig.world.clone();
    wait_until(rig.visual, "two statements to hang", |_| world.in_flight.load(SeqCst) >= 2);
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("mr-cancel").is_some(), "Cancel is offered while it runs");
    rig.click("mr-cancel");
    rig.wait_ended();
    let found = rig.statuses();
    assert!(found.iter().all(|status| *status == Status::Cancelled), "{found:?}");
    assert!(rig.visual.debug_bounds("mr-cancel").is_none());
}

#[gpui::test]
fn a_read_only_connection_refuses_a_write_but_not_a_read_and_a_production_one_asks_first_listing_the_targets(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let mut rig = mr_rig(cx);
    // Read-only: a write is refused with the reason, nothing runs.
    publish_types(&rig.app, rig.visual, true);
    give_profile(&rig.app, rig.visual, OA_PG, typed(PRODUCTION));
    rig.open();
    rig.click("mr-run");
    let notice = rig.snapshot().notice.expect("the refusal is shown");
    assert!(notice.contains("UPDATE") && notice.contains("read-only"), "{notice}");
    assert!(rig.log().is_empty() && rig.snapshot().results.is_empty());

    // A read passes on the read-only connection (it asks first: Production confirms every execution).
    let editor = rig.editor;
    let tab = rig.tab();
    rig.app.update(rig.visual, |this, cx| {
        this.close_tab(tab, cx);
        this.workspace.tab_mut(editor).unwrap().sql = "SELECT 1".into();
        this.workspace.activate_tab(editor);
    });
    rig.open();
    rig.click("mr-run");
    assert!(rig.visual.debug_bounds("mr-confirm").is_some(), "Production asks");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(rig.log().is_empty(), "declined: nothing ran");

    // Production, writable: the write asks, the question lists the targets, and Run goes on.
    publish_types(&rig.app, rig.visual, false);
    let tab = rig.tab();
    rig.app.update(rig.visual, |this, cx| {
        this.close_tab(tab, cx);
        this.workspace.tab_mut(editor).unwrap().sql = MR_SQL.into();
        this.workspace.activate_tab(editor);
    });
    rig.open();
    rig.all();
    rig.click("mr-run");
    assert!(rig.visual.debug_bounds("mr-confirm").is_some(), "Production asks before it writes");
    assert!(rig.log().is_empty() && rig.snapshot().results.is_empty(), "nothing before the answer");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    rig.wait_ended();
    assert!(rig.statuses().iter().all(|status| *status == Status::Done));
}

#[gpui::test]
fn a_run_asks_about_the_dangerous_statements_while_the_connection_confirms_them_and_not_when_it_does_not(cx: &mut TestAppContext) {
    use crate::app::multi_run::runner::Settings;
    use crate::app::multi_run::RunRequest;
    let mut rig = mr_rig(cx);
    let target = Namespace { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() };
    let request = |statements: &[&str]| RunRequest {
        tab_id: 0,
        source_tab: None,
        targets: vec![target.clone()],
        statements: statements.iter().map(|sql| (*sql).to_owned()).collect(),
        write: Some("DELETE".into()),
        settings: Settings::default(),
    };
    let gate = |rig: &mut MrRig<'_>, statements: &[&str]| rig.app.read_with(rig.visual, |this, _| this.multi_run_gate(&request(statements)));
    // The dangerous ones are listed with their position; the safe one is not.
    let asked = gate(&mut rig, &["UPDATE orders SET status = 'x' WHERE id = 1", "DELETE FROM orders", "DROP TABLE t"]).expect("not refused").expect("it asks");
    assert_eq!(asked.dangers.len(), 2, "{:?}", asked.dangers);
    assert!(asked.dangers[0].starts_with("2. DELETE FROM orders") && asked.dangers[1].starts_with("3. DROP TABLE t"), "{:?}", asked.dangers);
    assert!(gate(&mut rig, &["UPDATE orders SET status = 'x' WHERE id = 1"]).expect("not refused").is_none(), "nothing dangerous: it just runs");
    // The setting is off: the user chose to run what they write.
    rig.app.update(rig.visual, |this, _| {
        let mut settings = (**this.settings).clone();
        settings.editor.confirm_dangerous = false;
        *this.settings = std::sync::Arc::new(settings);
    });
    assert!(gate(&mut rig, &["DELETE FROM orders", "DROP TABLE t"]).expect("not refused").is_none());
    rig.app.update(rig.visual, |this, _| {
        let mut settings = (**this.settings).clone();
        settings.editor.confirm_dangerous = true;
        *this.settings = std::sync::Arc::new(settings);
    });

    // In the tab: Run asks, and nothing runs before the answer.
    let editor = rig.editor;
    rig.app.update(rig.visual, |this, _| this.workspace.tab_mut(editor).unwrap().sql = "DELETE FROM orders".into());
    rig.open();
    rig.click("mr-run");
    assert!(rig.visual.debug_bounds("mr-confirm").is_some(), "a DELETE without WHERE asks");
    assert!(rig.log().is_empty() && rig.snapshot().results.is_empty());
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(rig.log().is_empty(), "declined: nothing ran");
}

#[gpui::test]
fn a_connection_that_has_no_transactions_turns_the_option_off_and_says_why(cx: &mut TestAppContext) {
    let mut rig = mr_rig(cx);
    // ClickHouse has no transactions: choosing one of its targets turns the box off.
    rig.app.update(rig.visual, |this, _| this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().kind = ConnectionKind::Clickhouse);
    rig.open();
    rig.all();
    assert!(rig.visual.debug_bounds("mr-transaction-unavailable").is_some());
    rig.click("mr-transaction");
    assert!(!rig.snapshot().transaction, "the box is off while such a target is chosen");
    rig.click("mr-none");
    assert!(rig.visual.debug_bounds("mr-transaction-unavailable").is_none());
    rig.click("mr-transaction");
    assert!(rig.snapshot().transaction, "and works again once it is not");
}

/// Drops the scratch databases of the live test, on success and on a panic alike.
struct MrLiveCleanup(std::sync::Arc<engine_driver_host::SharedDriverSession>, Vec<String>);

impl Drop for MrLiveCleanup {
    fn drop(&mut self) {
        for database in &self.1 {
            let _ = try_exec(&self.0, &format!("DROP DATABASE IF EXISTS \"{database}\""));
        }
    }
}

/// Live: `TABLEX_TEST_PG_URI=postgres://USER:PASSWORD@HOST:PORT/DB` (a PostgreSQL of its own). Two scratch databases are created and dropped.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL of its own)"]
fn live_postgres_run_on_two_databases_in_parallel_with_a_manual_transaction_committed_and_rolled_back(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_PG_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI to a PostgreSQL of its own");
        return;
    };
    let scratch = format!("tx_mr_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let (one, two) = (format!("{scratch}_a"), format!("{scratch}_b"));
    let mut rig = nav_rig(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let (app, key) = (rig.app.clone(), rig.key.clone());
    let _cleanup = MrLiveCleanup(rig.session.clone(), vec![one.clone(), two.clone()]);
    assert!(try_exec(&rig.session, &format!("CREATE DATABASE \"{one}\"")) && try_exec(&rig.session, &format!("CREATE DATABASE \"{two}\"")), "the scratch databases are made");
    // The tree lists them once the connection is opened.
    rig.expand(&connection_node(&key));
    let targets = [Namespace { connection: key.clone(), database: one.clone(), schema: "public".into() }, Namespace { connection: key.clone(), database: two.clone(), schema: "public".into() }];
    let editor = app.update(rig.visual, |this, _| {
        let mut settings = (**this.settings).clone();
        settings.editor.run_scope = crate::settings::RunScope::All;
        *this.settings = std::sync::Arc::new(settings);
        this.workspace.open_query_tab_with_metadata("Query", TabMetadata { connection_id: key.clone(), database: one.clone(), schema: Some("public".into()), ..Default::default() })
    });
    // One run of `sql` on both databases (a new tab each time), with a manual transaction when asked; the statuses and the transactions.
    let run = |rig: &mut SqlRig<'_>, sql: &str, transaction: bool| -> Vec<(Status, Tx)> {
        app.update(rig.visual, |this, cx| {
            if let Some(tab) = this.multi_runs.keys().next().copied() {
                this.close_tab(tab, cx);
            }
            this.workspace.tab_mut(editor).unwrap().sql = sql.into();
            this.workspace.activate_tab(editor);
        });
        rig.visual.update(|window, cx| app.update(cx, |this, cx| this.run_on_databases_from_tab(Some(editor), window, cx)));
        settle(rig.visual);
        let view = app.read_with(rig.visual, |this, _| this.multi_runs.values().next().cloned().expect("the tab opened"));
        view.update(rig.visual, |view, cx| view.choose_for_test(&targets, cx));
        if transaction {
            oa_click(rig.visual, "mr-transaction");
        }
        oa_click(rig.visual, "mr-run");
        wait_until(rig.visual, "the run to end", |visual| view.read_with(visual, |view, _| {
            let snapshot = view.snapshot();
            !snapshot.busy && snapshot.results.len() == 2
        }));
        settle(rig.visual);
        view.read_with(rig.visual, |view, _| view.snapshot().results.into_iter().map(|(status, tx, ..)| (status, tx)).collect())
    };
    let done = |tx: Tx| vec![(Status::Done, tx.clone()), (Status::Done, tx)];

    assert_eq!(run(&mut rig, "CREATE TABLE t(x int)", false), done(Tx::None), "the table is made in both databases");
    // Inserted in a transaction and rolled back: nothing stays.
    assert_eq!(run(&mut rig, "INSERT INTO t VALUES (1)", true), done(Tx::Open), "each database keeps its transaction open");
    oa_click(rig.visual, "mr-rollback");
    let view = app.read_with(rig.visual, |this, _| this.multi_runs.values().next().cloned().unwrap());
    wait_until(rig.visual, "the rollbacks", |visual| view.read_with(visual, |view, _| !view.snapshot().busy));
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().results.into_iter().map(|(_, tx, ..)| tx).collect::<Vec<_>>()), [Tx::RolledBack, Tx::RolledBack]);
    // `1 / count(*)` fails on an empty table: both are empty.
    let empty = run(&mut rig, "SELECT 1 / (CASE WHEN count(*) = 0 THEN 1 ELSE 0 END) FROM t", false);
    assert_eq!(empty, done(Tx::None), "the rollback kept nothing");
    // Inserted and committed: one row stays in each.
    assert_eq!(run(&mut rig, "INSERT INTO t VALUES (1)", true), done(Tx::Open));
    oa_click(rig.visual, "mr-commit");
    let view = app.read_with(rig.visual, |this, _| this.multi_runs.values().next().cloned().unwrap());
    wait_until(rig.visual, "the commits", |visual| view.read_with(visual, |view, _| !view.snapshot().busy));
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().results.into_iter().map(|(_, tx, ..)| tx).collect::<Vec<_>>()), [Tx::Committed, Tx::Committed]);
    assert_eq!(run(&mut rig, "SELECT 1 / count(*) FROM t", false), done(Tx::None), "a row was committed in each database");
    // A statement the server refuses fails both targets, in the server's words.
    let refused = run(&mut rig, "SELECT * FROM no_such_table", false);
    assert!(refused.iter().all(|(status, _)| matches!(status, Status::Failed(message) if message.contains("no_such_table"))), "{refused:?}");
}

#[gpui::test]
fn on_a_real_driver_the_statements_go_to_a_session_of_their_own_and_the_rows_come_back_in_the_grid(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ACTIONS_SEED);
    let rig = oa_rig(cx, &db);
    let (app, key) = (rig.app.clone(), rig.key.clone());
    let editor = app.update(rig.visual, |this, _| {
        let mut settings = (**this.settings).clone();
        settings.editor.run_scope = crate::settings::RunScope::All;
        *this.settings = std::sync::Arc::new(settings);
        let id = this.workspace.open_query_tab_with_metadata("Query", TabMetadata { connection_id: key.clone(), database: "main".into(), schema: Some("main".into()), ..Default::default() });
        this.workspace.tab_mut(id).unwrap().sql = "INSERT INTO items(name) VALUES ('z'); SELECT count(*) AS n FROM items".into();
        id
    });
    settle(rig.visual);
    rig.visual.update(|window, cx| app.update(cx, |this, cx| this.run_on_databases_from_tab(Some(editor), window, cx)));
    settle(rig.visual);
    let view = app.read_with(rig.visual, |this, _| this.multi_runs.values().next().cloned().expect("the tab opened"));
    assert_eq!(view.read_with(rig.visual, |view, _| view.snapshot().chosen), [Namespace { connection: key.clone(), database: "main".into(), schema: "main".into() }]);
    oa_click(rig.visual, "mr-run");
    wait_until(rig.visual, "the run to end", |visual| view.read_with(visual, |view, _| {
        let snapshot = view.snapshot();
        !snapshot.busy && !snapshot.results.is_empty()
    }));
    settle(rig.visual);
    let results = view.read_with(rig.visual, |view, _| view.snapshot().results);
    assert_eq!(results, [(Status::Done, Tx::None, 2, 1)], "two statements ran, one row was inserted");
    assert_eq!(db.sql("SELECT count(*) FROM items"), "4", "it went to the database");
    oa_click(rig.visual, "mr-result-0");
    assert!(rig.visual.debug_bounds("mr-grid").is_some(), "the rows of the SELECT are in the grid");
    // A statement the server refuses fails the target with the server's words.
    app.update(rig.visual, |this, _| this.workspace.tab_mut(editor).unwrap().sql = "SELECT * FROM no_such_table".into());
    let tab = app.read_with(rig.visual, |this, _| this.multi_runs.keys().next().copied().unwrap());
    app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    rig.visual.update(|window, cx| app.update(cx, |this, cx| this.run_on_databases_from_tab(Some(editor), window, cx)));
    settle(rig.visual);
    oa_click(rig.visual, "mr-run");
    let view = app.read_with(rig.visual, |this, _| this.multi_runs.values().next().cloned().unwrap());
    wait_until(rig.visual, "the failed run to end", |visual| view.read_with(visual, |view, _| {
        let snapshot = view.snapshot();
        !snapshot.busy && !snapshot.results.is_empty()
    }));
    let results = view.read_with(rig.visual, |view, _| view.snapshot().results);
    assert!(matches!(&results[0].0, Status::Failed(message) if message.contains("no_such_table")), "{results:?}");
}
