// A running query never leaves a tab stuck: a new run replaces the live one (the live run's driver operation is
// cancelled, its late result dropped), the result area keeps its rows under a layer with the elapsed time and a
// Cancel, and Run is a Cancel meanwhile. SQL (the editor and a table tab, on the real SQLite driver), MongoDB and Redis
// (the driver host's mock driver with the session lock held, so the run is really in flight with its operation).

/// A WHERE of a table tab that runs far longer than any test waits, unless the driver is cancelled.
const SLOW_WHERE: &str = "id IN (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 4000000000) \
     SELECT count(*) FROM c)";

fn running_run_of(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, tab: u64) -> Option<crate::query::QueryRunId> {
    app.read_with(visual, |this, _| match this.workspace.runtime(tab).unwrap().query.status() {
        crate::query::QueryStatus::Running { run } => Some(*run),
        _ => None,
    })
}

/// Makes the live run of `tab` `ago` old (the test clock moves timers, not the instants a run was started at).
fn age_the_run(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab: u64, ago: std::time::Duration) {
    app.update(visual, |this, cx| {
        let (run, _) = this.query_tasks.started_at.get(&tab).copied().expect("the run has started");
        let started = std::time::Instant::now().checked_sub(ago).expect("the clock is older than the backdating");
        this.query_tasks.started_at.insert(tab, (run, started));
        this.notify_tab(tab, cx);
    });
    settle(visual);
}

