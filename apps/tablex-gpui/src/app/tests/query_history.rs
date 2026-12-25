// Real-interaction proofs for the Query History: the tab and its entry points, search and filters, the
// preview, every action, Clear with its confirmation, MCP calls from the audit log, the retention and the
// recording of runs (failures with their error), and the per-tab strip (click inserts, double click runs).
// What the storage does (migration, search, paging) is covered in `engine-storage`; the merge of the two
// sources and the date ranges in `history/model.rs`.
//
// The history table is shared by every test of the process (one temporary data dir), so each test files its
// rows under a statement tag of its own and narrows the tab to it with the search box.

use engine_storage::history::{self as store_history, Record};

fn history_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    cx.dispatcher.allow_parking();
    cx.update(|cx| {
        gpui_component::init(cx);
        theme::init(cx);
        actions::bind_keys(cx);
        cx.set_reduce_motion(true);
    });
    let (root, visual) = cx.add_window_view(|window, cx| {
        let app = cx.new(AppRoot::new_isolated);
        gpui_component::Root::new(app, window, cx)
    });
    let app = visual.cx.read(|cx| root.read(cx).view().clone().downcast::<AppRoot>().unwrap());
    visual.simulate_resize(gpui::size(gpui::px(1300.0), gpui::px(900.0)));
    visual.update(|window, _| window.activate_window());
    settle(visual);
    (app, visual)
}

/// Runs the scheduler until `ready`, moving the test clock on so that the search box's wait and the like end.
fn wait_for(visual: &mut gpui::VisualTestContext, what: &str, mut ready: impl FnMut(&mut gpui::VisualTestContext) -> bool) {
    let start = std::time::Instant::now();
    loop {
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
        if ready(visual) {
            return;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "timed out waiting for {what}");
        visual.cx.executor().advance_clock(std::time::Duration::from_millis(60));
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn tag() -> String {
    format!("tag{}", uuid::Uuid::new_v4().to_simple())
}

fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

/// One run to file: `minutes_ago` before now.
struct Seed {
    connection: String,
    database: &'static str,
    sql: String,
    minutes_ago: f64,
    error: Option<&'static str>,
    duration_ms: Option<i64>,
    rows: i64,
    /// The connection's name as the run kept it.
    conn_name: Option<String>,
}

fn seed(connection: &str, sql: String, minutes_ago: f64) -> Seed {
    Seed { connection: connection.into(), database: "app", sql, minutes_ago, error: None, duration_ms: Some(12), rows: 3, conn_name: None }
}

fn file(seeds: Vec<Seed>) {
    let conn = engine_storage::app_db::open(&engine_storage::app_db::default_path()).unwrap();
    for seed in seeds {
        store_history::record_in(
            &conn,
            &Record {
                conn_uuid: &seed.connection,
                database: seed.database,
                collection: "",
                filter: &seed.sql,
                project: "",
                sort: "",
                skip: 0,
                limit: 200,
                max_time_ms: 0,
                result_count: seed.rows,
                error: seed.error,
                unconfirmed: false,
                duration_ms: seed.duration_ms,
                kind: store_history::classify_sql(&seed.sql),
                conn_name: seed.conn_name.as_deref(),
            },
            now_secs() - seed.minutes_ago * 60.0,
        )
        .unwrap();
    }
}

fn stored(tag: &str) -> usize {
    store_history::count(&store_history::HistoryFilter { text: tag.into(), ..Default::default() }).unwrap() as usize
}

fn history_view(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> gpui::Entity<history::HistoryView> {
    app.read_with(visual, |this, _| this.history.view.clone().expect("the History tab is open"))
}

fn open_history(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_query_history(None, window, cx)));
    settle(visual);
}

fn statements(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<String> {
    let view = history_view(app, visual);
    view.read_with(visual, |view, cx| view.statements(cx))
}

fn wait_rows(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, label: &'static str, ready: impl Fn(&[String]) -> bool) {
    let view = history_view(app, visual);
    // `settled`: no read is on its way (a stale page must not pass for the answer).
    wait_for(visual, label, |visual| view.read_with(visual, |view, cx| view.settled() && ready(&view.statements(cx))));
    settle(visual);
}

/// Clicks the box, replaces what it holds with `text`.
fn type_in_box(visual: &mut gpui::VisualTestContext, selector: &'static str, text: &str) {
    click_debug_button(visual, selector);
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input(text);
}

/// Types `text` in the search box and waits for the rows that are asked for.
fn search_for(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, text: &str, rows: usize) {
    type_in_box(visual, "history-search", text);
    wait_rows(app, visual, "the search", |found| found.len() == rows);
}

/// Opens the tab on exactly the rows `tag` has.
fn open_on(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tag: &str, rows: usize) {
    open_history(app, visual);
    search_for(app, visual, tag, rows);
}

fn click_row(visual: &mut gpui::VisualTestContext, index: usize) {
    let selector: &'static str = Box::leak(format!("history-row-{index}").into_boxed_str());
    let bounds = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn"));
    visual.simulate_click(bounds.center(), Default::default());
    settle(visual);
}

fn selected_sql(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<String> {
    let view = history_view(app, visual);
    view.read_with(visual, |view, _| view.selected_row().map(|row| row.row.statement().to_owned()))
}

fn active_kind_of(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> Option<TabKind> {
    app.read_with(visual, |this, _| this.workspace.active_tab().map(|tab| tab.kind))
}

fn dialog_open(visual: &mut gpui::VisualTestContext) -> bool {
    visual.debug_bounds("dialog-layer").is_some()
}

/// A saved connection the tab can name (never opened).
fn add_connection(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, name: &str) -> String {
    let id = uuid::Uuid::new_v4();
    let name = name.to_owned();
    app.update(visual, |this, cx| {
        this.saved_connections.push(SavedConnection {
            id,
            name,
            uri: "sqlite:///tmp/none.db".into(),
            kind: ConnectionKind::Sqlite,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        });
        cx.notify();
    });
    id.to_string()
}

// ---- the tab -----------------------------------------------------------------------------------------

#[gpui::test]
fn history_the_tab_opens_from_the_palette_the_view_menu_and_the_strip_and_is_one_tab(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    // The palette command.
    visual.update(|window, cx| {
        app.update(cx, |this, cx| command_palette::StaticAction::QueryHistory.run(this, window, cx));
    });
    settle(visual);
    assert_eq!(active_kind_of(&app, visual), Some(TabKind::History));
    assert!(visual.debug_bounds("history-view").is_some(), "the tab is drawn");
    // The View menu's action (the keyboard focus is in the tab, where the shell's handler finds it)
    // shows the same tab, it does not make a second one.
    click_debug_button(visual, "history-search");
    visual.dispatch_action(OpenQueryHistory);
    settle(visual);
    assert_eq!(active_kind_of(&app, visual), Some(TabKind::History));
    let tabs = app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::History).count());
    assert_eq!(tabs, 1);
    // Closing the tab lets go of its rows.
    app.update(visual, |this, cx| {
        let id = this.workspace.active_tab().unwrap().id;
        this.close_tab(id, cx);
    });
    assert!(app.read_with(visual, |this, _| this.history.view.is_none()));
}

#[gpui::test]
fn history_the_strip_has_show_all_which_opens_the_manager_on_the_tabs_connection(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    file(vec![
        seed(&connection, format!("SELECT '{tag}' FROM orders"), 5.0),
        seed("another-connection", format!("SELECT '{tag}' FROM other"), 6.0),
    ]);
    let tab = strip_tab(&app, visual, &connection, "orders");
    app.update(visual, |this, cx| this.toggle_history(tab, cx));
    settle(visual);
    click_debug_button(visual, "history-show-all");
    wait_rows(&app, visual, "the manager's rows", |_| true);
    assert_eq!(active_kind_of(&app, visual), Some(TabKind::History));
    let view = history_view(&app, visual);
    let scoped = view.read_with(visual, |view, _| view.query().scopes.iter().map(|scope| scope.conn_uuid.clone()).collect::<Vec<_>>());
    assert_eq!(scoped, [connection], "narrowed to the connection of the tab");
}

// ---- search and filters ------------------------------------------------------------------------------

#[gpui::test]
fn history_search_narrows_the_rows_and_the_kinds_and_sources_filter_them(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    file(vec![
        seed("c1", format!("SELECT '{tag}' FROM users"), 1.0),
        seed("c1", format!("UPDATE users SET a = '{tag}'"), 2.0),
        seed("c1", format!("DROP TABLE x_{tag}"), 3.0),
        Seed { error: Some("no such table: nope"), ..seed("c1", format!("SELECT '{tag}' FROM nope"), 4.0) },
    ]);
    open_on(&app, visual, &tag, 4);
    // Newest first.
    assert!(statements(&app, visual)[0].starts_with("SELECT") && statements(&app, visual)[0].ends_with("FROM users"));
    for (kind, expected) in [("data", 1), ("schema", 1), ("read", 2), ("all", 4)] {
        let selector: &'static str = Box::leak(format!("history-kind-{kind}").into_boxed_str());
        click_debug_button(visual, selector);
        wait_rows(&app, visual, "the kind", |found| found.len() == expected);
    }
    click_debug_button(visual, "history-failed");
    wait_rows(&app, visual, "failed only", |found| found.len() == 1);
    click_debug_button(visual, "history-failed");
    wait_rows(&app, visual, "failed only off", |found| found.len() == 4);
    // The words of the search all have to be in the row.
    search_for(&app, visual, &format!("{tag} UPDATE"), 1);
}

#[gpui::test]
fn history_a_failed_run_shows_its_error_in_the_row_and_the_preview(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    file(vec![Seed {
        error: Some("no such table: nope\nsecond line"),
        duration_ms: Some(1500),
        ..seed("c1", format!("SELECT '{tag}' FROM nope"), 1.0)
    }]);
    open_on(&app, visual, &tag, 1);
    let view = history_view(&app, visual);
    let row = view.read_with(visual, |view, cx| view.row_views(cx)).remove(0);
    assert!(row.failed);
    assert_eq!(row.result, "no such table: nope", "the short error");
    assert_eq!(row.duration, "1.5 s");
    click_row(visual, 0);
    assert!(visual.debug_bounds("history-preview-error").is_some(), "the error is in the preview");
    // The same three controls for every source: Source, Kind (Reads, Data changes, Schema changes) and Failed only.
    for selector in ["history-source", "history-kinds", "history-status", "history-failed", "history-kind-read", "history-kind-data", "history-kind-schema"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector}");
    }
    click_debug_button(visual, "history-source-mcp");
    for selector in ["history-kind-read", "history-kind-data", "history-kind-schema", "history-failed"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector} for MCP calls too");
    }
    for gone in ["history-kind-redis", "history-kind-failed", "history-kind-succeeded", "history-kind-query", "history-source-sql"] {
        assert!(visual.debug_bounds(gone).is_none(), "{gone} is not a control any more");
    }
}

#[gpui::test]
fn history_load_more_reads_the_next_page_and_the_count_says_there_is_more(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    file((0..230).map(|i| seed("c1", format!("SELECT '{tag}' AS n{i}"), 1.0 + f64::from(i) / 100.0)).collect());
    open_on(&app, visual, &tag, 200);
    assert!(visual.debug_bounds("history-load-more").is_some(), "more than a page: the button is there");
    click_debug_button(visual, "history-load-more");
    wait_rows(&app, visual, "the second page", |found| found.len() == 230);
    assert!(visual.debug_bounds("history-load-more").is_none(), "nothing left to load");
    let all = statements(&app, visual);
    let unique: std::collections::HashSet<_> = all.iter().collect();
    assert_eq!(unique.len(), 230, "no row twice");
}

