// Data Compare: the real tab, opened from the real navigator menu and the palette command, over a scripted pair of tables (a catalog and
// a feed of pages that answer from a state the tests change, and log every session). The Selects, the key and tolerance inputs, the
// chips, the checkboxes, the script, Cancel, the confirmation and Execute (up to the review dialog and its Apply, whose executor logs every
// statement) are driven with real clicks. How values compare, the merge and the script per dialect are proved in `data_compare::core`.

use std::collections::HashMap;

use crate::app::command_palette::StaticAction;
use crate::app::data_compare::core::{Status, Tally};
use crate::app::data_compare::run::Mode;
use crate::app::data_compare::{Catalog, DataCompareView, InjectedFeeds, Snapshot, TableInfo};
use crate::app::data_transfer::reader::{Page, PageFeed, Query, ReadError, SnapshotState};
use engine_driver_api::sql::TableColumn;

type DcRows = Vec<(i64, Option<String>)>;

#[derive(Default)]
struct DcServer {
    /// `(schema, table)` to its rows (in key order).
    tables: HashMap<(String, String), DcRows>,
    /// Rows a page holds.
    page: usize,
    /// How long a page takes.
    delay_ms: u64,
    /// The type the catalog gives the key (a float cannot be paged by key: the pages are by offset).
    key_type: Option<&'static str>,
    catalogs: usize,
    feeds_opened: usize,
    feeds_closed: usize,
    /// The statement of every page asked for.
    asked: Vec<String>,
    /// `(schema, table)` to the tables its foreign keys refer to.
    parents: HashMap<(String, String), Vec<String>>,
}

type DcState = std::sync::Arc<std::sync::Mutex<DcServer>>;

struct DcCatalog {
    state: DcState,
    schema: String,
}

fn dc_info(key_type: Option<&'static str>) -> TableInfo {
    let column = |name: &str, data_type: &str, primary_key: bool| TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..TableColumn::default() };
    TableInfo { columns: vec![column("id", key_type.unwrap_or("bigint"), true), column("name", "text", false)], key: vec!["id".into()], unique: vec![], no_rollback: None, parents: vec![] }
}

impl Catalog for DcCatalog {
    fn tables(&mut self) -> Result<Vec<String>, String> {
        let state = self.state.lock().unwrap();
        let mut names: Vec<String> = state.tables.keys().filter(|(schema, _)| *schema == self.schema).map(|(_, table)| table.clone()).collect();
        names.sort();
        Ok(names)
    }

    fn describe(&mut self, table: &str) -> Result<Option<TableInfo>, String> {
        let state = self.state.lock().unwrap();
        let key = (self.schema.clone(), table.to_owned());
        Ok(state.tables.contains_key(&key).then(|| TableInfo { parents: state.parents.get(&key).cloned().unwrap_or_default(), ..dc_info(state.key_type) }))
    }
}

struct DcFeed {
    inner: Box<dyn PageFeed + Send>,
    state: DcState,
}

impl PageFeed for DcFeed {
    fn begin_table(&mut self) -> SnapshotState {
        self.inner.begin_table()
    }

    fn end_table(&mut self) {
        self.inner.end_table()
    }

    fn fetch(&mut self, query: &Query, offset: u64, limit: u64) -> Result<Page, ReadError> {
        let delay = {
            let mut state = self.state.lock().unwrap();
            state.asked.push(query.sql.clone());
            state.delay_ms
        };
        std::thread::sleep(std::time::Duration::from_millis(delay));
        self.inner.fetch(query, offset, limit)
    }
}

impl Drop for DcFeed {
    fn drop(&mut self) {
        self.state.lock().unwrap().feeds_closed += 1;
    }
}

fn dc_rows(rows: &[(i64, Option<&str>)]) -> DcRows {
    rows.iter().map(|(id, name)| (*id, name.map(str::to_owned))).collect()
}

/// `public.orders` (source) and `analytics.orders` (target) differ in 2 (changed), 3 (only the source) and 4 (only the target).
fn dc_server() -> DcState {
    let mut server = DcServer { page: 2, ..DcServer::default() };
    server.tables.insert(("public".into(), "orders".into()), dc_rows(&[(1, Some("a")), (2, Some("b")), (3, Some("c")), (5, Some("e"))]));
    server.tables.insert(("analytics".into(), "orders".into()), dc_rows(&[(1, Some("a")), (2, Some("B")), (4, Some("d")), (5, Some("e"))]));
    server.tables.insert(("analytics".into(), "extra".into()), dc_rows(&[(1, None)]));
    std::sync::Arc::new(std::sync::Mutex::new(server))
}