/// The timers of the tab's elapsed time (one while it runs, none after).
fn running_tickers(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> usize {
    app.read_with(visual, |this, _| this.query_tasks.tickers.len())
}

fn operation_id_of(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, tab: u64) -> Option<engine_driver_api::OperationId> {
    app.read_with(visual, |this, _| this.driver_runtime.query_operations.get(&tab).map(|operation| operation.operation_id))
}

/// Lets the clock of the test run on: the timer of a running tab fires and draws the tab again.
fn advance_running(visual: &mut gpui::VisualTestContext, by: std::time::Duration) {
    visual.cx.executor().advance_clock(by);
    settle(visual);
}

/// The layer is up and the old rows are still under it.
fn assert_running_layer_over_rows(visual: &mut gpui::VisualTestContext, rows_selector: &'static str) {
    assert!(visual.debug_bounds("running-overlay").is_some(), "the running layer shows");
    assert!(visual.debug_bounds("running-overlay-text").is_some() && visual.debug_bounds("running-cancel").is_some());
    assert!(visual.debug_bounds(rows_selector).is_some(), "the rows of the last result stay under it");
}

fn assert_no_running_layer(visual: &mut gpui::VisualTestContext) {
    assert!(visual.debug_bounds("running-overlay").is_none(), "no running layer");
}

#[test]
fn the_running_text_counts_the_whole_seconds() {
    // The layer's words: "Running query… 12s", the minutes past a minute, and just the words while no clock runs.
    assert_eq!(super::results::running::running_text(Some(std::time::Duration::from_millis(12_990))), "Running query… 12s");
    assert_eq!(super::results::running::running_text(Some(std::time::Duration::from_secs(125))), "Running query… 2m 05s");
    assert_eq!(super::results::running::running_text(None), "Running query…");
}

// --- SQL editor ----------------------------------------------------------------------------------------------

#[gpui::test]
fn a_slow_editor_query_shows_its_time_over_the_old_rows_and_cancel_stops_it(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.run("SELECT id, name FROM items ORDER BY id");
    rig.wait_not_running("the first result");
    assert_eq!(rig.rows(), 5);
    assert_no_running_layer(rig.visual);

    rig.run(LONG_QUERY);
    let (app, tab) = (rig.app.clone(), rig.tab);
    // Just started: nothing yet (a quick query never flashes it), and the old rows are plain.
    age_the_run(&app, rig.visual, tab, std::time::Duration::ZERO);
    assert_no_running_layer(rig.visual);
    assert!(rig.visual.debug_bounds("grid-body-cell-0-0").is_some());
    assert_eq!(running_tickers(&app, rig.visual), 1, "one timer for the running tab");

    // Twelve seconds in: the timer draws the layer, and the rows stay.
    age_the_run(&app, rig.visual, tab, std::time::Duration::from_secs(12));
    advance_running(rig.visual, std::time::Duration::from_secs(1));
    assert_running_layer_over_rows(rig.visual, "grid-body-cell-0-0");
    assert_eq!(rig.rows(), 5, "the rows are not blanked");
    assert_eq!(running_tickers(&app, rig.visual), 1, "still one timer, not one per redraw");

    // Cancel: the driver is told, the tab is idle again, the old rows stay with a notice, the timer is gone.
    rig.click("running-cancel");
    assert_eq!(rig.status(), crate::query::QueryStatus::Cancelled);
    assert!(!rig.operation_registered());
    rig.wait_driver_idle();
    settle(rig.visual);
    assert_no_running_layer(rig.visual);
    assert!(rig.visual.debug_bounds("query-cancelled-notice").is_some(), "the notice over the old rows");
    assert!(rig.visual.debug_bounds("grid-body-cell-0-0").is_some());
    assert_eq!(rig.rows(), 5);
    assert_eq!(running_tickers(&app, rig.visual), 0, "the timer ended with the run");
    assert!(rig.log().is_empty(), "{:?}", rig.log());
}

#[gpui::test]
fn the_editor_run_button_cancels_the_slow_query_and_a_cancel_with_no_rows_says_so_in_the_empty_area(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.run(LONG_QUERY);
    let (app, tab) = (rig.app.clone(), rig.tab);
    settle(rig.visual);
    age_the_run(&app, rig.visual, tab, std::time::Duration::from_secs(3));
    advance_running(rig.visual, std::time::Duration::from_secs(1));
    // Nothing was shown before: the layer is over the empty area.
    assert!(rig.visual.debug_bounds("running-overlay").is_some());
    rig.click("running-cancel");
    rig.wait_driver_idle();
    settle(rig.visual);
    assert_eq!(rig.status(), crate::query::QueryStatus::Cancelled);
    assert!(rig.visual.debug_bounds("result-empty-state").is_some(), "no rows: the empty area says it was cancelled");
    assert!(rig.visual.debug_bounds("query-cancelled-notice").is_none(), "and the notice is not said twice");
}

#[gpui::test]
fn a_new_run_replaces_the_running_one_in_the_editor(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.run(LONG_QUERY);
    settle(rig.visual);
    std::thread::sleep(std::time::Duration::from_millis(150));
    let (app, tab) = (rig.app.clone(), rig.tab);
    let first = running_run_of(&app, rig.visual, tab).expect("the long query runs");
    let first_operation = operation_id_of(&app, rig.visual, tab).expect("with its operation");

    // Cmd+Enter again with another statement: no refusal, the long query is cancelled and the new one runs.
    rig.run("SELECT id FROM items ORDER BY id");
    let second = running_run_of(&app, rig.visual, tab);
    assert!(second.is_none_or(|second| second != first), "a new run id, never the old one");
    assert_ne!(operation_id_of(&app, rig.visual, tab), Some(first_operation), "the old operation is not the tab's any more");
    rig.wait_not_running("the replacing query");
    assert_eq!(rig.status(), crate::query::QueryStatus::Ready { rows: 5 });
    assert_eq!(rig.rows(), 5);
    assert_eq!(rig.last_executed().as_deref(), Some("SELECT id FROM items ORDER BY id"));
    // The driver really stopped the long one, and its late end changed nothing.
    rig.wait_driver_idle();
    settle(rig.visual);
    assert_eq!(rig.status(), crate::query::QueryStatus::Ready { rows: 5 });
    assert!(rig.log().is_empty(), "{:?}", rig.log());
    assert_eq!(running_tickers(&app, rig.visual), 0);
}

#[gpui::test]
fn refresh_and_paging_replace_the_running_query_in_the_editor(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.set_page_size(2);
    let shown = "SELECT id, name FROM items ORDER BY id";
    rig.run(shown);
    rig.wait_not_running("page 1");
    assert_eq!((rig.first_column(), rig.paging()), (vec!["1".to_string(), "2".to_string()], (0, true)));
    let (app, tab) = (rig.app.clone(), rig.tab);

    // Refresh while the long query runs: the statement on screen runs again in its place.
    rig.run(LONG_QUERY);
    settle(rig.visual);
    let long = running_run_of(&app, rig.visual, tab).expect("the long query runs");
    app.update(rig.visual, |this, cx| this.rerun_shown_result(tab, false, cx));
    assert_ne!(running_run_of(&app, rig.visual, tab), Some(long));
    rig.wait_not_running("the refresh");
    assert_eq!(rig.status(), crate::query::QueryStatus::Ready { rows: 2 });
    assert_eq!(rig.last_executed().as_deref(), Some(shown));
    rig.wait_driver_idle();

    // The next page while it runs: the page replaces it.
    rig.run(LONG_QUERY);
    settle(rig.visual);
    rig.next_page();
    rig.wait_not_running("page 2");
    assert_eq!(rig.first_column(), ["3", "4"]);
    assert_eq!(rig.paging(), (1, true));
    rig.wait_driver_idle();
    assert!(rig.log().is_empty(), "{:?}", rig.log());
}

#[gpui::test]
fn the_other_tabs_stay_usable_while_a_query_runs(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.run(LONG_QUERY);
    settle(rig.visual);
    let (app, slow) = (rig.app.clone(), rig.tab);
    age_the_run(&app, rig.visual, slow, std::time::Duration::from_secs(2));
    advance_running(rig.visual, std::time::Duration::from_secs(1));
    assert!(rig.visual.debug_bounds("running-overlay").is_some());

    // A second tab of the same connection: its editor takes keys and its own run starts (behind the slow one on this
    // SQLite connection), with a layer of its own; the slow tab's layer is not over it.
    let key = rig.key.clone();
    let other = app.update(rig.visual, |this, cx| {
        let other = this.workspace.open_query_tab_with_metadata(
            "SQL 2",
            TabMetadata { connection_id: key, ..Default::default() },
        );
        this.activate_tab_ui(other, cx);
        other
    });
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("running-overlay").is_none(), "the slow tab's layer is not over the other tab");
    let editor = rig.visual.debug_bounds("query-editor-area").expect("the other tab's editor");
    rig.visual.simulate_click(editor.center(), Default::default());
    rig.visual.simulate_input("SELECT id FROM items ORDER BY id");
    settle(rig.visual);
    assert_eq!(app.read_with(rig.visual, |this, _| this.workspace.tab(other).unwrap().sql.clone()), "SELECT id FROM items ORDER BY id");
    app.update(rig.visual, |this, cx| this.run_active_tab_query(cx));
    settle(rig.visual);
    assert!(running_run_of(&app, rig.visual, other).is_some() && running_run_of(&app, rig.visual, slow).is_some(), "both run");
    age_the_run(&app, rig.visual, other, std::time::Duration::from_secs(3));
    advance_running(rig.visual, std::time::Duration::from_secs(1));
    assert!(rig.visual.debug_bounds("running-overlay").is_some(), "the other tab has its own layer");

    // Back on the slow tab: its layer is there, and cancelling it leaves the other tab's run alone, which then finishes.
    app.update(rig.visual, |this, cx| this.activate_tab_ui(slow, cx));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("running-overlay").is_some());
    rig.click("running-cancel");
    assert_eq!(app.read_with(rig.visual, |this, _| this.workspace.runtime(slow).unwrap().query.status().clone()), crate::query::QueryStatus::Cancelled);
    wait_until(rig.visual, "the other tab's result", |visual| {
        app.read_with(visual, |this, _| {
            matches!(this.workspace.runtime(other).unwrap().query.status(), crate::query::QueryStatus::Ready { rows: 5 })
        })
    });
    rig.wait_driver_idle();
    settle(rig.visual);
    assert_eq!(running_tickers(&app, rig.visual), 0);
}