#[gpui::test]
fn history_a_search_with_no_match_says_so_and_an_empty_history_says_it_is_empty(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    open_history(&app, visual);
    let tag = tag();
    search_for(&app, visual, &tag, 0);
    let view = history_view(&app, visual);
    let text = visual.debug_bounds("history-empty").map(|_| true);
    assert_eq!(text, Some(true), "the empty state is drawn");
    assert_eq!(view.read_with(visual, |view, _| view.query().text.clone()), tag);
}

#[gpui::test]
fn history_the_time_range_takes_quick_ranges_and_checked_dates(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    file(vec![
        seed("c1", format!("SELECT '{tag}' AS recent"), 30.0),
        seed("c1", format!("SELECT '{tag}' AS old"), 60.0 * 24.0 * 10.0),
    ]);
    open_on(&app, visual, &tag, 2);
    click_debug_button(visual, "history-range");
    assert!(visual.debug_bounds("history-range-panel").is_some());
    click_debug_button(visual, "history-range-7d");
    wait_rows(&app, visual, "the last 7 days", |found| found.len() == 1);
    assert!(statements(&app, visual)[0].ends_with("recent"));
    // Typed dates: a start after the end is refused, with the reason, and nothing changes.
    click_debug_button(visual, "history-range");
    type_in_box(visual, "history-range-start", "2030-02-02");
    type_in_box(visual, "history-range-end", "2030-01-01");
    click_debug_button(visual, "history-range-apply");
    assert!(visual.debug_bounds("history-range-error").is_some(), "start after end");
    assert_eq!(statements(&app, visual).len(), 1);
    // A date that is not one is refused too.
    type_in_box(visual, "history-range-start", "yesterday");
    type_in_box(visual, "history-range-end", "");
    click_debug_button(visual, "history-range-apply");
    assert!(visual.debug_bounds("history-range-error").is_some());
    // A valid span that holds both rows; the quick ranges are not on any more.
    type_in_box(visual, "history-range-start", "2000-01-01");
    type_in_box(visual, "history-range-end", "2100-01-01");
    click_debug_button(visual, "history-range-apply");
    wait_rows(&app, visual, "the dates", |found| found.len() == 2);
    // Clear drops the range.
    click_debug_button(visual, "history-range");
    click_debug_button(visual, "history-range-clear");
    wait_rows(&app, visual, "all time", |found| found.len() == 2);
}

#[gpui::test]
fn history_the_scope_picker_narrows_by_connection_and_database_and_resets(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    // Names of their own: the shared history holds the connections of the other tests too.
    let (shop_name, other_name) = (format!("Shop-{tag}"), format!("Analytics-{tag}"));
    let (a, b) = (add_connection(&app, visual, &shop_name), add_connection(&app, visual, &other_name));
    file(vec![
        seed(&a, format!("SELECT '{tag}' AS a1"), 1.0),
        Seed { database: "reports", ..seed(&a, format!("SELECT '{tag}' AS a2"), 2.0) },
        seed(&b, format!("SELECT '{tag}' AS b1"), 3.0),
    ]);
    open_on(&app, visual, &tag, 3);
    click_debug_button(visual, "history-scope");
    assert!(visual.debug_bounds("history-scope-panel").is_some());
    // The search box of the panel narrows the choices to these two connections.
    type_in_box(visual, "history-scope-search", &tag);
    // The options are named after the saved connections.
    let view = history_view(&app, visual);
    let names: Vec<String> = view.read_with(visual, |view, _| view.scope_names());
    assert!(names.contains(&shop_name) && names.contains(&other_name), "{names:?}");
    // The choices are listed in the order of the ids, and other tests add connections at the same time:
    // where Shop is in the list is asked again before each click.
    let position = |view: &gpui::Entity<history::HistoryView>, visual: &gpui::VisualTestContext| {
        view.read_with(visual, |view, _| view.scope_names().iter().position(|name| *name == shop_name).unwrap())
    };
    // Tick Shop: its two runs.
    let shop = position(&view, visual);
    let selector: &'static str = Box::leak(format!("history-scope-connection-{shop}").into_boxed_str());
    click_debug_button(visual, selector);
    wait_rows(&app, visual, "Shop", |found| found.len() == 2);
    // Narrow to one of its databases.
    let shop = position(&view, visual);
    let database: &'static str = Box::leak(format!("history-scope-database-{shop}-1").into_boxed_str());
    click_debug_button(visual, database);
    let scopes = view.read_with(visual, |view, _| view.query().scopes.clone());
    assert_eq!(scopes.len(), 1, "{scopes:?}");
    assert_eq!(scopes[0].databases, ["reports"], "{scopes:?}");
    wait_rows(&app, visual, "Shop / one database", |found| found.len() == 1);
    // Reset.
    click_debug_button(visual, "history-scope-reset");
    wait_rows(&app, visual, "everything again", |found| found.len() == 3);
    // Current: the connection of the tab the user came from.
    view.update(visual, |view, cx| {
        view.set_context(Some(b.clone()), view_names(), None);
        cx.notify();
    });
    settle(visual);
    click_debug_button(visual, "history-scope-current");
    wait_rows(&app, visual, "Current", |found| found.len() == 1);
}

#[gpui::test]
fn history_a_deleted_connection_is_named_marked_after_the_live_ones_and_still_filterable(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    let live_name = format!("Live-{tag}");
    let live = add_connection(&app, visual, &live_name);
    // Two deleted connections of one name, and one whose runs kept no name (an older release's).
    let short = &tag[3..15];
    let (gone_a, gone_b, gone_c) = (format!("a1b2c3d4-{short}"), format!("e5f6a7b8-{short}"), format!("c0ffee00-{short}"));
    let billing = format!("Billing-{tag}");
    file(vec![
        seed(&live, format!("SELECT '{tag}' AS live"), 1.0),
        Seed { conn_name: Some(billing.clone()), ..seed(&gone_a, format!("SELECT '{tag}' AS gone_a"), 2.0) },
        Seed { conn_name: Some(billing.clone()), ..seed(&gone_b, format!("SELECT '{tag}' AS gone_b"), 3.0) },
        seed(&gone_c, format!("SELECT '{tag}' AS gone_c"), 4.0),
    ]);
    open_on(&app, visual, &tag, 4);
    let view = history_view(&app, visual);
    // The rows say which connection it was; nothing reads "Unknown".
    let places: Vec<String> = view.read_with(visual, |view, cx| view.row_views(cx)).into_iter().map(|row| row.place.to_string()).collect();
    assert_eq!(places[0], format!("{live_name} \u{b7} app"));
    assert_eq!(places[1], format!("{billing} (deleted) \u{b7} app"));
    assert_eq!(places[3], "Deleted connection (c0ffee00) \u{b7} app");
    assert!(places.iter().all(|place| !place.contains("Unknown")), "{places:?}");
    // The filter lists them after the saved ones, the two of one name apart by their ids.
    let names: Vec<String> = view.read_with(visual, |view, _| view.scope_names());
    let at = |name: &str| names.iter().position(|known| known == name).unwrap_or_else(|| panic!("{name} in {names:?}"));
    let (a_name, b_name, c_name) = (format!("{billing} (deleted \u{b7} a1b2c3d4)"), format!("{billing} (deleted \u{b7} e5f6a7b8)"), "Deleted connection (c0ffee00)".to_owned());
    let _ = (at(&a_name), at(&b_name), at(&c_name));
    let first_deleted = names.iter().position(|name| name.contains("(deleted") || name.starts_with("Deleted connection")).unwrap();
    assert!(at(&live_name) < first_deleted, "the saved connections come first: {names:?}");
    assert!(names.iter().all(|name| !name.contains("Unknown")), "{names:?}");
    // Clicking a deleted entry filters to its runs, and only its own (the other one of the same name stays out).
    click_debug_button(visual, "history-scope");
    // Other tests add connections at the same time: where the entry is in the list is asked again before each click.
    let click = |visual: &mut gpui::VisualTestContext, name: &str| {
        let index = view.read_with(visual, |view, _| view.scope_names().iter().position(|known| known == name)).unwrap_or_else(|| panic!("{name} in the list"));
        let selector: &'static str = Box::leak(format!("history-scope-connection-{index}").into_boxed_str());
        click_debug_button(visual, selector);
    };
    type_in_box(visual, "history-scope-search", "e5f6a7b8");
    click(visual, &b_name);
    wait_rows(&app, visual, "the second deleted connection", |found| found.len() == 1 && found[0].contains("gone_b"));
    let scopes = view.read_with(visual, |view, _| view.query().scopes.clone());
    assert_eq!(scopes.iter().map(|scope| scope.conn_uuid.as_str()).collect::<Vec<_>>(), [gone_b.as_str()]);
    click_debug_button(visual, "history-scope-reset");
    wait_rows(&app, visual, "everything again", |found| found.len() == 4);
    type_in_box(visual, "history-scope-search", "c0ffee00");
    click(visual, &c_name);
    wait_rows(&app, visual, "the connection with no name kept", |found| found.len() == 1 && found[0].contains("gone_c"));
}

// ---- the preview and the actions ---------------------------------------------------------------------

#[gpui::test]
fn history_selecting_a_row_shows_its_whole_statement_highlighted_with_its_fields(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    let long = format!("SELECT '{tag}',\n       name\n  FROM users\n WHERE id > 10");
    file(vec![seed(&connection, long.clone(), 1.0)]);
    open_on(&app, visual, &tag, 1);
    assert!(visual.debug_bounds("history-preview-sql").is_none(), "nothing selected: a hint");
    click_row(visual, 0);
    assert!(visual.debug_bounds("history-preview-sql").is_some());
    let view = history_view(&app, visual);
    assert_eq!(view.read_with(visual, |view, cx| view.preview_text(cx)), long, "the whole statement, not its first line");
    assert!(visual.debug_bounds("history-preview-fields").is_some());
    // The list shows its first line only.
    let line = view.read_with(visual, |view, cx| view.row_views(cx)).remove(0).line;
    assert_eq!(line, format!("SELECT '{tag}',"));
}

#[gpui::test]
fn history_copy_puts_the_statement_on_the_clipboard_and_there_is_no_insert_into_editor(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    let sql = format!("SELECT '{tag}' AS copied");
    file(vec![seed(&connection, sql.clone(), 1.0)]);
    open_on(&app, visual, &tag, 1);
    click_row(visual, 0);
    assert!(visual.debug_bounds("history-act-insert").is_none(), "no Insert into editor: Copy and paste where it is wanted");
    click_debug_button(visual, "history-act-copy");
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(sql.as_str()));
}