fn dc_wire(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, server: &DcState) {
    let (for_catalog, for_feed) = (server.clone(), server.clone());
    app.update(visual, |this, _| {
        this.data_compare_injected = Some(std::sync::Arc::new(InjectedFeeds {
            catalog: Box::new(move |namespace: &crate::app::data_transfer::Namespace| -> Box<dyn Catalog> {
                for_catalog.lock().unwrap().catalogs += 1;
                Box::new(DcCatalog { state: for_catalog.clone(), schema: namespace.schema.clone() })
            }),
            feed: Box::new(move |namespace: &crate::app::data_transfer::Namespace, table: &str| -> Box<dyn PageFeed + Send> {
                let (rows, page) = {
                    let mut state = for_feed.lock().unwrap();
                    state.feeds_opened += 1;
                    // A query is read as the table `orders` of its schema.
                    let rows = state.tables.get(&(namespace.schema.clone(), table.to_owned())).or_else(|| state.tables.get(&(namespace.schema.clone(), "orders".to_owned()))).cloned().unwrap_or_default();
                    (rows, state.page)
                };
                let borrowed: Vec<(i64, Option<&str>)> = rows.iter().map(|(id, name)| (*id, name.as_deref())).collect();
                Box::new(DcFeed { inner: crate::app::data_compare::core::tests::feed_of(&borrowed, page), state: for_feed.clone() })
            }),
        }));
    });
}

struct DcRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    server: DcState,
    ran: PeLog,
}

fn dc_rig(cx: &mut TestAppContext) -> DcRig<'_> {
    let (app, visual, ran, _) = oa_pg(cx);
    let server = dc_server();
    dc_wire(&app, visual, &server);
    DcRig { app, visual, server, ran }
}

/// Empties the input drawn at `selector`.
fn dc_clear(visual: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is rendered"));
    visual.simulate_click(bounds.center(), Default::default());
    visual.simulate_keystrokes("secondary-a backspace");
    settle(visual);
}

impl DcRig<'_> {
    fn view(&mut self) -> gpui::Entity<DataCompareView> {
        self.app.read_with(self.visual, |this, _| this.data_compares.values().next().cloned().expect("a Data Compare tab is open"))
    }

    fn snapshot(&mut self) -> Snapshot {
        let view = self.view();
        view.read_with(self.visual, |view, cx| view.snapshot(cx))
    }

    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    fn wait(&mut self, what: &'static str, done: impl Fn(&Snapshot) -> bool) {
        let view = self.view();
        wait_until(self.visual, what, |visual| view.read_with(visual, |view, cx| done(&view.snapshot(cx))));
        settle(self.visual);
    }

    /// Opens the tab from the table's own menu entry and waits for its table to be read.
    fn open(&mut self) {
        oa_menu_on(&self.app, self.visual, &oa_pg_object("orders"), "object-menu-compare-data");
        self.wait("the source to be read", |snapshot| snapshot.source_ready && !snapshot.tables_loading);
    }

    /// Picks `warehouse.analytics` in the schema Select (a click opens it, a click on its option picks it).
    fn pick_analytics(&mut self) {
        let namespaces = self.snapshot().namespaces;
        let at = namespaces.iter().position(|label| label == "warehouse.analytics").unwrap_or_else(|| panic!("analytics is offered in {namespaces:?}"));
        self.click("data-compare-namespace");
        let menu = open_menu_pitch(self.visual, "data-compare-namespace", 200.0, false, SELECT_ITEM_PITCH);
        assert_eq!(menu.map(|menu| menu.rows), Some(namespaces.len()), "{namespaces:?}");
        click_select_option(self.visual, "data-compare-namespace", 22.0, at);
        self.wait("the target tables to be listed", |snapshot| !snapshot.tables_loading && snapshot.target_ready);
    }

    fn compare(&mut self) {
        self.click("data-compare-run");
        self.wait("the compare to end", |snapshot| !snapshot.running);
    }

    fn open_compared(&mut self) {
        self.open();
        self.pick_analytics();
        self.compare();
        let snapshot = self.snapshot();
        assert!(snapshot.ready, "{:?}", snapshot.failed);
    }
}