// --- SQL table -----------------------------------------------------------------------------------------------

impl SqlRig<'_> {
    /// Types a table tab's WHERE with the keyboard.
    fn type_where(&mut self, text: &str) {
        sql_table_replace_text(self.visual, "sql-where-field", text);
    }

    /// Starts the table tab's query with `where_text` as its WHERE (the Execute path of the tab, without waiting for it).
    fn start_table_query(&mut self, where_text: &str) {
        let (tab, where_text) = (self.tab, where_text.to_string());
        self.app.update(self.visual, |this, cx| {
            this.workspace.tab_mut(tab).unwrap().table_where = where_text;
            this.submit_sql_table_query(tab, cx);
        });
        settle(self.visual);
    }
}

#[gpui::test]
fn a_slow_table_query_shows_the_layer_and_run_turns_into_cancel(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    assert_eq!(rig.rows(), 3);
    assert!(rig.visual.debug_bounds("sql-run").is_some() && rig.visual.debug_bounds("run-query").is_none(), "Run before");
    let (app, tab) = (rig.app.clone(), rig.tab);

    rig.start_table_query(SLOW_WHERE);
    assert!(running_run_of(&app, rig.visual, tab).is_some());
    age_the_run(&app, rig.visual, tab, std::time::Duration::from_secs(12));
    advance_running(rig.visual, std::time::Duration::from_secs(1));
    assert_running_layer_over_rows(rig.visual, "grid-body-cell-0-0");
    assert_eq!(rig.rows(), 3, "the rows of the table stay");
    // The toolbar's Run is a Cancel now, in the same place.
    assert!(rig.visual.debug_bounds("run-query").is_some(), "Run turned into Cancel");

    rig.click("run-query");
    assert_eq!(rig.status(), crate::query::QueryStatus::Cancelled);
    rig.wait_driver_idle();
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("run-query").is_none() && rig.visual.debug_bounds("sql-run").is_some(), "Run is back");
    assert_no_running_layer(rig.visual);
    assert!(rig.visual.debug_bounds("query-cancelled-notice").is_some());
    assert_eq!(rig.rows(), 3);
}