#[gpui::test]
fn history_open_in_new_tab_makes_a_query_tab_on_the_runs_connection_and_database(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    let sql = format!("SELECT '{tag}' AS opened");
    file(vec![seed(&connection, sql.clone(), 1.0)]);
    open_on(&app, visual, &tag, 1);
    click_row(visual, 0);
    let before = app.read_with(visual, |this, _| this.workspace.tabs().len());
    click_debug_button(visual, "history-act-open");
    settle(visual);
    app.read_with(visual, |this, _| {
        assert!(this.workspace.tabs().len() > before, "a tab was made");
        let tab = this.workspace.active_tab().unwrap();
        assert_eq!((tab.kind, tab.sql.as_str(), tab.connection_id.as_str(), tab.database.as_str()), (TabKind::Query, sql.as_str(), connection.as_str(), "app"));
    });
    // A row whose connection is gone says so instead of opening a tab nobody can use.
    let gone = tag_for("gone");
    file(vec![seed("deleted-connection", format!("SELECT '{gone}'"), 1.0)]);
    open_on_again(&app, visual, &gone, 1);
    click_row(visual, 0);
    let before = app.read_with(visual, |this, _| this.workspace.tabs().len());
    click_debug_button(visual, "history-act-open");
    app.read_with(visual, |this, _| {
        let tabs: Vec<_> = this.workspace.tabs().iter().map(|tab| (tab.kind, tab.title.clone(), tab.sql.clone())).collect();
        assert_eq!(this.workspace.tabs().len(), before, "{tabs:?}");
        assert_eq!(this.sidebar.notice.as_deref(), Some("The connection of this entry no longer exists."));
    });
}

fn view_names() -> std::collections::HashMap<String, String> {
    std::collections::HashMap::new()
}

fn tag_for(prefix: &str) -> String {
    format!("{prefix}{}", uuid::Uuid::new_v4().to_simple())
}

/// The tab is open again (shown from another tab): another search.
fn open_on_again(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tag: &str, rows: usize) {
    open_history(app, visual);
    search_for(app, visual, tag, rows);
}

#[gpui::test]
fn history_run_goes_at_once_for_a_read_and_asks_first_for_anything_else(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    file(vec![
        seed(&connection, format!("SELECT '{tag}' AS plain_read"), 1.0),
        seed(&connection, format!("DELETE FROM t WHERE tag = '{tag}'"), 2.0),
    ]);
    open_on(&app, visual, &tag, 2);
    let tabs = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| app.read_with(visual, |this, _| this.workspace.tabs().len());
    // The read: a new tab, and a run asked for in it (it fails at once: the connection is not open).
    click_row(visual, 0);
    let before = tabs(&app, visual);
    click_debug_button(visual, "history-act-run");
    settle(visual);
    assert_eq!(tabs(&app, visual), before + 1, "a tab for the run");
    assert!(visual.debug_bounds("history-run-body").is_none(), "a plain read does not ask");
    let ran = app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.sql.clone(), !matches!(this.workspace.runtime(tab.id).unwrap().query.status(), crate::query::QueryStatus::Idle))
    });
    assert_eq!(ran, (format!("SELECT '{tag}' AS plain_read"), true), "the run started");
    // (The connection is not open: whatever the app asks about it is dismissed.)
    visual.simulate_keystrokes("escape");
    settle(visual);
    // Back to the History tab: the write asks, and Cancel runs nothing.
    open_history(&app, visual);
    wait_rows(&app, visual, "the rows again", |found| found.len() == 2);
    click_row(visual, 1);
    assert_eq!(selected_sql(&app, visual), Some(format!("DELETE FROM t WHERE tag = '{tag}'")));
    let before = tabs(&app, visual);
    click_debug_button(visual, "history-act-run");
    settle(visual);
    assert!(visual.debug_bounds("history-run-body").is_some(), "the question is asked");
    assert!(visual.debug_bounds("history-run-sql").is_some(), "with the statement in front of the user");
    assert_eq!(tabs(&app, visual), before, "nothing ran yet");
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(tabs(&app, visual), before, "Cancel runs nothing");
    // Asked again, and answered yes.
    click_debug_button(visual, "history-act-run");
    settle(visual);
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(tabs(&app, visual), before + 1, "the confirmed statement runs in a tab");
}

#[gpui::test]
fn history_delete_asks_and_removes_the_row_from_the_list_and_the_store(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    file(vec![seed("c1", format!("SELECT '{tag}' AS keep"), 1.0), seed("c1", format!("SELECT '{tag}' AS drop_me"), 2.0)]);
    open_on(&app, visual, &tag, 2);
    click_row(visual, 1);
    click_debug_button(visual, "history-act-delete");
    settle(visual);
    assert!(visual.debug_bounds("history-delete-body").is_some(), "asked first");
    assert_eq!(stored(&tag), 2);
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(stored(&tag), 2, "Cancel keeps it");
    click_debug_button(visual, "history-act-delete");
    settle(visual);
    visual.simulate_keystrokes("enter");
    wait_rows(&app, visual, "the row is gone", |found| found.len() == 1);
    assert_eq!(stored(&tag), 1);
    assert!(statements(&app, visual)[0].ends_with("keep"));
    assert_eq!(selected_sql(&app, visual), None, "nothing is selected any more");
}

#[gpui::test]
fn history_the_context_menu_and_the_keys_offer_the_actions(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    let sql = format!("SELECT '{tag}' AS keyed");
    file(vec![seed(&connection, sql.clone(), 1.0)]);
    open_on(&app, visual, &tag, 1);
    // Right click opens the menu of the row: Open, Copy, Run, ... ; the keys pick the second.
    let row = visual.debug_bounds("history-row-0").expect("row");
    visual.simulate_event(gpui::MouseDownEvent {
        button: gpui::MouseButton::Right,
        position: row.center(),
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    settle(visual);
    for _ in 0..2 {
        visual.simulate_keystrokes("down");
    }
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(sql.as_str()), "Copy from the menu");
    // The keys, with the list focused: Cmd+C copies, Enter opens in a new tab, Delete asks.
    click_row(visual, 0);
    visual.cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new()));
    visual.simulate_keystrokes("secondary-c");
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(sql.as_str()));
    let before = app.read_with(visual, |this, _| this.workspace.tabs().len());
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().len()), before + 1, "Enter opens it in a new tab");
    open_history(&app, visual);
    click_row(visual, 0);
    visual.simulate_keystrokes("backspace");
    settle(visual);
    assert!(visual.debug_bounds("history-delete-body").is_some(), "Delete asks");
    visual.simulate_keystrokes("escape");
}

#[gpui::test]
fn history_view_details_lists_every_field_and_the_error(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    file(vec![Seed { error: Some("boom"), ..seed(&connection, format!("SELECT '{tag}' FROM nope"), 1.0) }]);
    open_on(&app, visual, &tag, 1);
    click_row(visual, 0);
    click_debug_button(visual, "history-act-details");
    settle(visual);
    assert!(visual.debug_bounds("history-details").is_some());
    assert!(visual.debug_bounds("history-details-request").is_some());
    assert!(visual.debug_bounds("history-details-error").is_some(), "a failed run's error");
    click_debug_button(visual, "history-details-close");
    settle(visual);
    assert!(visual.debug_bounds("history-details").is_none());
}

#[gpui::test]
fn history_analyze_with_ai_is_only_there_when_the_assistant_is_set_up(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    file(vec![seed(&connection, format!("SELECT '{tag}' AS ask"), 1.0)]);
    open_on(&app, visual, &tag, 1);
    click_row(visual, 0);
    assert!(visual.debug_bounds("history-act-analyze").is_none(), "no assistant set up: hidden");
    app.update(visual, |this, cx| {
        let mut profile = crate::settings::connection::ConnectionProfile::default();
        profile.overrides.set(engine_connect::profile::AGENT_ACCESS, crate::settings::connection::OverrideValue::Text("read".into()));
        this.connection_policy.set_profile(&connection, profile);
        this.assistant.set_key_state(crate::settings::AiProvider::Anthropic, assistant::KeyState::Set);
        this.assistant_sync(cx);
        cx.notify();
    });
    settle(visual);
    open_history(&app, visual);
    click_row(visual, 0);
    assert!(visual.debug_bounds("history-act-analyze").is_some(), "set up: offered");
    click_debug_button(visual, "history-act-analyze");
    settle(visual);
    assert!(app.read_with(visual, |this, _| this.assistant.dock.open), "the assistant opens with the entry");
}

/// Files a write whose answer never came, as the app's own recording does.
fn file_unconfirmed(connection: &str, statement: &str) {
    let run = history::Recorded {
        connection: connection.into(),
        database: "app".into(),
        collection: String::new(),
        statement: statement.into(),
        limit: 200,
        rows: 0,
        duration_ms: Some(31),
        error: Some("driver rejected the request: query.commit_unknown: the answer never came".into()),
        kind: store_history::classify_sql(statement),
    };
    crate::app::history::write_history(&run, None).unwrap();
}

#[gpui::test]
fn history_not_confirmed_is_a_filter_of_its_own_and_not_one_of_the_failed(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    file(vec![seed("c1", format!("SELECT '{tag}' AS fine"), 2.0), Seed { error: Some("boom"), ..seed("c1", format!("SELECT '{tag}' FROM nope"), 1.0) }]);
    file_unconfirmed("c1", &format!("UPDATE t SET a = '{tag}'"));
    open_on(&app, visual, &tag, 3);
    click_debug_button(visual, "history-unconfirmed");
    wait_rows(&app, visual, "not confirmed only", |found| found.len() == 1 && found[0].starts_with("UPDATE"));
    // One status at a time.
    click_debug_button(visual, "history-failed");
    wait_rows(&app, visual, "failed only", |found| found.len() == 1 && found[0].ends_with("FROM nope"));
    click_debug_button(visual, "history-failed");
    wait_rows(&app, visual, "all", |found| found.len() == 3);
}

#[gpui::test]
fn history_analyze_passes_the_error_of_a_run_with_no_answer(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    file_unconfirmed(&connection, &format!("UPDATE t SET a = '{tag}'"));
    app.update(visual, |this, cx| {
        let mut profile = crate::settings::connection::ConnectionProfile::default();
        profile.overrides.set(engine_connect::profile::AGENT_ACCESS, crate::settings::connection::OverrideValue::Text("read".into()));
        this.connection_policy.set_profile(&connection, profile);
        this.assistant.set_key_state(crate::settings::AiProvider::Anthropic, assistant::KeyState::Set);
        this.assistant_sync(cx);
        cx.notify();
    });
    settle(visual);
    open_on(&app, visual, &tag, 1);
    click_row(visual, 0);
    click_debug_button(visual, "history-act-analyze");
    settle(visual);
    // What was asked: the chat's message, or the text held in its box when it could not be sent.
    let asked = app.read_with(visual, |this, cx| {
        let sent = this.assistant.chat().map(|chat| format!("{:?}", chat.read(cx).items())).unwrap_or_default();
        let held = this.assistant.dock.panel.as_ref().map(|panel| panel.read(cx).composer().read(cx).value().to_string()).unwrap_or_default();
        format!("{sent}{held}")
    });
    assert!(asked.contains("the answer never came"), "{asked}");
}

// ---- Clear ---------------------------------------------------------------------------------------------

#[gpui::test]
fn history_clear_states_how_many_entries_the_filter_shows_and_deletes_only_those(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    file(vec![
        seed("c1", format!("SELECT '{tag}' AS q1"), 1.0),
        seed("c1", format!("SELECT '{tag}' AS q2"), 2.0),
        seed("c1", format!("UPDATE t SET a = '{tag}'"), 3.0),
    ]);
    open_on(&app, visual, &tag, 3);
    // Filter to the queries: Clear counts those two only.
    click_debug_button(visual, "history-kind-read");
    wait_rows(&app, visual, "the queries", |found| found.len() == 2);
    click_debug_button(visual, "history-clear");
    wait_for(visual, "the confirmation", |visual| visual.debug_bounds("history-clear-body").is_some());
    assert!(dialog_open(visual));
    let asked = history_view(&app, visual).read_with(visual, |view, _| view.clear_asked());
    assert_eq!(asked, Some(2), "the question states the count of the filter, not of the whole history");
    // Cancel: nothing goes.
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(stored(&tag), 3);
    // Yes: those two go, the update stays.
    click_debug_button(visual, "history-clear");
    wait_for(visual, "the confirmation", |visual| visual.debug_bounds("history-clear-body").is_some());
    visual.simulate_keystrokes("enter");
    wait_for(visual, "the clear", |_| stored(&tag) == 1);
    wait_rows(&app, visual, "the list follows", |found| found.is_empty());
}