// ---- offering it ---------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_table_menu_and_the_palette_command_open_a_data_compare_tab_that_reads_the_source(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open();
    let (kind, connection) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.connection_id.clone())
    });
    assert_eq!((kind, connection.as_str()), (TabKind::DataCompare, OA_PG));
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.key, "id", "the key is the primary key of the source");
    assert!(!snapshot.running && snapshot.tally.is_none(), "nothing is read until Compare is pressed");
    for selector in ["data-compare-view", "data-compare-source", "data-compare-connection", "data-compare-namespace", "data-compare-table-select", "data-compare-key", "data-compare-ignore", "data-compare-tolerance", "data-compare-mode", "data-compare-run", "data-compare-cancel", "data-compare-table", "data-compare-preview", "data-compare-execute"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert_eq!(rig.server.lock().unwrap().feeds_opened, 0, "the rows are not touched yet");
    // A view, a schema and a MongoDB collection have no entry; a table of an unsupported connection neither.
    rig.app.read_with(rig.visual, |this, _| {
        assert!(!this.data_compare_supported(crate::ui_fixture::MONGO_ID));
        assert!(this.object_menu_items(&oa_pg_object("orders")).contains(&crate::app::object_actions::ObjectMenuItem::CompareData));
        assert!(!this.object_menu_items(&NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() }).contains(&crate::app::object_actions::ObjectMenuItem::CompareData));
    });
    // The palette command opens one on the table selected in the navigator.
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tabs().iter().map(|tab| tab.id).collect::<Vec<_>>().into_iter().for_each(|id| this.close_tab(id, cx));
        this.navigator.select(oa_pg_object("orders"));
    });
    assert!(rig.app.read_with(rig.visual, |this, _| this.data_compares.is_empty()), "closing the tab drops its view");
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::CompareData.run(this, window, cx)));
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::DataCompare);
}

// ---- the target selects ----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_schema_and_table_selects_open_apply_a_choice_close_and_reopen_on_it(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open();
    let before = rig.snapshot();
    assert!(before.tables.contains(&"orders".to_owned()), "the tables of the default target are listed: {:?}", before.tables);
    assert_eq!(before.target_table, None, "the target is the source's own schema: no table is picked for it");
    assert!(!before.target_ready);
    assert_eq!(before.empty, "Pick the target table and press Compare.");
    // Compare is off until a target table is picked.
    rig.click("data-compare-run");
    assert_eq!(rig.server.lock().unwrap().feeds_opened, 0, "a disabled Compare reads nothing");
    // The schema Select: open, options listed with the current one under the cursor, choose another, closed, reopened on the choice.
    let current = before.namespaces.iter().position(|label| Some(label.as_str()) == before.target.as_ref().map(|target| target.label().to_string()).as_deref()).unwrap();
    rig.click("data-compare-namespace");
    assert_eq!(open_menu_pitch(rig.visual, "data-compare-namespace", 200.0, false, SELECT_ITEM_PITCH), Some(OpenMenu { rows: before.namespaces.len(), cursor: Some(current) }));
    let at = before.namespaces.iter().position(|label| label == "warehouse.analytics").unwrap();
    click_select_option(rig.visual, "data-compare-namespace", 22.0, at);
    assert_eq!(open_menu_pitch(rig.visual, "data-compare-namespace", 200.0, false, SELECT_ITEM_PITCH), None, "choosing closes the menu");
    rig.wait("the tables to be listed", |snapshot| !snapshot.tables_loading && snapshot.target_ready);
    let after = rig.snapshot();
    assert_eq!(after.target.map(|target| target.schema), Some("analytics".to_owned()));
    assert_eq!(after.tables, ["extra", "orders"]);
    assert_eq!(after.target_table.as_deref(), Some("orders"), "the table with the source's name is picked");
    assert_eq!(after.empty, "Press Compare.", "the target is picked: only Compare is left");
    // The table Select: reopened it has the cursor on the choice; Escape closes it and keeps it; another choice replaces it.
    rig.click("data-compare-namespace");
    assert_eq!(open_menu_pitch(rig.visual, "data-compare-namespace", 200.0, false, SELECT_ITEM_PITCH).and_then(|menu| menu.cursor), Some(at));
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert_eq!(open_menu_pitch(rig.visual, "data-compare-namespace", 200.0, false, SELECT_ITEM_PITCH), None, "Escape closes it");
    assert_eq!(rig.snapshot().target.map(|target| target.schema), Some("analytics".to_owned()), "and keeps the choice");
    rig.click("data-compare-table-select");
    assert_eq!(open_menu_pitch(rig.visual, "data-compare-table-select", 220.0, false, SELECT_ITEM_PITCH), Some(OpenMenu { rows: 2, cursor: Some(1) }));
    click_select_option(rig.visual, "data-compare-table-select", 22.0, 0);
    rig.wait("the other table to be read", |snapshot| snapshot.target_table.as_deref() == Some("extra") && snapshot.target_ready);
}