#[gpui::test]
fn enter_in_the_where_replaces_the_running_table_query(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    let (app, tab) = (rig.app.clone(), rig.tab);
    rig.start_table_query(SLOW_WHERE);
    let slow = running_run_of(&app, rig.visual, tab).expect("the slow query runs");

    // Enter is not swallowed while the query runs.
    rig.type_where("id < 3");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert_ne!(running_run_of(&app, rig.visual, tab), Some(slow));
    rig.wait_not_running("the replacing query");
    assert_eq!(rig.status(), crate::query::QueryStatus::Ready { rows: 2 });
    assert_eq!(rig.rows(), 2);
    rig.wait_driver_idle();
    assert!(rig.log().is_empty(), "{:?}", rig.log());
}

#[gpui::test]
fn execute_in_the_expanded_where_and_the_run_button_replace_the_running_table_query(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    let (app, tab) = (rig.app.clone(), rig.tab);
    rig.start_table_query(SLOW_WHERE);
    let slow = running_run_of(&app, rig.visual, tab).expect("the slow query runs");

    // The expanded editor's Execute is enabled while a query runs and replaces it.
    rig.click("sql-where-expand");
    rig.click("sql-where-editor-area");
    rig.visual.simulate_keystrokes("secondary-a");
    rig.visual.simulate_input("id = 2");
    settle(rig.visual);
    rig.click("sql-where-execute");
    assert_ne!(running_run_of(&app, rig.visual, tab), Some(slow));
    rig.wait_not_running("the replacing query");
    assert_eq!(rig.rows(), 1);
    rig.wait_driver_idle();
}

#[gpui::test]
fn refresh_replaces_the_running_table_query_without_an_alert(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    let (app, tab) = (rig.app.clone(), rig.tab);
    rig.start_table_query(SLOW_WHERE);
    let slow = running_run_of(&app, rig.visual, tab).expect("the slow query runs");
    let first = operation_id_of(&app, rig.visual, tab);

    // The footer's Refresh runs the table again (its applied WHERE is the slow one): a new run in place of the old.
    rig.click("result-refresh");
    let refreshed = running_run_of(&app, rig.visual, tab);
    assert!(refreshed.is_some_and(|run| run != slow), "a new run replaced it");
    assert_ne!(operation_id_of(&app, rig.visual, tab), first);
    let alert = rig.visual.update(|window, cx| {
        use gpui_component::WindowExt as _;
        window.has_active_dialog(cx)
    });
    assert!(!alert, "no \"wait for the operation\" alert");
    // Cancel what is left.
    rig.click("run-query");
    rig.wait_driver_idle();
}