#[gpui::test]
fn history_clear_is_not_offered_for_mcp_calls_which_are_read_only(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    open_history(&app, visual);
    click_debug_button(visual, "history-source-mcp");
    settle(visual);
    click_debug_button(visual, "history-clear");
    settle(visual);
    assert!(!dialog_open(visual), "a disabled Clear opens nothing");
}

// ---- MCP calls -----------------------------------------------------------------------------------------

fn audit_line(time: &str, front_end: &str, tool: &str, connection: &str, statement: &str, outcome: &str) -> String {
    serde_json::json!({
        "time": time,
        "front_end": front_end,
        "connection_id": connection,
        "tool": tool,
        "statement": statement,
        "outcome": outcome,
        "rows": 2,
        "duration_ms": 7,
    })
    .to_string()
}

#[gpui::test]
fn history_mcp_calls_come_from_the_audit_log_filter_by_tool_and_are_never_written(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let dir = std::env::temp_dir().join(format!("tablex-history-audit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let audit = dir.join("audit.jsonl");
    let now = chrono::Utc::now();
    let stamp = |minutes: i64| (now - chrono::Duration::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let tag = tag();
    let content = [
        audit_line(&stamp(3), "mcp", "execute_query", "c1", &format!("SELECT '{tag}' FROM a"), "ok"),
        audit_line(&stamp(2), "mcp", "list_tables", "c1", &format!("-- {tag} tables"), "ok"),
        audit_line(&stamp(1), "mcp", "execute_query", "c1", &format!("DELETE FROM b -- {tag}"), "agent.write_refused"),
        // The app's own assistant writes to the same file: not an MCP call.
        audit_line(&stamp(1), "assistant", "execute_query", "c1", &format!("SELECT '{tag}' FROM assistant"), "ok"),
    ]
    .join("\n")
        + "\n";
    std::fs::write(&audit, &content).unwrap();
    app.update(visual, |this, _| this.history.audit_path = Some(audit.clone()));
    file(vec![seed("c1", format!("SELECT '{tag}' FROM sql_side"), 1.0)]);
    open_history(&app, visual);
    // Only MCP calls.
    click_debug_button(visual, "history-source-mcp");
    search_for(&app, visual, &tag, 3);
    let tools = history_view(&app, visual).read_with(visual, |view, cx| view.row_views(cx).iter().map(|row| row.line.to_string()).collect::<Vec<_>>());
    assert!(tools.iter().any(|line| line.starts_with("list_tables")) && tools.iter().filter(|line| line.starts_with("execute_query")).count() == 2, "{tools:?}");
    // The failed one says how it ended; Failed only filters.
    click_debug_button(visual, "history-failed");
    wait_rows(&app, visual, "the failed call", |found| found.len() == 1);
    let result = history_view(&app, visual).read_with(visual, |view, cx| view.row_views(cx)[0].result.to_string());
    assert_eq!(result, "Write refused", "a short label, the code is in the details");
    click_debug_button(visual, "history-failed");
    wait_rows(&app, visual, "all three", |found| found.len() == 3);
    // The tool select offers the tools of the log.
    click_debug_button(visual, "history-tool");
    visual.simulate_keystrokes("down enter");
    wait_rows(&app, visual, "one tool", |found| found.len() == 2);
    let tool = history_view(&app, visual).read_with(visual, |view, _| view.query().tool.clone());
    assert_eq!(tool.as_deref(), Some("execute_query"), "the first tool of the log, in order");
    // The detail of a call: its request and the summary of its response.
    click_row(visual, 0);
    click_debug_button(visual, "history-act-details");
    settle(visual);
    assert!(visual.debug_bounds("history-details-request").is_some());
    assert!(visual.debug_bounds("history-details-legacy").is_some(), "the response is a summary only");
    click_debug_button(visual, "history-details-close");
    // All: both sources, merged.
    click_debug_button(visual, "history-source-all");
    wait_rows(&app, visual, "all sources", |found| !found.is_empty());
    assert_eq!(std::fs::read_to_string(&audit).unwrap(), content, "the audit log was not touched");
    std::fs::remove_dir_all(dir).unwrap();
}

// ---- recording -----------------------------------------------------------------------------------------

#[gpui::test]
fn history_a_run_is_recorded_unless_settings_say_not_and_a_failure_keeps_its_error_clipped(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let run = |sql: &str, error: Option<String>| history::Recorded {
        connection: "c1".into(),
        database: "app".into(),
        collection: String::new(),
        statement: sql.into(),
        limit: 200,
        rows: 0,
        duration_ms: Some(9),
        error,
        kind: store_history::classify_sql(sql),
    };
    let long = "x".repeat(900);
    app.update(visual, |this, cx| {
        this.record_history(run("SELECT 1", None), cx);
        this.record_history(run("SELECT * FROM nope", Some(crate::app::history::clip_error(&long))), cx);
        assert_eq!(this.recorded_history.len(), 2);
        let failed = &this.recorded_history[1];
        assert_eq!(failed.error.as_deref().map(|e| e.chars().count()), Some(500), "the error is clipped to 500 characters");
        assert_eq!(failed.duration_ms, Some(9));
        // Off: nothing new.
        let mut next = (**this.settings()).clone();
        next.query.history_record = false;
        this.apply_settings(next, None, cx);
        this.record_history(run("SELECT 2", None), cx);
        assert_eq!(this.recorded_history.len(), 2, "recording is off");
    });
}

#[gpui::test]
fn history_the_real_writer_files_a_run_with_its_error_and_duration(cx: &mut TestAppContext) {
    let (_app, _visual) = history_app(cx);
    let tag = tag();
    let run = history::Recorded {
        connection: "c1".into(),
        database: "app".into(),
        collection: String::new(),
        statement: format!("UPDATE t SET a = '{tag}'"),
        limit: 200,
        rows: 0,
        duration_ms: Some(31),
        error: Some("deadlock detected".into()),
        kind: store_history::classify_sql("UPDATE t"),
    };
    crate::app::history::write_history(&run, Some("Orders DB")).unwrap();
    let found = store_history::search(&store_history::HistoryFilter { text: tag, ..Default::default() }, None, 10).unwrap();
    assert_eq!(found.len(), 1);
    assert!(found[0].failed());
    assert_eq!((found[0].error.as_deref(), found[0].duration_ms, found[0].kind.as_deref()), (Some("deadlock detected"), Some(31), Some("data_change")));
    assert_eq!(found[0].conn_name.as_deref(), Some("Orders DB"), "the run keeps the connection's name");
}

/// A write whose answer never came has a status of its own: not one of the failed runs, nor one that worked.
#[gpui::test]
fn history_a_run_with_no_answer_is_not_filed_as_failed(cx: &mut TestAppContext) {
    let (_app, _visual) = history_app(cx);
    let tag = tag();
    let said = "driver rejected the request: query.commit_unknown: the answer never came";
    let run = history::Recorded {
        connection: "c1".into(),
        database: "app".into(),
        collection: String::new(),
        statement: format!("UPDATE t SET a = '{tag}'"),
        limit: 200,
        rows: 0,
        duration_ms: Some(31),
        error: Some(said.into()),
        kind: store_history::classify_sql("UPDATE t"),
    };
    crate::app::history::write_history(&run, None).unwrap();
    let search = |status| store_history::search(&store_history::HistoryFilter { text: tag.clone(), status, ..Default::default() }, None, 10).unwrap();
    assert!(search(store_history::StatusFilter::Failed).is_empty() && search(store_history::StatusFilter::Ok).is_empty());
    let found = search(store_history::StatusFilter::Any);
    assert!(found[0].unconfirmed() && !found[0].failed(), "{found:?}");
}

#[gpui::test]
fn history_the_retention_deletes_runs_older_than_the_days_and_keeps_the_rest(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let tag = tag();
    file(vec![
        seed("c1", format!("SELECT '{tag}' AS fresh"), 60.0),
        seed("c1", format!("SELECT '{tag}' AS month_old"), 60.0 * 24.0 * 40.0),
        seed("c1", format!("SELECT '{tag}' AS year_old"), 60.0 * 24.0 * 400.0),
    ]);
    assert_eq!(stored(&tag), 3);
    // 0 = for ever.
    app.update(visual, |this, cx| {
        let mut next = (**this.settings()).clone();
        next.query.history_keep_days = 0;
        this.apply_settings(next, None, cx);
        this.prune_history_in_background(cx);
    });
    settle(visual);
    std::thread::sleep(std::time::Duration::from_millis(200));
    visual.run_until_parked();
    assert_eq!(stored(&tag), 3, "0 keeps everything");
    // 90 days: the year-old one goes.
    app.update(visual, |this, cx| {
        let mut next = (**this.settings()).clone();
        next.query.history_keep_days = 90;
        this.apply_settings(next, None, cx);
        this.prune_history_in_background(cx);
    });
    wait_for(visual, "the prune", |_| stored(&tag) == 2);
    // 30 days: the month-old one goes too.
    app.update(visual, |this, cx| {
        let mut next = (**this.settings()).clone();
        next.query.history_keep_days = 30;
        this.apply_settings(next, None, cx);
        this.prune_history_in_background(cx);
    });
    wait_for(visual, "the prune", |_| stored(&tag) == 1);
}

#[gpui::test]
fn history_the_history_settings_are_on_the_settings_page_with_their_defaults(cx: &mut TestAppContext) {
    let defaults = Settings::default();
    assert!(defaults.query.history_record);
    assert_eq!(defaults.query.history_keep_days, 90);
    for id in ["query.history_record", "query.history_keep_days"] {
        let descriptor = crate::settings::registry::find(id).unwrap_or_else(|| panic!("{id}"));
        assert_eq!(descriptor.section, crate::settings::registry::Section::Query);
    }
    let _ = cx;
}

// ---- the strip under a table's results ------------------------------------------------------------------

/// A table tab on `connection` with a strip over the runs of `collection`.
fn strip_tab(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, connection: &str, collection: &str) -> u64 {
    let (connection, collection) = (connection.to_owned(), collection.to_owned());
    let tab = app.update(visual, |this, cx| {
        let id = this.workspace.open_query_tab_with_metadata(
            "Query",
            TabMetadata { connection_id: connection, database: "app".into(), collection, ..Default::default() },
        );
        cx.notify();
        id
    });
    settle(visual);
    tab
}

fn file_for_table(connection: &str, collection: &str, sql: &str, minutes_ago: f64) {
    let conn = engine_storage::app_db::open(&engine_storage::app_db::default_path()).unwrap();
    store_history::record_in(
        &conn,
        &Record {
            conn_uuid: connection,
            database: "app",
            collection,
            filter: sql,
            project: "",
            sort: "",
            skip: 0,
            limit: 200,
            max_time_ms: 0,
            result_count: 1,
            error: None,
            unconfirmed: false,
            duration_ms: Some(3),
            kind: store_history::classify_sql(sql),
            conn_name: None,
        },
        now_secs() - minutes_ago * 60.0,
    )
    .unwrap();
}

#[gpui::test]
fn history_a_click_on_a_strip_entry_inserts_it_and_a_double_click_or_enter_runs_it(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let collection = format!("t_{}", uuid::Uuid::new_v4().to_simple());
    let (first, second) = (format!("SELECT 'one' FROM {collection}"), format!("SELECT 'two' FROM {collection}"));
    file_for_table(&connection, &collection, &first, 2.0);
    file_for_table(&connection, &collection, &second, 1.0);
    let tab = strip_tab(&app, visual, &connection, &collection);
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            let editor = this.editor_for_tab(tab, window, cx);
            editor.update(cx, |editor, cx| editor.set_value("-- mine\n", window, cx));
        })
    });
    app.update(visual, |this, cx| this.toggle_history(tab, cx));
    settle(visual);
    let ids: Vec<i64> = app.read_with(visual, |this, _| this.view(tab).history.entries.iter().map(|entry| entry.id).collect());
    assert_eq!(ids.len(), 2);
    let status = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| !matches!(this.workspace.runtime(tab).unwrap().query.status(), crate::query::QueryStatus::Idle))
    };
    // One click: the statement is in the editor, below what was there, and nothing ran.
    let selector: &'static str = Box::leak(format!("history-entry-{}", ids[1]).into_boxed_str());
    click_debug_button(visual, selector);
    settle(visual);
    let text = app.read_with(visual, |this, _| this.workspace.tab(tab).unwrap().sql.clone());
    assert!(text.contains("-- mine") && text.contains(&first), "inserted into the editor, what was there is kept: {text:?}");
    assert!(!status(&app, visual), "a click does not run it");
    // Double click: it runs.
    let bounds = visual.debug_bounds(Box::leak(format!("history-entry-{}", ids[0]).into_boxed_str())).unwrap();
    for click_count in [1, 2] {
        visual.simulate_event(gpui::MouseDownEvent {
            button: gpui::MouseButton::Left,
            position: bounds.center(),
            modifiers: Default::default(),
            click_count,
            first_mouse: false,
        });
        visual.simulate_event(gpui::MouseUpEvent {
            button: gpui::MouseButton::Left,
            position: bounds.center(),
            modifiers: Default::default(),
            click_count,
        });
    }
    settle(visual);
    assert!(status(&app, visual), "a double click runs it");
}