// ---- comparing --------------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn compare_reads_both_tables_on_sessions_of_their_own_and_lists_the_differences_by_status(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open_compared();
    let snapshot = rig.snapshot();
    let tally = snapshot.tally.unwrap();
    assert_eq!((tally.same, tally.different, tally.only_source, tally.only_target, tally.source_rows, tally.target_rows), (2, 1, 1, 1, 4, 4));
    assert_eq!(snapshot.mode_used, Some(Mode::Merge));
    assert!(!snapshot.fell_back);
    let found: Vec<(Status, String)> = snapshot.rows.iter().map(|row| (row.status, row.source.as_ref().or(row.target.as_ref()).unwrap()[0].clone().unwrap())).collect();
    assert_eq!(found, [(Status::Different, "2".to_owned()), (Status::OnlySource, "3".to_owned()), (Status::OnlyTarget, "4".to_owned())]);
    // A row of the grid shows the target's value then the source's where a cell differs.
    let state = rig.server.lock().unwrap();
    assert_eq!((state.feeds_opened, state.feeds_closed), (2, 2), "one session each, let go of when the run ends");
    assert!(state.asked.iter().all(|sql| sql.starts_with("SELECT \"id\", \"name\" FROM \"public\".\"orders\"") || sql.starts_with("SELECT \"id\", \"name\" FROM \"analytics\".\"orders\"")), "{:?}", state.asked);
    drop(state);
    for selector in ["data-compare-row-0", "data-compare-cell-0-1", "data-compare-cell-0-3", "data-compare-include-0", "data-compare-count", "data-compare-summary"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // The deletes are not in the script until they are checked.
    assert_eq!(snapshot.included, [0, 1]);
}

#[gpui::test]
fn the_chips_filter_the_grid_and_the_checkboxes_choose_the_rows_of_the_script(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open_compared();
    assert_eq!(rig.snapshot().shown, [0, 1, 2]);
    // Unchecking "Only in source" hides its row; the others stay.
    rig.click("data-compare-filter-1");
    assert_eq!(rig.snapshot().shown, [0, 2]);
    rig.click("data-compare-filter-1");
    assert_eq!(rig.snapshot().shown, [0, 1, 2]);
    // A row's own checkbox adds the delete of 4 to the script and removes it again.
    rig.click("data-compare-include-2");
    assert_eq!(rig.snapshot().included, [0, 1, 2]);
    rig.click("data-compare-include-2");
    assert_eq!(rig.snapshot().included, [0, 1]);
    rig.click("data-compare-none");
    assert!(rig.snapshot().included.is_empty());
    rig.click("data-compare-all");
    assert_eq!(rig.snapshot().included, [0, 1, 2]);
    // With nothing checked the actions are off.
    rig.click("data-compare-none");
    rig.click("data-compare-preview");
    assert!(rig.snapshot().script.is_none(), "Preview is disabled with nothing checked");
}