#[gpui::test]
fn the_page_buttons_replace_the_running_table_query(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.set_page_size(2);
    rig.open_table("items");
    assert_eq!(rig.rows(), 2);
    assert_eq!(rig.paging(), (0, true));
    let (app, tab) = (rig.app.clone(), rig.tab);
    rig.start_table_query(SLOW_WHERE);
    let slow = running_run_of(&app, rig.visual, tab).expect("the slow query runs");

    // Next is enabled while it runs; the next page of the rows on screen replaces the run.
    rig.click("page-next");
    assert_ne!(running_run_of(&app, rig.visual, tab), Some(slow));
    rig.wait_not_running("the next page");
    assert_eq!(rig.paging(), (1, false));
    assert_eq!(rig.rows(), 1);
    rig.wait_driver_idle();
    assert!(rig.log().is_empty(), "{:?}", rig.log());
}

#[gpui::test]
fn apply_in_the_filter_builder_replaces_the_running_table_query(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.open_table("items");
    let (app, tab) = (rig.app.clone(), rig.tab);
    rig.start_table_query(SLOW_WHERE);
    let slow = running_run_of(&app, rig.visual, tab).expect("the slow query runs");

    rig.click("sql-filter-control");
    assert!(rig.visual.debug_bounds("sql-filter-panel").is_some(), "the builder opens over a running query");
    rig.click("sql-filter-value-1");
    rig.visual.simulate_input("3");
    settle(rig.visual);
    rig.click("sql-filter-apply");
    assert_ne!(running_run_of(&app, rig.visual, tab), Some(slow), "Apply replaced the run");
    rig.wait_not_running("the filtered query");
    assert_eq!(rig.rows(), 1);
    rig.wait_driver_idle();
}

// --- the columns of a table tab while its first query runs -----------------------------------------------------

#[gpui::test]
fn a_table_tab_loads_its_columns_beside_its_first_query(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.database = "main".into();
        target.schema = None;
        target.collection = "items".into();
        target.query_mode = Some(QueryMode::SqlTable);
        target.applied_where = SLOW_WHERE.into();
        target.table_where = SLOW_WHERE.into();
        let target = target.clone();
        let sql = crate::sql_table::base_select(this.sql_table_dialect(&target), None, "items").unwrap();
        this.workspace.tab_mut(tab).unwrap().sql = sql;
        this.workspace.runtime_mut(tab).unwrap().structure_columns.clear();
        this.run_active_tab_query(cx);
    });
    // The first query is far from done, and the columns are there: the filter builder has them.
    rig.wait_structure();
    assert!(running_run_of(&app, rig.visual, tab).is_some(), "the first query still runs");
    let names = app.read_with(rig.visual, |this, _| {
        this.workspace.runtime(tab).unwrap().structure_columns.iter().map(|column| column.name.clone()).collect::<Vec<_>>()
    });
    assert_eq!(names, ["id", "name", "qty"]);
    rig.click("sql-filter-control");
    assert!(rig.visual.debug_bounds("sql-filter-panel").is_some());
    assert!(rig.visual.debug_bounds("sql-filter-column-1").is_some(), "a rule with the table's columns to pick from");
    rig.visual.simulate_keystrokes("escape");
    rig.click("run-query");
    rig.wait_driver_idle();
}

#[test]
fn a_column_load_that_hangs_is_dropped_when_its_timer_ends() {
    use super::navigator_ui::before;
    assert_eq!(smol::block_on(before(async {}, std::future::pending::<u8>())), None, "the timer ends first");
    assert_eq!(smol::block_on(before(std::future::pending::<()>(), async { 7u8 })), Some(7), "the load answers first");
}