#[gpui::test]
fn history_enter_on_the_selected_strip_entry_runs_it_and_the_arrows_move_the_selection(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let collection = format!("t_{}", uuid::Uuid::new_v4().to_simple());
    file_for_table(&connection, &collection, &format!("SELECT 'one' FROM {collection}"), 2.0);
    file_for_table(&connection, &collection, &format!("SELECT 'two' FROM {collection}"), 1.0);
    let tab = strip_tab(&app, visual, &connection, &collection);
    app.update(visual, |this, cx| this.toggle_history(tab, cx));
    settle(visual);
    let ids: Vec<i64> = app.read_with(visual, |this, _| this.view(tab).history.entries.iter().map(|entry| entry.id).collect());
    // A click selects (and inserts); the strip has the keyboard now.
    click_debug_button(visual, Box::leak(format!("history-entry-{}", ids[0]).into_boxed_str()));
    visual.simulate_keystrokes("down");
    assert_eq!(app.read_with(visual, |this, _| this.view(tab).history.selected), Some(ids[1]));
    visual.simulate_keystrokes("up");
    assert_eq!(app.read_with(visual, |this, _| this.view(tab).history.selected), Some(ids[0]));
    let idle = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| matches!(this.workspace.runtime(tab).unwrap().query.status(), crate::query::QueryStatus::Idle))
    };
    assert!(idle(&app, visual));
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert!(!idle(&app, visual), "Enter runs the selected entry");
}