#[gpui::test]
fn the_script_follows_the_checkboxes_and_copy_hands_it_over(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open_compared();
    rig.click("data-compare-preview");
    rig.wait("the script to be built", |snapshot| snapshot.script.is_some());
    let script = rig.snapshot().script.unwrap().join("\n");
    assert_eq!(script, "UPDATE \"analytics\".\"orders\" SET \"name\" = 'b' WHERE \"id\" = 2;\nINSERT INTO \"analytics\".\"orders\" (\"id\", \"name\") VALUES\n  (3, 'c');");
    // Checking the delete of row 4 rebuilds the open preview.
    rig.click("data-compare-include-2");
    // The rebuild waits a moment for more clicks.
    rig.visual.executor().advance_clock(std::time::Duration::from_millis(300));
    rig.wait("the script to follow", |snapshot| snapshot.script.as_ref().is_some_and(|lines| lines.iter().any(|line| line.starts_with("DELETE"))));
    assert!(rig.snapshot().script.unwrap().contains(&"DELETE FROM \"analytics\".\"orders\" WHERE \"id\" = 4;".to_owned()));
    // The guard option adds the old value to the update.
    rig.click("data-compare-guard");
    rig.visual.executor().advance_clock(std::time::Duration::from_millis(300));
    rig.wait("the guarded script", |snapshot| snapshot.script.as_ref().is_some_and(|lines| lines.iter().any(|line| line.contains("AND \"name\" = 'B'"))));
    rig.click("data-compare-copy");
    rig.wait("the copy", |snapshot| snapshot.notice.is_some());
    let copied = rig.visual.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
    assert!(copied.starts_with("-- tablex data compare\n-- source: ") && copied.contains("UPDATE \"analytics\".\"orders\" SET \"name\" = 'b' WHERE \"id\" = 2 AND \"name\" = 'B';"), "{copied}");
}

#[gpui::test]
fn a_key_that_is_not_in_the_tables_and_a_bad_tolerance_are_said_and_nothing_is_read(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open();
    rig.pick_analytics();
    oa_type(rig.visual, "data-compare-key", "missing");
    rig.click("data-compare-run");
    let failed = rig.snapshot().failed.expect("the key is refused");
    assert!(failed.contains("missing"), "{failed}");
    oa_type(rig.visual, "data-compare-key", "id");
    oa_type(rig.visual, "data-compare-tolerance", "abc");
    rig.click("data-compare-run");
    assert!(rig.snapshot().failed.is_some_and(|message| message.contains("tolerance")), "{:?}", rig.snapshot().failed);
    assert_eq!(rig.server.lock().unwrap().feeds_opened, 0);
    // Columns left out and a tolerance are accepted; the name column left out leaves only the key: refused with why.
    oa_type(rig.visual, "data-compare-tolerance", "0.5");
    oa_type(rig.visual, "data-compare-ignore", "name");
    rig.click("data-compare-run");
    assert!(rig.snapshot().failed.is_some_and(|message| message.contains("besides the key")));
    dc_clear(rig.visual, "data-compare-ignore");
    rig.compare();
    assert!(rig.snapshot().ready);
}

#[gpui::test]
fn a_side_out_of_key_order_makes_automatic_mode_partition_and_merge_mode_refuse(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        state.tables.insert(("public".into(), "orders".into()), dc_rows(&[(3, Some("c")), (1, Some("a")), (5, Some("e")), (2, Some("b"))]));
        // A float key is paged by offset, in whatever order the server answers.
        state.key_type = Some("double precision");
    }
    rig.open();
    rig.pick_analytics();
    rig.compare();
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.mode_used, snapshot.fell_back), (Some(Mode::Partition), true), "{:?}", snapshot.failed);
    let tally = snapshot.tally.unwrap();
    assert_eq!((tally.same, tally.different, tally.only_source, tally.only_target), (2, 1, 1, 1));
    // The mode Select: choose Merge (the second option); the order that is not there is said.
    rig.click("data-compare-mode");
    assert_eq!(open_menu_pitch(rig.visual, "data-compare-mode", 150.0, false, SELECT_ITEM_PITCH).map(|menu| (menu.rows, menu.cursor)), Some((3, Some(0))));
    click_select_option(rig.visual, "data-compare-mode", 22.0, 1);
    assert_eq!(rig.snapshot().mode, Mode::Merge);
    assert!(rig.snapshot().stale, "the options changed since the grid was made");
    rig.compare();
    assert!(rig.snapshot().failed.is_some_and(|message| message.contains("order of its key")));
}