#[gpui::test]
fn a_column_load_that_failed_is_read_again(cx: &mut TestAppContext) {
    let db = SqliteDb::new(EDIT_ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| {
        let target = this.workspace.tab_mut(tab).unwrap();
        target.database = "main".into();
        target.collection = "items".into();
        target.query_mode = Some(QueryMode::SqlTable);
        // What a load that timed out leaves: nothing loading, no columns, the reason.
        let runtime = this.workspace.runtime_mut(tab).unwrap();
        runtime.structure_loading = false;
        runtime.structure_error = Some("Reading the table's columns took longer than 20s. Refresh to try again.".into());
        this.reload_table_structure(tab, cx);
    });
    rig.wait_structure();
    app.read_with(rig.visual, |this, _| {
        let runtime = this.workspace.runtime(tab).unwrap();
        assert!(!runtime.structure_loading && runtime.structure_error.is_none(), "{:?}", runtime.structure_error);
    });
}

// --- MongoDB and Redis on the mock driver --------------------------------------------------------------------

/// Another thread holds the session's lock until this is dropped: a run that reads its page through the session waits
/// there, in flight, with its driver operation registered.
struct SessionHold {
    release: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SessionHold {
    fn new(session: std::sync::Arc<engine_driver_host::SharedDriverSession>) -> Self {
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let guard = session.lock().expect("session lock");
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
            drop(guard);
        });
        locked_rx.recv().expect("lock held");
        Self { release: Some(release), thread: Some(thread) }
    }
}

impl Drop for SessionHold {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `connection` of the scenario app answered by the host's mock driver instead of the fixture.
fn attach_mock_driver(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    connection: &str,
    driver_id: &str,
    features: &[&str],
) -> std::sync::Arc<engine_driver_host::SharedDriverSession> {
    visual.dispatcher.allow_parking();
    let (connection, driver_id) = (connection.to_string(), driver_id.to_string());
    let features: Vec<String> = features.iter().map(|feature| feature.to_string()).collect();
    app.update(visual, |this, _| {
        this.scenario_ui.service = None;
        let handle = engine_driver_host::DriverLoader.load(&mock_driver_dylib()).expect("mock driver loads");
        let session = handle.connect(r#"{"uri":"mock://local","name":"test"}"#).expect("mock session");
        let engine_id = session.connection_id();
        let session = std::sync::Arc::new(engine_driver_host::SharedDriverSession::new(session));
        this.driver_runtime.sessions.insert(connection.clone(), session.clone());
        this.driver_runtime.connection_ids.insert(connection.clone(), engine_id);
        this.driver_runtime.capabilities.insert(
            connection.clone(),
            std::sync::Arc::new(engine_driver_api::DriverCapabilities::new(&driver_id, "Mock", features)),
        );
        this.driver_ui.handles.insert(driver_id, handle);
        session
    })
}

/// Waits until the mock driver has let go of every operation: the runs that waited behind the held session (and were
/// cancelled) have ended, so nothing is still on its way into the driver when the test closes.
fn wait_mock_idle(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, driver_id: &str) {
    let handle = app.read_with(visual, |this, _| this.driver_ui.handles.get(driver_id).cloned().expect("the mock driver"));
    wait_until(visual, "the mock driver to finish its operations", |_| handle.active_operation_count() == 0);
}

#[gpui::test]
fn a_mongodb_collection_tab_shows_the_layer_and_run_turns_into_cancel(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "mongo-grid", "populated");
    visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    settle(visual);
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    let rows = app.read_with(visual, |this, _| this.grid(tab).row_count());
    assert!(rows > 0);
    let session = attach_mock_driver(
        &app,
        visual,
        crate::ui_fixture::MONGO_ID,
        "mongodb",
        &["navigator", "query.find", "operation.cancel", "query.page_lease", "query.arrow_c_data"],
    );
    let hold = SessionHold::new(session);

    // Run: the query is in flight (its page waits behind the held session).
    click_debug_button(visual, "mongo-run");
    let first = running_run_of(&app, visual, tab).expect("the query runs");
    assert!(operation_id_of(&app, visual, tab).is_some(), "with its driver operation");
    age_the_run(&app, visual, tab, std::time::Duration::from_secs(12));
    advance_running(visual, std::time::Duration::from_secs(1));
    assert_running_layer_over_rows(visual, "grid-body-cell-0-0");
    assert_eq!(app.read_with(visual, |this, _| this.grid(tab).row_count()), rows, "the page on screen is not blanked");
    // Run is Cancel meanwhile, and nothing says a query is running as a reason not to run.
    assert!(visual.debug_bounds("run-query").is_some(), "Run turned into Cancel");
    assert!(app.update(visual, |this, _| this.mongo_run_block(tab)).is_none(), "a running query is not a block");

    // Enter in FILTER replaces the run.
    let filter = app.update_in(visual, |this, window, cx| this.mongo_filter_editor(tab, window, cx));
    app.update_in(visual, |_, window, cx| filter.update(cx, |state, cx| state.focus(window, cx)));
    visual.simulate_keystrokes("enter");
    settle(visual);
    let second = running_run_of(&app, visual, tab).expect("the query runs again");
    assert_ne!(second, first, "Enter started a new run");
    assert!(!app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().mongo.run_refused), "and was not refused");