#[test]
fn history_a_mongo_find_is_filed_as_the_shell_statement_it_stands_for() {
    use crate::app::results::mongo::query::mongo_find_statement as statement;
    assert_eq!(statement("users", r#"{"age": {"$gt": 21}}"#, r#"{"_id": 1}"#, ""), r#"db.users.find({"age": {"$gt": 21}}).sort({"_id": 1})"#);
    assert_eq!(statement("users", "", "", r#"{"name": 1}"#), r#"db.users.find({}, {"name": 1})"#);
    assert_eq!(statement("order items", "{}", "{}", ""), r#"db.getCollection("order items").find({})"#, "a name that is no identifier");
    // A find reads: it is a query, and running it again does not ask.
    for text in [statement("users", "{}", "", ""), statement("1st", "{}", "", "")] {
        assert_eq!(store_history::classify_sql(&text), "query");
        assert!(!crate::app::history::needs_confirmation_for_test(&text));
    }
}

// ---- the detail pane: places, header, toolbar -----------------------------------------------------------------

/// Picks `slug` ("right", "bottom", "popup", "window") in the pane's position menu, in `visual`'s window.
fn pick_history_place(visual: &mut gpui::VisualTestContext, slug: &str) {
    click_debug_button(visual, "history-place");
    settle(visual);
    let item = Box::leak(format!("history-place-{slug}").into_boxed_str());
    click_debug_button(visual, item);
    settle(visual);
}

fn history_place_of(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> crate::settings::HistoryDetailPlace {
    history_view(app, visual).read_with(visual, |view, _| view.place())
}

fn history_window_context(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> gpui::VisualTestContext {
    let handle = app.read_with(visual, |this, _| this.history_window()).expect("the pane's window is open");
    let mut other = gpui::VisualTestContext::from_window(handle, &visual.cx);
    settle(&mut other);
    other
}

/// Two rows filed under a tag of their own, the tab open on them, the newest row selected.
fn history_with_rows(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, [String; 2]) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Shop");
    let tag = tag();
    let sqls = [format!("SELECT '{tag}' AS newer"), format!("SELECT '{tag}' AS older")];
    file(vec![seed(&connection, sqls[0].clone(), 1.0), seed(&connection, sqls[1].clone(), 2.0)]);
    open_on(&app, visual, &tag, 2);
    click_row(visual, 0);
    (app, visual, sqls)
}

#[gpui::test]
fn history_the_position_menu_lists_four_places_and_moves_the_pane(cx: &mut TestAppContext) {
    use crate::settings::HistoryDetailPlace as Place;
    let (app, visual, _sqls) = history_with_rows(cx);
    // Right (the default): beside the list, with its header: position, close and the actions.
    let table = visual.debug_bounds("history-table").unwrap();
    let pane = visual.debug_bounds("history-preview").expect("the pane");
    assert!(pane.left() >= table.right() - gpui::px(1.0), "beside the list: {table:?} {pane:?}");
    assert!(visual.debug_bounds("history-place").is_some() && visual.debug_bounds("history-preview-close").is_some());

    // The menu: Right, Bottom, Popup, a window of its own; no tab (it is in one already).
    click_debug_button(visual, "history-place");
    settle(visual);
    let items = ["right", "bottom", "popup", "window"].map(|slug| {
        visual.debug_bounds(Box::leak(format!("history-place-{slug}").into_boxed_str())).unwrap_or_else(|| panic!("{slug} is in the menu"))
    });
    assert!(items.windows(2).all(|pair| pair[0].top() < pair[1].top()), "in that order: {items:?}");
    assert!(visual.debug_bounds("history-place-tab").is_none());
    visual.simulate_keystrokes("escape");
    settle(visual);

    // Bottom: under the list, the whole width.
    pick_history_place(visual, "bottom");
    assert_eq!(history_place_of(&app, visual), Place::Bottom);
    let table = visual.debug_bounds("history-table").unwrap();
    let pane = visual.debug_bounds("history-preview").expect("the pane");
    assert!(pane.top() >= table.bottom() - gpui::px(1.0), "under the list: {table:?} {pane:?}");
    assert!(pane.size.width > gpui::px(900.0), "the whole width: {pane:?}");

    // Popup: it floats over the list, which keeps the whole area.
    pick_history_place(visual, "popup");
    assert_eq!(history_place_of(&app, visual), Place::Popup);
    let table_full = visual.debug_bounds("history-table").unwrap();
    let popup = visual.debug_bounds("history-popup").expect("the floating panel");
    let pane = visual.debug_bounds("history-preview").expect("the pane is in it");
    assert!(pane.left() >= popup.left() - gpui::px(1.0) && pane.right() <= popup.right() + gpui::px(1.0));
    // What the pane draws stays inside the popup too: nothing of it reaches past the popup's edge.
    for selector in ["history-preview-header", "history-preview-sql", "history-preview-fields", "history-preview-close"] {
        let part = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} in the popup"));
        assert!(
            part.left() >= popup.left() - gpui::px(1.0) && part.right() <= popup.right() + gpui::px(1.0) && part.bottom() <= popup.bottom() + gpui::px(1.0),
            "{selector} is inside the popup: {part:?} in {popup:?}"
        );
    }
    assert!(table_full.size.width > gpui::px(1000.0) && popup.right() <= table_full.right() + gpui::px(1.0), "{table_full:?} {popup:?}");
    // Dragged by its header's empty part it moves (and stays in the area).
    let handle = visual.debug_bounds("history-preview-drag").unwrap().center();
    visual.simulate_mouse_down(handle, gpui::MouseButton::Left, Default::default());
    settle(visual);
    let to = gpui::point(handle.x - gpui::px(200.0), handle.y + gpui::px(80.0));
    visual.simulate_mouse_move(to, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_up(to, gpui::MouseButton::Left, Default::default());
    settle(visual);
    let moved = visual.debug_bounds("history-popup").unwrap();
    assert!(moved.left() < popup.left() - gpui::px(100.0) && moved.top() > popup.top() + gpui::px(40.0), "{popup:?} -> {moved:?}");
    // The corner resizes it.
    let grip = visual.debug_bounds("history-popup-resize").unwrap().center();
    visual.simulate_mouse_down(grip, gpui::MouseButton::Left, Default::default());
    settle(visual);
    let to = gpui::point(grip.x + gpui::px(60.0), grip.y + gpui::px(40.0));
    visual.simulate_mouse_move(to, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_up(to, gpui::MouseButton::Left, Default::default());
    settle(visual);
    let resized = visual.debug_bounds("history-popup").unwrap();
    assert!(resized.size.width > moved.size.width + gpui::px(30.0), "{moved:?} -> {resized:?}");

    // Back to the right.
    pick_history_place(visual, "right");
    assert_eq!(history_place_of(&app, visual), Place::Right);
    assert!(visual.debug_bounds("history-popup").is_none());
    assert!(visual.debug_bounds("history-preview").unwrap().left() >= visual.debug_bounds("history-table").unwrap().right() - gpui::px(1.0));
}

#[gpui::test]
fn history_the_pane_is_resized_by_its_divider_beside_and_under_the_list(cx: &mut TestAppContext) {
    let (_app, visual, _sqls) = history_with_rows(cx);
    let drag = |visual: &mut gpui::VisualTestContext, from: gpui::Point<gpui::Pixels>, by: gpui::Point<gpui::Pixels>| {
        visual.simulate_mouse_down(from, gpui::MouseButton::Left, Default::default());
        settle(visual);
        // The first move starts the drag; the group re-reads it on the next paint.
        for part in [0.05, 0.5, 1.0] {
            visual.simulate_mouse_move(from + gpui::point(by.x * part, by.y * part), gpui::MouseButton::Left, Default::default());
            settle(visual);
        }
        visual.simulate_mouse_up(from + by, gpui::MouseButton::Left, Default::default());
        settle(visual);
        settle(visual);
    };
    // Right: dragging the divider left makes the pane wider.
    let before = visual.debug_bounds("history-preview").unwrap();
    drag(visual, gpui::point(before.left(), before.center().y), gpui::point(gpui::px(-100.0), gpui::px(0.0)));
    let after = visual.debug_bounds("history-preview").unwrap();
    assert!(after.size.width > before.size.width + gpui::px(50.0), "wider: {before:?} -> {after:?}");
    // Bottom: dragging the divider up makes it taller.
    pick_history_place(visual, "bottom");
    let before = visual.debug_bounds("history-preview").unwrap();
    drag(visual, gpui::point(before.center().x, before.top()), gpui::point(gpui::px(0.0), gpui::px(-60.0)));
    let after = visual.debug_bounds("history-preview").unwrap();
    assert!(after.size.height > before.size.height + gpui::px(30.0), "taller: {before:?} -> {after:?}");
}

#[gpui::test]
fn history_the_close_button_hides_the_pane_and_selecting_a_row_shows_it_again(cx: &mut TestAppContext) {
    use crate::settings::HistoryDetailPlace as Place;
    let (app, visual, _sqls) = history_with_rows(cx);
    for place in ["right", "bottom", "popup"] {
        pick_history_place(visual, place);
        click_debug_button(visual, "history-preview-close");
        settle(visual);
        assert!(visual.debug_bounds("history-preview").is_none(), "{place}: hidden");
        assert!(visual.debug_bounds("history-popup").is_none());
        let table = visual.debug_bounds("history-table").unwrap();
        assert!(table.size.width > gpui::px(900.0), "{place}: the list has the whole area: {table:?}");
        click_row(visual, 1);
        assert!(visual.debug_bounds("history-preview").is_some(), "{place}: a selected row shows it again");
    }
    assert_eq!(history_place_of(&app, visual), Place::Popup, "the place stays");
}

#[gpui::test]
fn history_the_window_place_shows_the_selected_entry_follows_the_selection_and_goes_back_when_closed(cx: &mut TestAppContext) {
    use crate::settings::HistoryDetailPlace as Place;
    let (app, visual, sqls) = history_with_rows(cx);
    pick_history_place(visual, "bottom");
    pick_history_place(visual, "window");
    assert_eq!(history_place_of(&app, visual), Place::Window);
    assert_eq!(window_count(visual), 2, "a window of its own");
    assert!(visual.debug_bounds("history-preview").is_none(), "no longer in the app's window");
    let table = visual.debug_bounds("history-table").unwrap();
    assert!(table.size.width > gpui::px(1000.0), "the list has the whole area");
    let mut other = history_window_context(&app, visual);
    assert!(other.debug_bounds("history-window").is_some() && other.debug_bounds("history-preview").is_some());
    assert!(other.debug_bounds("history-place").is_some() && other.debug_bounds("history-act-open").is_some());
    settle(&mut other);
    let view = history_view(&app, visual);
    assert_eq!(view.read_with(visual, |view, cx| view.window_preview_text(cx)), Some(sqls[0].clone()), "the selected entry");

    // Selecting another row in the app's window: the window follows.
    click_row(visual, 1);
    settle(&mut other);
    settle(visual);
    settle(&mut other);
    assert_eq!(view.read_with(visual, |view, cx| view.window_preview_text(cx)), Some(sqls[1].clone()), "follows the selection");
    assert_eq!(window_count(visual), 2, "no second window");

    // Its Copy button works there: it puts the statement on the clipboard.
    click_debug_button(&mut other, "history-act-copy");
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(sqls[1].as_str()));

    // The close box: the pane is back where it was before the window.
    assert!(other.simulate_close());
    other.update(|window, _| window.remove_window());
    settle(visual);
    assert_eq!(window_count(visual), 1);
    assert_eq!(history_place_of(&app, visual), Place::Bottom);
    assert!(visual.debug_bounds("history-preview").is_some(), "docked again");
    app.read_with(visual, |this, _| assert!(this.history_window().is_none()));

    // From the window's own menu: it moves out and the window closes.
    pick_history_place(visual, "window");
    let mut other = history_window_context(&app, visual);
    click_debug_button(&mut other, "history-place");
    settle(&mut other);
    click_debug_button(&mut other, "history-place-right");
    settle(visual);
    assert_eq!(window_count(visual), 1);
    assert_eq!(history_place_of(&app, visual), Place::Right);

    // Its close button hides the pane: the window closes, the place stays, a selected row opens it again.
    pick_history_place(visual, "window");
    let mut other = history_window_context(&app, visual);
    click_debug_button(&mut other, "history-preview-close");
    settle(visual);
    assert_eq!(window_count(visual), 1);
    assert_eq!(history_place_of(&app, visual), Place::Window);
    click_row(visual, 0);
    settle(visual);
    assert_eq!(window_count(visual), 2, "a selected row shows it again");

    // The History tab closing takes the window with it; the place is kept.
    let tab = app.read_with(visual, |this, _| this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::History).map(|tab| tab.id)).unwrap();
    app.update(visual, |this, cx| this.close_tab_unremembered(tab, cx));
    settle(visual);
    assert_eq!(window_count(visual), 1);
}

#[gpui::test]
fn history_an_action_in_the_window_is_done_in_the_app_window(cx: &mut TestAppContext) {
    let (app, visual, sqls) = history_with_rows(cx);
    pick_history_place(visual, "window");
    let mut other = history_window_context(&app, visual);
    let before = app.read_with(visual, |this, _| this.workspace.tabs().len());
    click_debug_button(&mut other, "history-act-open");
    settle(visual);
    app.read_with(visual, |this, _| {
        assert!(this.workspace.tabs().len() > before, "a tab was made in the app");
        assert_eq!(this.workspace.active_tab().map(|tab| tab.sql.clone()), Some(sqls[0].clone()));
    });
}

#[gpui::test]
fn history_view_details_and_delete_in_the_window_open_over_that_window_and_it_stays_reachable(cx: &mut TestAppContext) {
    use crate::settings::HistoryDetailPlace as Place;
    let (app, visual, sqls) = history_with_rows(cx);
    pick_history_place(visual, "bottom");
    pick_history_place(visual, "window");
    let mut other = history_window_context(&app, visual);
    let handle = app.read_with(visual, |this, _| this.history_window()).unwrap();
    let order = |visual: &mut gpui::VisualTestContext| visual.cx.update(|cx| cx.windows().into_iter().position(|window| window == handle));

    // View details: the dialog is in the pane's own window, not the app's (which would come in front
    // of it and hide it), and it is no wider than that window.
    click_debug_button(&mut other, "history-act-details");
    settle(&mut other);
    assert!(other.debug_bounds("history-details").is_some(), "the details are over the pane's window");
    assert!(visual.debug_bounds("history-details").is_none(), "and not in the app's window");
    let window = other.debug_bounds("history-window").unwrap();
    let dialog = other.debug_bounds("history-details").unwrap();
    assert!(dialog.right() <= window.right() && dialog.left() >= window.left(), "inside the window: {window:?} {dialog:?}");
    assert!(other.debug_bounds("history-details-request").is_some() && order(visual).is_some());
    click_debug_button(&mut other, "history-details-close");
    settle(&mut other);
    assert!(other.debug_bounds("history-details").is_none(), "closed");
    assert!(other.debug_bounds("history-preview").is_some(), "the pane is still there");
    assert_eq!(window_count(visual), 2);
    assert_eq!(history_place_of(&app, visual), Place::Window);

    // Delete asks in that window too; Cancel keeps the entry and the pane.
    let tag_rows = view_rows(&app, visual);
    click_debug_button(&mut other, "history-act-delete");
    settle(&mut other);
    assert!(other.debug_bounds("history-delete-body").is_some() && visual.debug_bounds("history-delete-body").is_none());
    other.simulate_keystrokes("escape");
    settle(&mut other);
    assert_eq!(view_rows(&app, visual), tag_rows);
    assert!(other.debug_bounds("history-preview").is_some());

    // The close box after that: the pane is back in the tab where it was (Bottom, before the window).
    assert!(other.simulate_close());
    other.update(|window, _| window.remove_window());
    settle(visual);
    assert_eq!(window_count(visual), 1);
    assert_eq!(history_place_of(&app, visual), Place::Bottom);
    assert!(visual.debug_bounds("history-preview").is_some(), "reachable in the tab");
    assert_eq!(selected_sql(&app, visual), Some(sqls[0].clone()));
}

fn view_rows(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<String> {
    statements(app, visual)
}

#[gpui::test]
fn history_the_actions_are_icon_buttons_in_the_header_with_delete_last_and_copy_is_not_called_sql(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Docs");
    let tag = tag();
    let find = format!("db.items.find({{ tag: \"{tag}\" }})");
    file(vec![seed(&connection, find.clone(), 1.0)]);
    open_on(&app, visual, &tag, 1);
    click_row(visual, 0);
    let header = visual.debug_bounds("history-preview-header").expect("the header");
    assert_eq!(f32::from(header.size.height), crate::app::results::placement::panel_header_height(crate::app::results::placement::PanelPlace::Right), "the header every side panel has beside the list");
    let mut lefts = Vec::new();
    for selector in ["history-act-open", "history-act-copy", "history-act-run", "history-act-details", "history-act-delete"] {
        let button = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
        assert!(button.left() >= header.left() && button.right() <= header.right() && button.size.height <= header.size.height, "{selector} is in the header: {button:?}");
        assert!(button.size.width < gpui::px(40.0), "{selector} is an icon button: {button:?}");
        lefts.push(button.left());
    }
    assert!(lefts.windows(2).all(|pair| pair[0] < pair[1]), "in order, Delete last: {lefts:?}");
    let (place, close) = (visual.debug_bounds("history-place").unwrap(), visual.debug_bounds("history-preview-close").unwrap());
    assert!(*lefts.last().unwrap() < place.left() && place.right() <= close.left(), "the actions, then the position menu, then close");
    // One wording for every kind: not "Copy SQL" for a Mongo shell statement.
    assert_eq!(t!("history.copy"), "Copy");
    assert_eq!(rust_i18n::t!("history.copy", locale = "vi"), "Sao chép");
    click_debug_button(visual, "history-act-copy");
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(find.as_str()));
}

#[gpui::test]
fn history_the_statement_box_does_not_indent_its_first_line(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let connection = add_connection(&app, visual, "Docs");
    let tag = tag();
    let long = format!("db.getCollection(\"items\").find({{ tag: \"{tag}\", note: \"{}\" }}).sort({{ placed: -1 }}).limit(20)", "x".repeat(200));
    file(vec![seed(&connection, long.clone(), 1.0)]);
    open_on(&app, visual, &tag, 1);
    click_row(visual, 0);
    settle(visual);
    let view = history_view(&app, visual);
    assert_eq!(view.read_with(visual, |view, cx| view.preview_text(cx)), long, "the stored statement is shown as it is");
    let frame = visual.debug_bounds("history-preview-sql").unwrap();
    let first = view.read_with(visual, |view, cx| view.preview_first_char(cx)).expect("the first character is laid out");
    // The box's own border and padding only; a fold column used to push the text some 30pt right.
    assert!(first.left() - frame.left() < gpui::px(14.0), "first character at {first:?} in {frame:?}");
}

#[gpui::test]
fn history_the_place_is_kept_in_the_settings_and_the_next_tab_opens_there(cx: &mut TestAppContext) {
    use crate::settings::HistoryDetailPlace as Place;
    let (app, visual, _sqls) = history_with_rows(cx);
    pick_history_place(visual, "bottom");
    let settings = app.read_with(visual, |this, _| (**this.settings).clone());
    assert_eq!(settings.appearance.history_detail(), Place::Bottom);
    let json: serde_json::Value = serde_json::from_slice(&crate::settings::store::encode(&settings).unwrap()).unwrap();
    assert_eq!(json["appearance"]["history_detail_place"], "bottom");
    // Closing the tab and opening it again: the pane is under the list.
    let tab = app.read_with(visual, |this, _| this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::History).map(|tab| tab.id)).unwrap();
    app.update(visual, |this, cx| this.close_tab_unremembered(tab, cx));
    settle(visual);
    open_history(&app, visual);
    assert_eq!(history_place_of(&app, visual), Place::Bottom);
}

#[test]
fn history_the_place_is_a_key_older_releases_skip_and_the_default_is_not_written() {
    use crate::settings::{store, HistoryDetailPlace as Place, Settings};
    // A release without the key reads a file that has it (unknown keys are ignored, not an error).
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct OldAppearance {
        error_log_place: String,
    }
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct OldSettings {
        appearance: OldAppearance,
    }
    for place in [Place::Bottom, Place::Popup, Place::Window] {
        let mut settings = Settings::default();
        settings.appearance.history_detail_place = Some(place);
        let bytes = store::encode(&settings).unwrap();
        let old: OldSettings = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(old.appearance.error_log_place, "bottom", "{place:?}: the rest of the file reads as before");
        let dir = log_temp_dir("history-place-roundtrip");
        let path = dir.join("settings.json");
        store::save(&path, &settings).unwrap();
        let loaded = store::load(&path, &store::Legacy::default());
        assert_eq!((loaded.notice, loaded.settings.appearance.history_detail()), (None, place));
        let _ = std::fs::remove_dir_all(dir);
    }
    // The default (right) adds nothing to a file; a file without the key reads as right.
    let written: serde_json::Value = serde_json::from_slice(&store::encode(&Settings::default()).unwrap()).unwrap();
    assert!(written["appearance"].get("history_detail_place").is_none());
    let dir = log_temp_dir("history-place-old");
    let path = dir.join("settings.json");
    std::fs::write(&path, r#"{"schema_version": 7, "appearance": {"error_log_place": "tab"}}"#).unwrap();
    let loaded = store::load(&path, &store::Legacy::default());
    assert_eq!((loaded.notice, loaded.settings.appearance.history_detail()), (None, Place::Right));
    let _ = std::fs::remove_dir_all(dir);
}

// ---- the list reads like the result grid -----------------------------------------------------------------------

#[gpui::test]
fn history_the_list_has_the_result_grids_row_height_header_stripe_and_selection_colours(cx: &mut TestAppContext) {
    let (app, visual, _sqls) = history_with_rows(cx);
    let header = visual.debug_bounds("history-header").expect("the header row");
    assert_eq!(f32::from(header.size.height), theme::RESULT_GRID_HEADER_HEIGHT);
    for row in 0..2 {
        let bounds = visual.debug_bounds(Box::leak(format!("history-row-{row}").into_boxed_str())).unwrap();
        assert_eq!(f32::from(bounds.size.height), theme::ROW_HEIGHT, "row {row}");
    }
    // The component table's colours are the grid's.
    visual.update(|_, cx| {
        let colors = gpui_component::Theme::global(cx).colors;
        let same = |a: gpui::Hsla, b: gpui::Rgba| a == gpui::Hsla::from(b);
        assert!(same(colors.table_head, theme::grid_header()));
        assert!(same(colors.table_head_foreground, theme::text_muted()));
        assert!(same(colors.table_even, theme::grid_alt_row()));
        assert!(same(colors.table_active, gpui::Rgba { a: 0.15, ..theme::accent() }));
        assert!(same(colors.table_row_border, theme::border()));
    });
    // The font is the grid's: its size and family come from the app (changed in Settings, followed here).
    app.update(visual, |this, cx| {
        let mut next = (**this.settings).clone();
        next.appearance.grid_font_size = 15.0;
        this.apply_settings(next, None, cx);
    });
    settle(visual);
    let size = history_view(&app, visual).read_with(visual, |view, cx| view.table_font_size(cx));
    assert_eq!(size, 15.0);
}

// ---- how the entries read ----------------------------------------------------------------------------------------

#[test]
fn history_one_row_is_not_rows_and_the_other_counts_follow() {
    use history::{counted, rows_text};
    assert_eq!(rows_text(0u64), "0 rows");
    assert_eq!(rows_text(1i64), "1 row");
    assert_eq!(rows_text(2u64), "2 rows");
    assert_eq!(rust_i18n::t!("history.rows_one", locale = "vi"), "1 dòng");
    assert_eq!(counted(1usize, "history.scope_count_connection_one", "history.scope_count_connections"), "1 connection");
    assert_eq!(counted(2usize, "history.scope_count_connection_one", "history.scope_count_connections"), "2 connections");
    assert_eq!(counted(1usize, "history.scope_count_database_one", "history.scope_count_databases"), "1 database");
    assert_eq!(counted(1i64, "history.cleared_one", "history.cleared"), "Deleted 1 entry");
    assert_eq!(counted(3i64, "history.cleared_one", "history.cleared"), "Deleted 3 entries");
    assert!(counted(1i64, "history.clear_all_body_one", "history.clear_all_body").contains("1 entry"));
    assert!(counted(1i64, "history.clear_filtered_body_one", "history.clear_filtered_body").contains("1 entry"));
    // The Result cell of a run and of an MCP call.
    let sql = |rows| store_history::HistoryEntry {
        id: 1,
        conn_uuid: "c".into(),
        database: "app".into(),
        collection: String::new(),
        filter: "SELECT 1".into(),
        project: String::new(),
        sort: String::new(),
        skip: 0,
        limit: 200,
        max_time_ms: 0,
        result_count: rows,
        timestamp: 0.0,
        error: None,
        duration_ms: Some(3),
        status: Some("ok".into()),
        kind: None,
        conn_name: None,
    };
    let names = view_names();
    assert_eq!(history::row_view_for_test(sql(1), &names).result.as_ref(), "1 row");
    assert_eq!(history::row_view_for_test(sql(5), &names).result.as_ref(), "5 rows");
}

fn mcp_call(tool: &str, statement: Option<&str>, outcome: &str, rows: Option<u64>) -> history::McpCall {
    history::McpCall {
        time: 0.0,
        tool: tool.into(),
        connection_id: None,
        statement: statement.map(str::to_owned),
        outcome: outcome.into(),
        rows,
        duration_ms: 4,
        approval: None,
    }
}

#[test]
fn history_an_mcp_entry_shows_its_tool_once_and_a_known_outcome_as_a_short_label() {
    let names = view_names();
    let line = |tool: &str, statement: Option<&str>| history::mcp_row_view_for_test(mcp_call(tool, statement, "ok", Some(1)), &names).line.to_string();
    // A summary that already begins with the tool is not preceded by it again.
    assert_eq!(line("add_connection", Some("add_connection name=Acme")), "add_connection name=Acme");
    assert_eq!(line("remove_connection", Some("remove_connection")), "remove_connection");
    // What it does not begin with is: the tool, then the statement.
    assert_eq!(line("execute_query", Some("SELECT 1")), "execute_query  SELECT 1");
    assert_eq!(line("mongo_find", Some("shop {\"find\":\"orders\"}")), "mongo_find  shop {\"find\":\"orders\"}");
    assert_eq!(line("list_connections", None), "list_connections", "nothing to add");
    assert_eq!(line("add", Some("addendum")), "add  addendum", "a longer word is not the tool");

    // The Result column: a label for a code that is known, the code itself for one that is not; red stays.
    let failed = |outcome: &str| history::mcp_row_view_for_test(mcp_call("execute_query", Some("SELECT 1"), outcome, None), &names);
    let refused = failed("agent.write_refused");
    assert_eq!((refused.result.as_ref(), refused.failed), ("Write refused", true));
    assert_eq!(failed("connect.failed").result.as_ref(), "Connection failed");
    assert_eq!(failed("something.new").result.as_ref(), "something.new", "an unknown code shows as it is");
    assert_eq!(history::mcp_row_view_for_test(mcp_call("execute_query", None, "ok", Some(1)), &names).result.as_ref(), "1 row");
    // The raw code is in the detail pane.
    let details = history::mcp_details_for_test(mcp_call("execute_query", None, "agent.write_refused", None), &names);
    assert!(details.iter().any(|(_, value, note)| value.as_ref() == "Write refused" && note.as_ref() == "(agent.write_refused)"), "{details:?}");
    // Every known code has a label in both languages.
    for (code, key) in history::OUTCOMES {
        assert!(history::outcome_label(code).is_some_and(|label| !label.is_empty()), "{code}");
        for locale in ["en", "vi"] {
            let text = rust_i18n::t!(key, locale = locale);
            assert!(!text.is_empty() && text != key, "{locale}: {key} has a text");
        }
    }
}

#[gpui::test]
fn history_opening_the_tab_and_running_entries_of_disconnected_connections_reports_no_connection_error(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let (docs, cache) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    app.update(visual, |this, cx| {
        for (id, name, uri, kind) in [
            (docs, "Docs", "mongodb://127.0.0.1:1/app", ConnectionKind::Mongodb),
            (cache, "Cache", "redis://127.0.0.1:1", ConnectionKind::Redis),
        ] {
            this.saved_connections.push(SavedConnection { id, name: name.into(), uri: uri.into(), kind, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None });
        }
        cx.notify();
    });
    let tag = tag();
    file(vec![
        seed(&docs.to_string(), format!("db.items.find({{ tag: \"{tag}\" }})"), 1.0),
        seed(&cache.to_string(), format!("GET {tag}"), 2.0),
    ]);
    open_on(&app, visual, &tag, 2);
    let not_connected = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            let status = this.workspace.active_tab().and_then(|tab| this.workspace.runtime(tab.id)).map(|runtime| runtime.query.status_text()).unwrap_or_default();
            let latest = this.error_log.log.latest_attention().map(|entry| entry.first_line.to_string()).unwrap_or_default();
            status.to_lowercase().contains("not connected") || latest.to_lowercase().contains("not connected")
        })
    };
    assert!(!not_connected(&app, visual), "opening the tab");
    for row in 0..2 {
        click_row(visual, row);
        assert!(!not_connected(&app, visual), "selecting row {row}");
        click_debug_button(visual, "history-act-run");
        for _ in 0..10 {
            visual.cx.executor().advance_clock(std::time::Duration::from_millis(100));
            visual.run_until_parked();
        }
        assert!(!not_connected(&app, visual), "running row {row}: the connection is opened first");
        open_history(&app, visual);
    }
}

// ---- empty cells ---------------------------------------------------------------------------------------------------

#[test]
fn history_a_call_without_a_count_says_done_without_a_connection_a_dash_and_an_outcome_keeps_its_code() {
    let names = view_names();
    let view = |tool: &str, statement: Option<&str>, outcome: &str, rows: Option<u64>| history::mcp_row_view_for_test(mcp_call(tool, statement, outcome, rows), &names);
    // No row count: "Done", muted (not failed); a count stays a count, named for the tools that list.
    for tool in ["open_session", "close_session", "list_connections"] {
        let row = view(tool, None, "ok", None);
        assert_eq!((row.result.as_ref(), row.failed), ("Done", false), "{tool}");
        assert_eq!(row.place.as_ref(), "\u{2014}", "{tool}: no connection is a dash");
    }
    assert_eq!(view("list_connections", None, "ok", Some(3)).result.as_ref(), "3 connections");
    assert_eq!(view("list_connections", None, "ok", Some(1)).result.as_ref(), "1 connection");
    assert_eq!(view("list_tables", None, "ok", Some(14)).result.as_ref(), "14 tables");
    assert_eq!(view("list_tables", None, "ok", Some(1)).result.as_ref(), "1 table");
    assert_eq!(view("execute_query", Some("SELECT 1"), "ok", Some(1)).result.as_ref(), "1 row");
    assert_eq!(view("execute_query", Some("SELECT 1"), "ok", Some(2)).result.as_ref(), "2 rows");
    // A failure is still its label, red.
    let failed = view("open_session", None, "connect.failed", None);
    assert_eq!((failed.result.as_ref(), failed.failed), ("Connection failed", true));
    // Both languages.
    assert_eq!(rust_i18n::t!("history.result_done", locale = "vi"), "Xong");
    assert_eq!(rust_i18n::t!("history.count_tables", locale = "vi", count = 14), "14 bảng");
    assert_eq!(rust_i18n::t!("history.count_table_one", locale = "vi"), "1 bảng");
    assert_eq!(rust_i18n::t!("history.result_done", locale = "en"), "Done");

    // The detail pane's Outcome: the label, then the code after it; a code that is not known as it is.
    let outcome = |code: &str| history::mcp_details_for_test(mcp_call("open_session", None, code, None), &names).into_iter().find(|(label, ..)| label.as_ref() == "Outcome").map(|(_, value, note)| (value.to_string(), note.to_string()));
    assert_eq!(outcome("connect.failed"), Some(("Connection failed".into(), "(connect.failed)".into())));
    assert_eq!(outcome("something.new"), Some(("something.new".into(), String::new())));
    assert_eq!(outcome("ok"), Some(("ok".into(), String::new())));
}

#[gpui::test]
fn history_a_call_with_no_statement_has_no_statement_box_and_the_fields_move_up(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let dir = std::env::temp_dir().join(format!("tablex-history-audit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let audit = dir.join("audit.jsonl");
    let now = chrono::Utc::now();
    let stamp = |minutes: i64| (now - chrono::Duration::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let line = |minutes: i64, tool: &str, statement: Option<&str>, outcome: &str, rows: Option<u64>| {
        serde_json::json!({ "time": stamp(minutes), "front_end": "mcp", "tool": tool, "statement": statement, "outcome": outcome, "rows": rows, "duration_ms": 5 }).to_string()
    };
    let content = [
        line(3, "open_session", None, "ok", None),
        line(2, "list_connections", None, "ok", Some(3)),
        line(1, "execute_query", Some("SELECT 1 -- shown"), "connect.failed", None),
    ]
    .join("\n")
        + "\n";
    std::fs::write(&audit, content).unwrap();
    app.update(visual, |this, _| this.history.audit_path = Some(audit.clone()));
    open_history(&app, visual);
    click_debug_button(visual, "history-source-mcp");
    wait_rows(&app, visual, "the three calls", |found| found.len() == 3);
    let cells = history_view(&app, visual).read_with(visual, |view, cx| view.row_views(cx).iter().map(|row| (row.result.to_string(), row.place.to_string())).collect::<Vec<_>>());
    let dash = "\u{2014}".to_string();
    assert_eq!(cells, [("Connection failed".to_string(), dash.clone()), ("3 connections".to_string(), dash.clone()), ("Done".to_string(), dash)]);

    // A call with a statement shows its box; one without has none and its fields start where the box was.
    click_row(visual, 0);
    assert!(visual.debug_bounds("history-preview-sql").is_some());
    let with_box = visual.debug_bounds("history-preview-fields").unwrap().top();
    click_row(visual, 2);
    assert!(visual.debug_bounds("history-preview-sql").is_none(), "no empty box");
    let without = visual.debug_bounds("history-preview-fields").unwrap();
    let header = visual.debug_bounds("history-preview-header").unwrap();
    assert!(without.top() < with_box - gpui::px(60.0) && without.top() < header.bottom() + gpui::px(24.0), "the fields moved up: {without:?} vs {with_box:?}");
    // Bottom place too: nothing beside an empty box.
    pick_history_place(visual, "bottom");
    assert!(visual.debug_bounds("history-preview-sql").is_none());
    assert!(visual.debug_bounds("history-preview-fields").is_some());
}

// ---- the filter bar: source x kind x status ----------------------------------------------------------------------

/// Files `sql` with an explicit stored `kind` (`None`: a row from before the column).
fn file_kind(connection: &str, sql: &str, kind: Option<&str>, error: Option<&str>, minutes_ago: f64) {
    let conn = engine_storage::app_db::open(&engine_storage::app_db::default_path()).unwrap();
    let at = now_secs() - minutes_ago * 60.0;
    match kind {
        Some(kind) => store_history::record_in(
            &conn,
            &Record { conn_uuid: connection, database: "app", collection: "", filter: sql, project: "", sort: "", skip: 0, limit: 200, max_time_ms: 0, result_count: 1, error, unconfirmed: false, duration_ms: Some(3), kind, conn_name: None },
            at,
        )
        .unwrap(),
        None => {
            conn.execute(
                "INSERT INTO query_history (conn_uuid, database, collection, filter, timestamp, result_count, status, error)
                 VALUES (?1, 'app', '', ?2, ?3, 1, ?4, ?5)",
                rusqlite::params![connection, sql, at, error.map(|_| "failed"), error],
            )
            .unwrap();
        }
    }
}

#[gpui::test]
fn history_every_kind_and_status_of_the_app_source_returns_its_rows_redis_included(cx: &mut TestAppContext) {
    use store_history::{KIND_DATA_CHANGE as DATA, KIND_QUERY as READ, KIND_REDIS_COMMAND as LEGACY_REDIS, KIND_SCHEMA_CHANGE as SCHEMA};
    let (app, visual) = history_app(cx);
    let tag = tag();
    let boom = Some("boom");
    file_kind("c1", &format!("SELECT '{tag}' AS r1"), Some(READ), None, 1.0);
    file_kind("c1", &format!("SELECT '{tag}' AS r2"), Some(READ), boom, 2.0);
    file_kind("c1", &format!("UPDATE t SET a = '{tag}'"), Some(DATA), None, 3.0);
    file_kind("c1", &format!("UPDATE t SET b = '{tag}'"), Some(DATA), boom, 4.0);
    file_kind("c1", &format!("DROP TABLE {tag}_x"), Some(SCHEMA), None, 5.0);
    // Redis runs are a read or a change of data, not a kind of their own.
    file_kind("c2", &format!("GET {tag}"), Some(READ), None, 6.0);
    file_kind("c2", &format!("SET k {tag}"), Some(DATA), None, 7.0);
    // What earlier releases filed: a Redis run as `redis_command`, a row with no kind. Both read as reads.
    file_kind("c2", &format!("GET legacy {tag}"), Some(LEGACY_REDIS), None, 8.0);
    file_kind("c1", &format!("SELECT '{tag}' AS legacy_null"), None, None, 9.0);
    open_on(&app, visual, &tag, 9);
    for source in ["all", "app"] {
        click_debug_button(visual, Box::leak(format!("history-source-{source}").into_boxed_str()));
        wait_rows(&app, visual, "the source", |found| found.len() == 9);
        // (kind, rows, of them failed)
        for (kind, rows, failed) in [("all", 9, 2), ("read", 5, 1), ("data", 3, 1), ("schema", 1, 0)] {
            click_debug_button(visual, Box::leak(format!("history-kind-{kind}").into_boxed_str()));
            wait_rows(&app, visual, "the kind", |found| found.len() == rows);
            click_debug_button(visual, "history-failed");
            wait_rows(&app, visual, "failed only", |found| found.len() == failed);
            click_debug_button(visual, "history-failed");
            wait_rows(&app, visual, "failed only off", |found| found.len() == rows);
        }
        click_debug_button(visual, "history-kind-all");
        wait_rows(&app, visual, "all kinds", |found| found.len() == 9);
    }
    // The Type of a legacy Redis row reads from its command.
    let kinds = history_view(&app, visual).read_with(visual, |view, cx| view.row_views(cx).iter().map(|row| (row.row.statement().to_owned(), row.row.kind())).collect::<Vec<_>>());
    let kind_of = |needle: &str| kinds.iter().find(|(statement, _)| statement.contains(needle)).map(|(_, kind)| *kind).unwrap();
    assert_eq!((kind_of("GET legacy"), kind_of("SET k")), (READ, DATA));
}

#[gpui::test]
fn history_every_kind_and_status_of_the_mcp_source_returns_its_rows_by_what_the_call_ran(cx: &mut TestAppContext) {
    let (app, visual) = history_app(cx);
    let dir = std::env::temp_dir().join(format!("tablex-history-audit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let audit = dir.join("audit.jsonl");
    let now = chrono::Utc::now();
    let line = |minutes: i64, tool: &str, statement: Option<&str>, outcome: &str| {
        let time = (now - chrono::Duration::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        serde_json::json!({ "time": time, "front_end": "mcp", "tool": tool, "statement": statement, "outcome": outcome, "rows": 1, "duration_ms": 5 }).to_string()
    };
    let content = [
        line(11, "execute_query", Some("SELECT 1"), "ok"),
        line(10, "execute_query", Some("UPDATE t SET a = 1"), "ok"),
        line(9, "execute_query", Some("DROP TABLE t"), "ok"),
        line(8, "execute_query", Some("SELECT 2"), "connect.failed"),
        line(7, "mongo_find", Some("shop {\"find\":\"orders\"}"), "ok"),
        line(6, "mongo_update", Some("shop {\"update\":\"orders\"}"), "ok"),
        line(5, "execute_redis_command", Some("GET k"), "ok"),
        line(4, "execute_redis_command", Some("SET k v"), "ok"),
        // Calls that ran no statement: they have no kind, so they show under All only.
        line(3, "open_session", None, "ok"),
        line(2, "open_session", None, "connect.failed"),
        line(1, "add_connection", Some("add_connection name=demo"), "ok"),
    ]
    .join("\n")
        + "\n";
    std::fs::write(&audit, content).unwrap();
    app.update(visual, |this, _| this.history.audit_path = Some(audit.clone()));
    open_history(&app, visual);
    click_debug_button(visual, "history-source-mcp");
    for (kind, rows, failed) in [("all", 11, 2), ("read", 4, 1), ("data", 3, 0), ("schema", 1, 0)] {
        click_debug_button(visual, Box::leak(format!("history-kind-{kind}").into_boxed_str()));
        wait_rows(&app, visual, "the kind", |found| found.len() == rows);
        click_debug_button(visual, "history-failed");
        wait_rows(&app, visual, "failed only", |found| found.len() == failed);
        click_debug_button(visual, "history-failed");
        wait_rows(&app, visual, "failed only off", |found| found.len() == rows);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