#[gpui::test]
fn cancel_stops_the_walk_lets_the_sessions_go_and_leaves_the_tab_usable(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        state.page = 1;
        state.delay_ms = 60;
    }
    rig.open();
    rig.pick_analytics();
    rig.click("data-compare-run");
    rig.wait("the walk to start", |snapshot| snapshot.running && snapshot.progress.is_some_and(|tally: Tally| tally.source_rows > 0));
    rig.click("data-compare-cancel");
    let snapshot = rig.snapshot();
    assert!(!snapshot.running, "{snapshot:?}");
    assert!(snapshot.tally.is_none(), "{snapshot:?}");
    assert!(snapshot.notice.as_ref().is_some_and(|(text, failed)| text.contains("Cancelled") && !failed), "{snapshot:?}");
    let server = rig.server.clone();
    wait_until(rig.visual, "the sessions to be let go", |_| {
        let state = server.lock().unwrap();
        state.feeds_closed == state.feeds_opened && state.feeds_opened == 2
    });
    let asked = server.lock().unwrap().asked.len();
    assert!(asked < 10, "stopped before the end: {asked}");
    // Compared again, to the end.
    server.lock().unwrap().delay_ms = 0;
    rig.compare();
    assert!(rig.snapshot().ready);
}

#[gpui::test]
fn closing_the_tab_cancels_a_compare_in_flight(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        state.page = 1;
        state.delay_ms = 25;
    }
    rig.open();
    rig.pick_analytics();
    rig.click("data-compare-run");
    rig.wait("the walk to start", |snapshot| snapshot.running);
    let tab = rig.app.read_with(rig.visual, |this, _| *this.data_compares.keys().next().unwrap());
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    assert!(rig.app.read_with(rig.visual, |this, _| this.data_compares.is_empty()));
    let server = rig.server.clone();
    wait_until(rig.visual, "the sessions to be let go", |_| {
        let state = server.lock().unwrap();
        state.feeds_closed == state.feeds_opened && state.feeds_opened == 2
    });
    assert!(server.lock().unwrap().asked.len() < 10, "nothing more was read");
}

// ---- Production -------------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_production_connection_asks_first(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.app.update(rig.visual, |this, _| {
        this.connection_policy.set_profile(OA_PG, engine_connect::profile::ConnectionProfile { type_id: engine_connect::profile::PRODUCTION.into(), ..Default::default() });
    });
    rig.open();
    rig.pick_analytics();
    rig.click("data-compare-run");
    assert!(rig.visual.debug_bounds("data-compare-confirm-subject").is_some(), "the confirmation is shown");
    assert!(rig.visual.debug_bounds("data-compare-confirm-run").is_some() && rig.visual.debug_bounds("data-compare-confirm-cancel").is_some());
    assert!(!rig.snapshot().running);
    assert_eq!(rig.server.lock().unwrap().feeds_opened, 0);
    rig.click("data-compare-confirm-cancel");
    assert!(rig.visual.debug_bounds("data-compare-confirm-subject").is_none());
    assert_eq!(rig.server.lock().unwrap().feeds_opened, 0, "declined: nothing was read");
    rig.click("data-compare-run");
    rig.click("data-compare-confirm-run");
    rig.wait("the compare to end", |snapshot| !snapshot.running && snapshot.ready);
    assert_eq!(rig.server.lock().unwrap().feeds_opened, 2);
}

// ---- Execute ----------------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn execute_hands_the_checked_rows_to_the_review_which_runs_them_in_one_transaction_and_only_on_apply(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open_compared();
    rig.click("data-compare-execute");
    wait_until(rig.visual, "the review to open", |visual| visual.debug_bounds("changes-apply").is_some());
    settle(rig.visual);
    // The review shows the statements of the checked rows, the update guarded by the target's old value.
    let script = oa_script(rig.visual);
    assert_eq!(
        script,
        "UPDATE \"analytics\".\"orders\" SET \"name\" = 'b' WHERE \"id\" = 2 AND \"name\" = 'B';\nINSERT INTO \"analytics\".\"orders\" (\"id\", \"name\") VALUES\n  (3, 'c');"
    );
    assert!(rig.ran.lock().unwrap().is_empty(), "nothing runs until Apply is pressed");
    assert!(rig.snapshot().stale, "what the grid says is out of date once the review is open");
    rig.click("changes-apply");
    oa_wait_host(&rig.app, rig.visual);
    let statements = rig.ran.lock().unwrap().clone();
    assert_eq!(statements.first().map(String::as_str), Some("BEGIN"), "{statements:?}");
    assert_eq!(statements.last().map(String::as_str), Some("COMMIT"), "{statements:?}");
    assert!(statements.iter().any(|sql| sql.starts_with("UPDATE \"analytics\".\"orders\"")) && statements.iter().any(|sql| sql.starts_with("INSERT INTO \"analytics\".\"orders\"")), "{statements:?}");
    assert!(rig.visual.debug_bounds("changes-subject").is_none(), "the dialog closed after the apply");
    // Both sides were only read.
    assert!(rig.server.lock().unwrap().asked.iter().all(|sql| sql.starts_with("SELECT")));
}