    // Cancel from the toolbar.
    click_debug_button(visual, "run-query");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().query.status().clone()), crate::query::QueryStatus::Cancelled);
    assert!(operation_id_of(&app, visual, tab).is_none());
    settle(visual);
    assert!(visual.debug_bounds("mongo-run").is_some() && visual.debug_bounds("run-query").is_none(), "Run is back");
    assert!(visual.debug_bounds("query-cancelled-notice").is_some());
    assert_eq!(running_tickers(&app, visual), 0);
    drop(hold);
    wait_mock_idle(&app, visual, "mongodb");
}

#[gpui::test]
fn a_redis_key_tab_shows_the_layer_and_cancel_and_a_refresh_replaces_the_run(cx: &mut TestAppContext) {
    let (app, visual) = redis_scenario_app(cx);
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    assert!(app.read_with(visual, |this, _| this.workspace.tab(tab).unwrap().query_mode.is_redis_key()));
    let rows = app.read_with(visual, |this, _| this.grid(tab).row_count());
    assert!(rows > 0);
    let session = attach_mock_driver(
        &app,
        visual,
        crate::ui_fixture::REDIS_ID,
        ConnectionKind::Redis.driver_id(),
        &["navigator", "query.redis_key", "query.redis_command", "operation.cancel", "query.arrow_c_data"],
    );
    let hold = SessionHold::new(session);

    app.update(visual, |this, cx| this.run_tab_query(tab, cx));
    settle(visual);
    let first = running_run_of(&app, visual, tab).expect("the key is read again");
    assert!(operation_id_of(&app, visual, tab).is_some());
    age_the_run(&app, visual, tab, std::time::Duration::from_secs(5));
    advance_running(visual, std::time::Duration::from_secs(1));
    assert!(visual.debug_bounds("running-overlay").is_some(), "the layer shows over the key's value");
    assert_eq!(app.read_with(visual, |this, _| this.grid(tab).row_count()), rows, "the value on screen stays");

    // Refresh replaces the read; Cancel ends the new one.
    click_debug_button(visual, "result-refresh");
    let second = running_run_of(&app, visual, tab).expect("the read goes on");
    assert_ne!(second, first);
    age_the_run(&app, visual, tab, std::time::Duration::from_secs(5));
    advance_running(visual, std::time::Duration::from_secs(1));
    click_debug_button(visual, "running-cancel");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().query.status().clone()), crate::query::QueryStatus::Cancelled);
    assert!(operation_id_of(&app, visual, tab).is_none());
    settle(visual);
    assert_no_running_layer(visual);
    assert_eq!(running_tickers(&app, visual), 0);
    // Never let go: a read that goes on would reach the mock's missing Arrow export. The thread ends with the process.
    std::mem::forget(hold);
}