#[gpui::test]
fn execute_asks_for_the_understanding_of_deletes(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open_compared();
    rig.click("data-compare-include-2");
    rig.click("data-compare-execute");
    wait_until(rig.visual, "the review to open", |visual| visual.debug_bounds("changes-apply").is_some());
    settle(rig.visual);
    assert!(oa_script(rig.visual).contains("DELETE FROM \"analytics\".\"orders\" WHERE \"id\" = 4;"));
    // Rows are deleted: the review asks for an explicit acknowledgement before Apply runs anything.
    assert!(rig.visual.debug_bounds("changes-understood").is_some());
    rig.click("changes-apply");
    assert!(rig.ran.lock().unwrap().is_empty(), "not understood: nothing ran");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_host(&rig.app, rig.visual);
    assert!(rig.ran.lock().unwrap().iter().any(|sql| sql.starts_with("DELETE FROM \"analytics\".\"orders\"")));
}

#[gpui::test]
fn execute_is_refused_when_only_some_of_the_differences_are_kept_and_save_is_the_way(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    rig.open();
    rig.pick_analytics();
    let view = rig.view();
    view.update(rig.visual, |view, _| view.keep_at_most(1));
    rig.compare();
    let snapshot = rig.snapshot();
    assert!(snapshot.ready, "{:?}", snapshot.failed);
    // Three differences were found and one is kept: the others are only counted.
    assert_eq!((snapshot.tally.unwrap().differences(), snapshot.rows.len()), (3, 1));
    assert!(snapshot.truncated);
    assert_eq!(
        t!("data_compare.summary_truncated", kept = 1, total = 3, s = crate::i18n::inflect(3u64, "", "s"), cause = t!("data_compare.cut_rows")),
        "1 of 3 differences kept (the limit on rows); the rest are only counted. Save writes the whole script; Execute is not available."
    );
    // Execute would run a part of the script: it says so and opens nothing.
    rig.click("data-compare-execute");
    let notice = rig.snapshot().notice.expect("a refusal");
    assert!(notice.1 && notice.0.contains("Use Save"), "{notice:?}");
    assert!(rig.visual.debug_bounds("changes-apply").is_none(), "no review was opened");
    assert!(rig.ran.lock().unwrap().is_empty());
    // The text cap says its own cause.
    assert!(t!("data_compare.cut_bytes").contains("text"));
}

#[gpui::test]
fn a_long_line_of_the_script_scrolls_sideways_instead_of_being_cut_and_a_short_script_does_not(cx: &mut TestAppContext) {
    let mut rig = dc_rig(cx);
    // Key 2 is changed to a text of 900 characters: its UPDATE is one long line.
    let long = "x".repeat(900);
    rig.server.lock().unwrap().tables.insert(("public".into(), "orders".into()), vec![(1, Some("a".into())), (2, Some(long.clone())), (3, Some("c".into())), (5, Some("e".into()))]);
    rig.open_compared();
    rig.click("data-compare-preview");
    rig.wait("the script to be built", |snapshot| snapshot.script.is_some());
    settle(rig.visual);
    let snapshot = rig.snapshot();
    assert!(snapshot.script.as_ref().unwrap().iter().any(|line| line.contains(&long)), "the whole line is in the script");
    // The pane is as wide as that line (past the pane's own width), so it can be scrolled to its end.
    assert!(snapshot.script_overflow > 1_000.0, "the pane scrolls sideways: {}", snapshot.script_overflow);
    assert_eq!(snapshot.script_offset, 0.0);
    let view = rig.view();
    view.update(rig.visual, |view, cx| view.scroll_script_sideways(600.0, cx));
    settle(rig.visual);
    assert_eq!(rig.snapshot().script_offset, -600.0);
    assert!(rig.visual.debug_bounds("data-compare-script").is_some());
}