#[gpui::test]
fn a_redis_console_run_is_cancelled_from_its_layer_and_replaced_by_a_new_run(cx: &mut TestAppContext) {
    let (app, visual) = redis_scenario_app(cx);
    let console = app.update(visual, |this, cx| {
        let tab = this.workspace.open_query_tab_with_metadata(
            "Redis",
            TabMetadata {
                connection_id: crate::ui_fixture::REDIS_ID.into(),
                query_mode: Some(QueryMode::RedisCommand),
                ..Default::default()
            },
        );
        this.activate_tab_ui(tab, cx);
        tab
    });
    settle(visual);
    let session = attach_mock_driver(
        &app,
        visual,
        crate::ui_fixture::REDIS_ID,
        ConnectionKind::Redis.driver_id(),
        &["navigator", "query.redis_key", "query.redis_command", "operation.cancel", "query.arrow_c_data"],
    );
    let hold = SessionHold::new(session);
    app.update(visual, |this, cx| {
        this.workspace.tab_mut(console).unwrap().sql = "KEYS *".into();
        this.run_active_tab_query(cx);
    });
    settle(visual);
    let first = running_run_of(&app, visual, console).expect("the command runs");
    age_the_run(&app, visual, console, std::time::Duration::from_secs(3));
    advance_running(visual, std::time::Duration::from_secs(1));
    assert!(visual.debug_bounds("running-overlay").is_some());

    // Run again (Cmd+Enter): the command is sent anew and the first is cancelled.
    app.update(visual, |this, cx| this.run_active_tab_query(cx));
    settle(visual);
    let second = running_run_of(&app, visual, console).expect("the command runs again");
    assert_ne!(second, first);
    age_the_run(&app, visual, console, std::time::Duration::from_secs(3));
    advance_running(visual, std::time::Duration::from_secs(1));
    click_debug_button(visual, "running-cancel");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.runtime(console).unwrap().query.status().clone()), crate::query::QueryStatus::Cancelled);
    assert!(operation_id_of(&app, visual, console).is_none());
    // Never let go: a read that goes on would reach the mock's missing Arrow export. The thread ends with the process.
    std::mem::forget(hold);
}

// --- what a running query costs the results view ---------------------------------------------------------------

/// Frames of the spinner and ticks of the time while a run is live must redraw the layer only: not the tab's results
/// view and not its grid.
#[gpui::test]
fn the_running_layer_redraws_itself_and_not_the_results_or_the_grid(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "populated");
    visual.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(800.0)));
    settle(visual);
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    let results = || results::surface::RENDERS.with(|renders| renders.borrow().get(&tab).copied().unwrap_or(0));
    let grid = || results::surface::GRID_RENDERS.with(|renders| renders.borrow().get(&tab).copied().unwrap_or(0));

    // Control: the same frames with nothing running draw nothing.
    visual.run_until_parked();
    let idle = (results(), grid());
    for _ in 0..20 {
        visual.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
    }
    eprintln!("idle: results {} grid {}", results() - idle.0, grid() - idle.1);

    app.update(visual, |this, cx| {
        let run = this.workspace.runtime_mut(tab).unwrap().query.begin().expect("a run begins");
        this.query_tasks.registry.register(tab, run);
        let started = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(12)).unwrap();
        this.query_tasks.started_at.insert(tab, (run, started));
        this.notify_tab(tab, cx);
    });
    settle(visual);
    assert!(visual.debug_bounds("running-overlay").is_some(), "the layer is up");
    visual.run_until_parked();
    let panes = || panes_ui::PANE_RENDERS.with(|renders| renders.borrow().values().sum::<u64>());

    // Control: no animation (reduced motion), same frames.
    visual.cx.update(|cx| cx.set_reduce_motion(true));
    visual.run_until_parked();
    let calm = (results(), grid(), panes());
    for _ in 0..20 {
        visual.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
    }
    eprintln!("reduced motion: results {} grid {} panes {}", results() - calm.0, grid() - calm.1, panes() - calm.2);
    visual.cx.update(|cx| cx.set_reduce_motion(false));
    visual.run_until_parked();
    let (results_before, grid_before, panes_before) = (results(), grid(), panes());

    // Sixty frames of the animation and three ticks of the clock.
    for frame in 0..60 {
        visual.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
        if frame % 20 == 19 {
            visual.cx.executor().advance_clock(std::time::Duration::from_secs(1));
            visual.run_until_parked();
        }
    }
    let (results_after, grid_after) = (results(), grid());
    eprintln!(
        "results view renders: {}; grid renders: {}; pane renders: {} (60 frames, 3 ticks)",
        results_after - results_before,
        grid_after - grid_before,
        panes() - panes_before
    );
    assert!(visual.debug_bounds("running-overlay").is_some(), "the layer is still up");
    assert_eq!((results_after - results_before, grid_after - grid_before), (0, 0), "the results view and the grid are not drawn again");
}
