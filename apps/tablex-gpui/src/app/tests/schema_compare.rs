// Schema Compare: the real tab, opened from the real navigator menu and the Go to Object dialog, over a scripted pair of schemas (a fake
// reader that answers the list and the descriptions from a state the tests change, and logs every call). The Select, the list, the
// checkboxes, the diff pane, the script and its actions are driven with real clicks; Execute is only ever checked up to the review
// dialog (the injected executor logs every statement a review would run: it stays empty until Apply is pressed there).

use crate::app::command_palette::StaticAction;
use crate::app::schema_compare::{InjectedReader, SchemaCompareView, SchemaReader, Snapshot};
use crate::sql_ddl::compare::Status;
use engine_driver_api::sql::{ConstraintKind, TableColumn, TableConstraint, TableForeignKey, TableIndex, TableProperties};

#[derive(Default)]
struct ScServer {
    /// `(name, is_view, description)` of each namespace, by schema name.
    schemas: std::collections::HashMap<String, Vec<(String, bool, TableProperties)>>,
    opened: usize,
    closed: usize,
    listed: usize,
    /// `schema.name` of every description asked for.
    described: Vec<String>,
    fail_on: Option<String>,
    /// A description waits here until it is cleared.
    hold: bool,
    /// The reader has the schema-wide properties listing, `bulk_page` objects a page (3 when 0).
    bulk: bool,
    bulk_page: usize,
    /// Pages asked for.
    bulk_pages: usize,
    /// Fails the page with this index; leaves these objects out of the pages.
    bulk_fail_at: Option<usize>,
    bulk_leave_out: Vec<String>,
    /// Sets this flag when the page with the index is asked for.
    cancel_at_page: Option<(usize, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
    /// Slept per request: a description is one, a page two (the names, then the rest at once).
    latency: std::time::Duration,
}

type ScState = std::sync::Arc<std::sync::Mutex<ScServer>>;

struct ScReader {
    state: ScState,
    schema: String,
}

impl SchemaReader for ScReader {
    fn list(&mut self) -> Result<Vec<(String, bool)>, String> {
        let mut state = self.state.lock().unwrap();
        state.listed += 1;
        Ok(state.schemas.get(&self.schema).map(|objects| objects.iter().map(|(name, view, _)| (name.clone(), *view)).collect()).unwrap_or_default())
    }

    fn describe_all(&mut self, page: &mut dyn FnMut(Vec<(String, TableProperties)>) -> bool) -> Result<(), String> {
        let (mut objects, size, latency) = {
            let state = self.state.lock().unwrap();
            if !state.bulk {
                return Ok(());
            }
            (state.schemas.get(&self.schema).cloned().unwrap_or_default(), if state.bulk_page == 0 { 3 } else { state.bulk_page }, state.latency)
        };
        // Binary name order, as the contract says.
        objects.sort_by(|a, b| a.0.cmp(&b.0));
        for (index, chunk) in objects.chunks(size).enumerate() {
            let items = {
                let mut state = self.state.lock().unwrap();
                if state.bulk_fail_at == Some(index) {
                    return Err("the page failed".into());
                }
                if let Some((at, flag)) = &state.cancel_at_page {
                    if *at == index {
                        flag.store(true, std::sync::atomic::Ordering::Release);
                    }
                }
                state.bulk_pages += 1;
                chunk.iter().filter(|(name, ..)| !state.bulk_leave_out.contains(name)).map(|(name, _, properties)| (name.clone(), properties.clone())).collect()
            };
            std::thread::sleep(latency * 2);
            if !page(items) {
                return Ok(());
            }
        }
        Ok(())
    }

    fn describe(&mut self, name: &str) -> Result<Option<TableProperties>, String> {
        std::thread::sleep(self.state.lock().unwrap().latency);
        loop {
            let mut state = self.state.lock().unwrap();
            if state.hold {
                drop(state);
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }
            state.described.push(format!("{}.{name}", self.schema));
            if state.fail_on.as_deref() == Some(name) {
                return Err(format!("permission denied for table {name}"));
            }
            return Ok(state.schemas.get(&self.schema).and_then(|objects| objects.iter().find(|(candidate, ..)| candidate == name)).map(|(_, _, properties)| properties.clone()));
        }
    }
}

impl Drop for ScReader {
    fn drop(&mut self) {
        self.state.lock().unwrap().closed += 1;
    }
}

fn sc_column(name: &str, data_type: &str, nullable: bool) -> TableColumn {
    TableColumn { name: name.into(), data_type: data_type.into(), nullable, ..TableColumn::default() }
}

fn sc_serial(name: &str, sequence: &str) -> TableColumn {
    let mut column = sc_column(name, "integer", false);
    column.default_expression = Some(format!("nextval('{sequence}'::regclass)"));
    column.auto_increment = Some(true);
    column.primary_key = true;
    column
}

fn sc_table(columns: Vec<TableColumn>, indexes: Vec<TableIndex>, foreign_keys: Vec<TableForeignKey>) -> TableProperties {
    let key: Vec<String> = columns.iter().filter(|column| column.primary_key).map(|column| column.name.clone()).collect();
    let keys = (!key.is_empty()).then(|| vec![TableConstraint { name: "pk".into(), kind: ConstraintKind::PrimaryKey, columns: key, definition: None }]);
    TableProperties { columns, keys, foreign_keys: Some(foreign_keys), indexes: Some(indexes), ..TableProperties::default() }
}

fn sc_view(sql: &str) -> TableProperties {
    TableProperties { ddl: Some(sql.into()), ..TableProperties::default() }
}

fn sc_index(name: &str, column: &str) -> TableIndex {
    TableIndex { name: name.into(), columns: vec![column.into()], unique: false, primary: false, method: Some("btree".into()), definition: None }
}

fn sc_fk(name: &str, column: &str, referenced: &str) -> TableForeignKey {
    TableForeignKey {
        name: name.into(),
        table: String::new(),
        columns: vec![column.into()],
        referenced_table: referenced.into(),
        referenced_columns: vec!["id".into()],
        on_update: Some("NO ACTION".into()),
        on_delete: Some("CASCADE".into()),
        definition: None,
    }
}

/// `public` is the source, `analytics` the target:
/// orders differs (a column added, one retyped, an index, a foreign key), customers is the same, `only_source` is new, `old_table` only
/// the target has, `v_totals` is a view that differs.
fn sc_server() -> ScState {
    let mut server = ScServer::default();
    server.schemas.insert(
        "public".into(),
        vec![
            ("customers".into(), false, sc_table(vec![sc_serial("id", "customers_id_seq"), sc_column("name", "text", true)], vec![], vec![])),
            (
                "orders".into(),
                false,
                sc_table(
                    vec![sc_serial("id", "orders_id_seq"), sc_column("note", "text", true), sc_column("customer_id", "integer", true), sc_column("placed", "date", true)],
                    vec![sc_index("orders_note", "note")],
                    vec![sc_fk("orders_customer_fk", "customer_id", "public.customers")],
                ),
            ),
            ("only_source".into(), false, sc_table(vec![sc_serial("id", "only_source_id_seq")], vec![], vec![])),
            ("v_totals".into(), true, sc_view("SELECT count(*) FROM public.orders")),
        ],
    );
    server.schemas.insert(
        "analytics".into(),
        vec![
            ("customers".into(), false, sc_table(vec![sc_serial("id", "other_seq"), sc_column("name", "text", true)], vec![], vec![])),
            (
                "old_table".into(),
                false,
                sc_table(vec![sc_serial("id", "old_table_id_seq")], vec![], vec![]),
            ),
            (
                "orders".into(),
                false,
                sc_table(vec![sc_serial("id", "orders_id_seq"), sc_column("note", "varchar(20)", true), sc_column("customer_id", "integer", true)], vec![], vec![]),
            ),
            ("v_totals".into(), true, sc_view("SELECT count(*) FROM analytics.orders WHERE true")),
        ],
    );
    std::sync::Arc::new(std::sync::Mutex::new(server))
}

fn sc_wire(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, server: &ScState) {
    let server = server.clone();
    app.update(visual, |this, _| {
        this.schema_compare_injected = Some(std::sync::Arc::new(move |namespace: &crate::app::data_transfer::Namespace| -> Box<dyn SchemaReader> {
            server.lock().unwrap().opened += 1;
            Box::new(ScReader { state: server.clone(), schema: namespace.schema.clone() })
        }) as std::sync::Arc<InjectedReader>);
    });
}

/// The row height of the small Selects of the tab.
const SC_ITEM_PITCH: f32 = SELECT_ITEM_PITCH;

fn sc_schema(name: &str) -> NavigatorNodeId {
    NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: name.into() }
}

pub(super) struct ScRig<'a> {
    pub(super) app: gpui::Entity<AppRoot>,
    pub(super) visual: &'a mut gpui::VisualTestContext,
    server: ScState,
    ran: PeLog,
}

/// The PostgreSQL fixture with a second PostgreSQL connection, and the fake reader wired in.
pub(super) fn sc_rig(cx: &mut TestAppContext) -> ScRig<'_> {
    let (app, visual, ran, _) = oa_pg(cx);
    let server = sc_server();
    sc_wire(&app, visual, &server);
    app.update(visual, |this, cx| {
        this.saved_connections.push(SavedConnection {
            id: uuid::Uuid::new_v4(),
            name: "Second fixture".into(),
            uri: "postgres://postgres@127.0.0.1:5432/warehouse".into(),
            kind: ConnectionKind::Postgres,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: None,
        });
        cx.notify();
    });
    settle(visual);
    ScRig { app, visual, server, ran }
}

impl ScRig<'_> {
    pub(super) fn view(&mut self) -> gpui::Entity<SchemaCompareView> {
        self.app.read_with(self.visual, |this, _| this.schema_compares.values().next().cloned().expect("a Schema Compare tab is open"))
    }

    pub(super) fn snapshot(&mut self) -> Snapshot {
        let view = self.view();
        view.read_with(self.visual, |view, cx| view.snapshot(cx))
    }

    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    /// Opens the tab from the schema's own menu entry, picking the second schema in the Go to Object dialog.
    pub(super) fn open_from_menu(&mut self, source: &str, target: &str) {
        oa_menu_on(&self.app, self.visual, &sc_schema(source), "object-menu-compare-schema-with");
        assert!(palette_is_open(self.visual), "the dialog opens to pick the second schema");
        self.visual.simulate_input(target);
        settle(self.visual);
        let rows = goto_rows(&self.app, self.visual);
        let at = rows.iter().position(|(badge, title, _)| *badge == "Schema" && title == target).unwrap_or_else(|| panic!("a Schema row {target} in {rows:?}"));
        for _ in 0..at {
            self.visual.simulate_keystrokes("down");
        }
        self.visual.simulate_keystrokes("enter");
        settle(self.visual);
    }

    fn compare(&mut self) {
        self.click("schema-compare-run");
        let view = self.view();
        wait_until(self.visual, "the compare to end", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).reading));
        settle(self.visual);
    }

    fn open_compared(&mut self) {
        self.open_from_menu("public", "analytics");
        self.compare();
        assert!(self.snapshot().ready, "{:?}", self.snapshot().failed);
    }

    fn row_of(&mut self, name: &str) -> usize {
        self.snapshot().shown.iter().position(|shown| shown == name).unwrap_or_else(|| panic!("{name} is shown"))
    }

    fn select(&mut self, name: &str) {
        let row = self.row_of(name);
        let selector: &'static str = Box::leak(format!("schema-compare-cell-{row}-3").into_boxed_str());
        self.click(selector);
    }
}

// ---- offering it -----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_schema_menu_offers_the_compare_and_the_dialog_picks_the_second_schema(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_from_menu("public", "analytics");
    let (kind, connection) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.connection_id.clone())
    });
    assert_eq!((kind, connection.as_str()), (TabKind::SchemaCompare, OA_PG));
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.target.as_ref().map(|target| (target.connection.as_str(), target.database.as_str(), target.schema.as_str())), Some((OA_PG, "warehouse", "analytics")));
    for selector in ["schema-compare-view", "schema-compare-source", "schema-compare-connection", "schema-compare-namespace", "schema-compare-run", "schema-compare-cancel", "schema-compare-table", "schema-compare-preview", "schema-compare-execute"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // Nothing is read until Compare is pressed.
    assert_eq!(rig.server.lock().unwrap().opened, 0);
    // The tab has a palette command of its own, and a database of PostgreSQL has no entry (its schemas do).
    assert!(!rig.app.read_with(rig.visual, |this, _| this.object_menu_items(&NavigatorNodeId::Database { connection: OA_PG.into(), database: "warehouse".into() }).iter().any(|item| matches!(item, crate::app::object_actions::ObjectMenuItem::CompareSchemaWith))));
    assert!(!rig.app.read_with(rig.visual, |this, _| this.schema_compare_supported(crate::ui_fixture::MONGO_ID)));
}

#[gpui::test]
fn two_selected_schemas_compare_and_the_palette_command_opens_the_selected_one(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.app.update(rig.visual, |this, _| {
        this.navigator.select_visible(&sc_schema("analytics"), false, false);
        this.navigator.select_visible(&sc_schema("public"), true, false);
        assert!(this.schema_compare_pair(&sc_schema("public")).is_some());
        assert!(this.object_menu_items(&sc_schema("public")).contains(&crate::app::object_actions::ObjectMenuItem::CompareSchemas));
        assert!(!this.object_menu_items(&sc_schema("public")).contains(&crate::app::object_actions::ObjectMenuItem::CompareSchemaWith));
    });
    oa_menu_on(&rig.app, rig.visual, &sc_schema("public"), "object-menu-compare-schemas");
    let snapshot = rig.snapshot();
    assert!(snapshot.target.is_some_and(|target| target.schema == "analytics" || target.schema == "public"));
    // The palette: the schema selected in the navigator.
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tabs().iter().map(|tab| tab.id).collect::<Vec<_>>().into_iter().for_each(|id| this.close_tab(id, cx));
        this.navigator.select(sc_schema("public"));
    });
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::SchemaCompare.run(this, window, cx)));
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().kind), TabKind::SchemaCompare);
}

// ---- the target selects ------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_target_selects_open_list_their_options_apply_a_choice_close_and_reopen_on_it(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_from_menu("public", "analytics");
    let before = rig.snapshot();
    assert_eq!(before.namespaces, ["warehouse.analytics", "reporting.public"], "the source itself is not a target");
    assert!(before.connections.len() >= 2 && before.connections.iter().any(|name| name == "Second fixture"), "{:?}", before.connections);
    // The schema Select: a click opens it, its options are listed with the current one under the cursor.
    rig.click("schema-compare-namespace");
    let menu = open_menu_pitch(rig.visual, "schema-compare-namespace", 220.0, false, SC_ITEM_PITCH);
    assert_eq!(menu, Some(OpenMenu { rows: 2, cursor: Some(0) }), "two options, the target's under the cursor");
    // Choosing the other one changes the model and closes the menu.
    click_select_option(rig.visual, "schema-compare-namespace", 22.0, 1);
    assert_eq!(rig.snapshot().target.map(|target| (target.database, target.schema)), Some(("reporting".to_owned(), "public".to_owned())));
    assert_eq!(open_menu_pitch(rig.visual, "schema-compare-namespace", 220.0, false, SC_ITEM_PITCH), None, "choosing closes the menu");
    // Reopened, the cursor is on the choice; Escape closes it and keeps it.
    rig.click("schema-compare-namespace");
    assert_eq!(open_menu_pitch(rig.visual, "schema-compare-namespace", 220.0, false, SC_ITEM_PITCH), Some(OpenMenu { rows: 2, cursor: Some(1) }));
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert_eq!(open_menu_pitch(rig.visual, "schema-compare-namespace", 220.0, false, SC_ITEM_PITCH), None, "Escape closes it");
    assert_eq!(rig.snapshot().target.map(|target| target.database), Some("reporting".to_owned()), "and keeps the choice");
    // The connection Select lists the connections of the same kind; choosing another one lists its schemas (none are loaded for it).
    rig.click("schema-compare-connection");
    let rows = open_menu_pitch(rig.visual, "schema-compare-connection", 200.0, false, SC_ITEM_PITCH).map(|menu| menu.rows);
    assert_eq!(rows, Some(before.connections.len()), "{:?}", before.connections);
    let second = before.connections.iter().position(|name| name == "Second fixture").unwrap();
    click_select_option(rig.visual, "schema-compare-connection", 22.0, second);
    let after = rig.snapshot();
    assert!(after.namespaces.is_empty() && after.target.is_none(), "{after:?}");
    // Nothing to compare with: Compare is off.
    assert!(!rig.app.read_with(rig.visual, |this, _| this.schema_compares.is_empty()));
    rig.click("schema-compare-run");
    assert_eq!(rig.server.lock().unwrap().opened, 0, "a disabled Compare reads nothing");
}

// ---- comparing ---------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn compare_reads_both_schemas_on_sessions_of_their_own_and_lists_the_objects_by_status(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_compared();
    let snapshot = rig.snapshot();
    let order: Vec<(&str, Status)> = snapshot.objects.iter().map(|(name, status)| (name.as_str(), *status)).collect();
    assert_eq!(
        order,
        [("only_source", Status::OnlySource), ("old_table", Status::OnlyTarget), ("orders", Status::Different), ("v_totals", Status::Different), ("customers", Status::Identical)]
    );
    // Identical objects are hidden until asked for; the sessions are gone when the read ends.
    assert_eq!(snapshot.shown, ["only_source", "old_table", "orders", "v_totals"]);
    // What is checked at first: the differences, and a drop only when it was asked for.
    assert_eq!(snapshot.included, ["only_source", "orders", "v_totals"]);
    let state = rig.server.lock().unwrap();
    assert_eq!((state.opened, state.closed), (2, 2), "one session per side, both let go");
    // The target is described only where the source has the table: `old_table` stays a name.
    assert!(state.described.contains(&"analytics.orders".to_owned()) && !state.described.contains(&"analytics.old_table".to_owned()), "{:?}", state.described);
    drop(state);
    for row in 0..4 {
        let selector: &'static str = Box::leak(format!("schema-compare-row-{row}").into_boxed_str());
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // The filters: identical shows the fifth row; clearing a status hides its rows.
    rig.click("schema-compare-filter-3");
    assert_eq!(rig.snapshot().shown.len(), 5);
    rig.click("schema-compare-filter-0");
    assert_eq!(rig.snapshot().shown, ["old_table", "orders", "v_totals", "customers"]);
    rig.click("schema-compare-filter-0");
    rig.click("schema-compare-filter-3");
    assert_eq!(rig.snapshot().shown.len(), 4);
}

#[gpui::test]
fn the_options_decide_what_is_read_and_compared_and_are_remembered(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_from_menu("public", "analytics");
    // Views off: they are neither listed nor described.
    rig.click("schema-compare-opt-views");
    rig.click("schema-compare-opt-drop");
    rig.compare();
    let snapshot = rig.snapshot();
    assert!(!snapshot.objects.iter().any(|(name, _)| name == "v_totals"), "{:?}", snapshot.objects);
    assert!(!rig.server.lock().unwrap().described.iter().any(|name| name.ends_with("v_totals")));
    // Dropping what only the target has is on: the table is checked, and the script drops it.
    assert!(snapshot.included.contains(&"old_table".to_owned()), "{:?}", snapshot.included);
    rig.click("schema-compare-preview");
    assert!(rig.snapshot().script.unwrap().contains("DROP TABLE \"analytics\".\"old_table\""));
    // A changed option is not applied to a list made without it: the tab says so and the script actions wait for a new compare.
    rig.click("schema-compare-opt-indexes");
    let stale = rig.snapshot();
    assert!(stale.stale && !stale.options.indexes);
    rig.click("schema-compare-preview");
    assert!(rig.visual.debug_bounds("schema-compare-message").is_some());
    // The next tab starts with the options of the last compare.
    let tab = rig.app.read_with(rig.visual, |this, _| *this.schema_compares.keys().next().unwrap());
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    rig.open_from_menu("public", "analytics");
    let options = rig.snapshot().options;
    assert!(!options.views && options.drop_target_only && options.indexes, "{options:?}");
}

#[gpui::test]
fn clicking_an_object_shows_the_two_definitions_as_a_diff_and_its_differences(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_compared();
    rig.select("orders");
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.selected.as_deref(), Some("orders"));
    assert!(snapshot.has_diff);
    for selector in ["schema-compare-diff", "schema-compare-items"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // An object only the target has has no source to set against it, and says so.
    rig.select("old_table");
    let snapshot = rig.snapshot();
    assert!(!snapshot.has_diff && snapshot.diff_note.as_deref().is_some_and(|note| note.contains("only in the target")), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("schema-compare-diff-note").is_some());
    // A table that is new has only the source's definition.
    rig.select("only_source");
    assert!(rig.snapshot().has_diff);
    // An identical one (shown on request) has the same definition on both sides.
    rig.click("schema-compare-filter-3");
    rig.select("customers");
    let snapshot = rig.snapshot();
    assert!(!snapshot.has_diff && snapshot.diff_note.as_deref().is_some_and(|note| note.contains("same")), "{snapshot:?}");
}

#[gpui::test]
fn the_checkboxes_decide_what_is_in_the_script(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_compared();
    assert_eq!(rig.snapshot().included, ["only_source", "orders", "v_totals"]);
    // The first row's checkbox: a real click on it.
    rig.click("schema-compare-include-0");
    assert_eq!(rig.snapshot().included, ["orders", "v_totals"]);
    rig.click("schema-compare-none");
    assert!(rig.snapshot().included.is_empty());
    rig.click("schema-compare-all");
    assert_eq!(rig.snapshot().included, ["only_source", "old_table", "orders", "v_totals"]);
    // Preview follows the boxes.
    rig.click("schema-compare-preview");
    let script = rig.snapshot().script.unwrap();
    assert!(script.contains("CREATE TABLE \"analytics\".\"only_source\"") && !script.contains("old_table"), "everything checked; a drop is not asked for: {script}");
    // The open preview is rebuilt on a worker thread once the clicks have stopped.
    rig.click("schema-compare-none");
    rig.visual.executor().advance_clock(std::time::Duration::from_millis(300));
    let view = rig.view();
    wait_until(rig.visual, "the preview to follow the boxes", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).script.is_some_and(|script| !script.contains("CREATE TABLE"))));
}

// ---- the script ----------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn preview_shows_the_script_and_open_in_editor_copy_execute_hand_it_over_without_running_anything(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_compared();
    rig.click("schema-compare-preview");
    let script = rig.snapshot().script.expect("the script is shown");
    assert!(rig.visual.debug_bounds("schema-compare-script").is_some());
    assert!(script.starts_with("-- tablex schema compare"), "{script}");
    assert!(script.contains("\nBEGIN;\n") && script.trim_end().ends_with("COMMIT;"), "{script}");
    // A new table with a serial column (not the source's sequence), a column added, one retyped, an index and a foreign key.
    for wanted in [
        "CREATE TABLE \"analytics\".\"only_source\"",
        "\"id\" serial NOT NULL",
        "ALTER TABLE \"analytics\".\"orders\" ADD COLUMN \"placed\" date",
        "ALTER COLUMN \"note\" TYPE text",
        "CREATE INDEX \"orders_note\" ON \"analytics\".\"orders\" (\"note\")",
        "ADD CONSTRAINT \"orders_customer_fk\" FOREIGN KEY (\"customer_id\") REFERENCES \"analytics\".\"customers\" (\"id\")",
        "-- NOT GENERATED: view v_totals (review manually)",
    ] {
        assert!(script.contains(wanted), "{wanted} in\n{script}");
    }
    assert!(!script.contains("old_table"), "a drop is not part of it unless asked for");
    // Copy.
    rig.click("schema-compare-copy");
    assert_eq!(rig.visual.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(script.as_str()));
    // Open in editor: a new SQL tab on the target, with the script, not run.
    let tabs = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len());
    rig.click("schema-compare-editor");
    rig.app.read_with(rig.visual, |this, _| {
        assert_eq!(this.workspace.tabs().len(), tabs + 1);
        let tab = this.workspace.active_tab().unwrap();
        assert_eq!((tab.kind, tab.connection_id.as_str(), tab.schema.as_deref()), (TabKind::Query, OA_PG, Some("analytics")));
        assert_eq!(tab.sql, script);
    });
    // Execute: the structure editor's review of the target, with the statements; nothing ran, and nothing runs until Apply there.
    let compare = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::SchemaCompare).unwrap().id);
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(compare, cx));
    settle(rig.visual);
    rig.click("schema-compare-execute");
    assert!(rig.app.read_with(rig.visual, |this, _| this.object_action.is_some()), "the review opened");
    let reviewed = oa_script(rig.visual);
    assert!(reviewed.contains("CREATE TABLE \"analytics\".\"only_source\""), "{reviewed}");
    assert!(!reviewed.contains("NOT GENERATED"), "only what became SQL is handed over: {reviewed}");
    assert!(rig.ran.lock().unwrap().is_empty(), "nothing ran: {:?}", rig.ran.lock().unwrap());
    assert_eq!(rig.server.lock().unwrap().opened, 2, "no further session was opened for any of it");
}

// ---- cancelling and failing ----------------------------------------------------------------------------------------------------

#[gpui::test]
fn cancel_stops_the_read_between_two_calls_and_lets_go_of_the_sessions(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_from_menu("public", "analytics");
    rig.server.lock().unwrap().hold = true;
    rig.click("schema-compare-run");
    let view = rig.view();
    wait_until(rig.visual, "the read to start", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).progress.is_some_and(|progress| progress.total == 4)));
    assert!(rig.visual.debug_bounds("schema-compare-progress").is_some());
    assert!(rig.snapshot().reading);
    rig.click("schema-compare-cancel");
    let snapshot = rig.snapshot();
    assert!(!snapshot.reading && snapshot.objects.is_empty(), "{snapshot:?}");
    assert!(snapshot.notice.is_some_and(|(text, failed)| text.contains("Cancelled") && !failed));
    // The description that was waiting finishes; the read does not go on, and its session is let go.
    rig.server.lock().unwrap().hold = false;
    let server = rig.server.clone();
    wait_until(rig.visual, "the session to be let go", |_| server.lock().unwrap().closed == 1);
    let state = rig.server.lock().unwrap();
    assert!(state.described.len() <= 1, "{:?}", state.described);
    assert_eq!(state.opened, 1, "the target was never opened");
}

#[gpui::test]
fn a_failed_read_says_why_and_a_closed_tab_stops_the_read(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_from_menu("public", "analytics");
    rig.server.lock().unwrap().fail_on = Some("orders".into());
    rig.compare();
    let snapshot = rig.snapshot();
    assert!(snapshot.failed.as_deref().is_some_and(|text| text.contains("orders") && text.contains("permission denied")), "{snapshot:?}");
    assert!(rig.visual.debug_bounds("schema-compare-message").is_some());
    {
        let state = rig.server.lock().unwrap();
        assert_eq!((state.opened, state.closed), (1, 1), "the session is let go on a failure");
    }
    // Closing the tab drops the view, and with it a read that is still running.
    rig.server.lock().unwrap().fail_on = None;
    rig.server.lock().unwrap().hold = true;
    rig.click("schema-compare-run");
    let tab = rig.app.read_with(rig.visual, |this, _| *this.schema_compares.keys().next().unwrap());
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab, cx));
    assert!(rig.app.read_with(rig.visual, |this, _| this.schema_compares.is_empty()));
    rig.server.lock().unwrap().hold = false;
    let server = rig.server.clone();
    wait_until(rig.visual, "the sessions to be let go", |_| {
        let state = server.lock().unwrap();
        state.closed == state.opened
    });
}

// ---- many objects ------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_schema_of_thousands_of_tables_draws_only_the_rows_in_view(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        let tables = (0..3000).map(|n| (format!("table_{n:04}"), false, sc_table(vec![sc_serial("id", "s_seq"), sc_column("name", "text", true)], vec![], vec![]))).collect();
        state.schemas.insert("public".into(), tables);
        state.schemas.insert("analytics".into(), Vec::new());
    }
    rig.open_compared();
    assert_eq!(rig.snapshot().shown.len(), 3000);
    assert!(rig.visual.debug_bounds("schema-compare-cell-0-3").is_some());
    assert!(rig.visual.debug_bounds("schema-compare-cell-2000-3").is_none(), "a row far out of view is not built");
    rig.click("schema-compare-preview");
    let script = rig.snapshot().script.unwrap();
    assert_eq!(script.matches("CREATE TABLE").count(), 3000);
}

// ---- the review's findings --------------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_changed_target_schema_makes_the_result_stale_and_nothing_acts_on_it_until_compared_again(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_compared();
    assert!(!rig.snapshot().stale);
    rig.click("schema-compare-namespace");
    click_select_option(rig.visual, "schema-compare-namespace", 22.0, 1);
    assert!(rig.snapshot().stale, "another target: the list was made for the first");
    let tabs = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len());
    for selector in ["schema-compare-preview", "schema-compare-execute", "schema-compare-editor", "schema-compare-copy"] {
        rig.click(selector);
    }
    assert!(rig.snapshot().script.is_none());
    assert!(rig.app.read_with(rig.visual, |this, _| this.object_action.is_none() && this.workspace.tabs().len() == tabs), "nothing was opened");
    // Compared again, it is the new target's: the script's header and its statements name it.
    rig.compare();
    assert!(!rig.snapshot().stale);
    // Both schemas are named `public` for the fake server, so everything is identical: shown and checked on request.
    rig.click("schema-compare-filter-3");
    rig.click("schema-compare-all");
    rig.click("schema-compare-preview");
    let script = rig.snapshot().script.expect("the script is shown");
    assert!(script.contains("-- Target: ") && script.contains("reporting.public"), "{script}");
}

#[gpui::test]
fn execute_opens_the_review_once_and_the_result_is_stale_after_it(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    rig.open_compared();
    rig.click("schema-compare-execute");
    assert!(rig.app.read_with(rig.visual, |this, _| this.object_action.is_some()));
    assert!(rig.snapshot().stale, "the review changes the target: the list is out of date");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    rig.app.update(rig.visual, |this, _| this.object_action = None);
    rig.click("schema-compare-execute");
    assert!(rig.app.read_with(rig.visual, |this, _| this.object_action.is_none()), "a second Execute does not open a second review");
    assert!(rig.ran.lock().unwrap().is_empty());
}

#[gpui::test]
fn execute_obeys_the_target_connections_production_and_read_only_gates(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let mut rig = sc_rig(cx);
    publish_types(&rig.app, rig.visual, false);
    give_profile(&rig.app, rig.visual, OA_PG, typed(PRODUCTION));
    rig.open_compared();
    rig.click("schema-compare-execute");
    assert!(rig.visual.debug_bounds("changes-confirm").is_some(), "Production asks for its confirmation");
    if rig.visual.debug_bounds("changes-understood").is_some() {
        rig.click("changes-understood");
    }
    rig.click("changes-apply");
    assert!(rig.ran.lock().unwrap().is_empty(), "without the confirmation nothing runs");
    rig.click("changes-confirm");
    rig.click("changes-apply");
    oa_wait_host(&rig.app, rig.visual);
    assert!(rig.ran.lock().unwrap().iter().any(|sql| sql.starts_with("CREATE TABLE")), "{:?}", rig.ran.lock().unwrap());
    // The connection read-only: the review says why and refuses, whatever is ticked.
    rig.ran.lock().unwrap().clear();
    publish_types(&rig.app, rig.visual, true);
    rig.compare();
    rig.click("schema-compare-execute");
    assert!(rig.visual.debug_bounds("changes-disabled").is_some(), "the read-only reason is shown");
    if rig.visual.debug_bounds("changes-understood").is_some() {
        rig.click("changes-understood");
    }
    rig.click("changes-confirm");
    rig.click("changes-apply");
    assert!(rig.ran.lock().unwrap().is_empty(), "a read-only connection refuses");
}

#[gpui::test]
fn a_narrowing_change_is_marked_left_unchecked_and_reviewed_as_destructive(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        let notes = |width: &str| vec![("notes".to_owned(), false, sc_table(vec![sc_serial("id", "notes_seq"), sc_column("body", width, true)], vec![], vec![]))];
        state.schemas.insert("public".into(), notes("character varying(50)"));
        state.schemas.insert("analytics".into(), notes("character varying(255)"));
    }
    rig.open_compared();
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.risky.as_slice(), snapshot.shown.as_slice()), (["notes".to_owned()].as_slice(), ["notes".to_owned()].as_slice()));
    assert!(snapshot.included.is_empty(), "a change that may lose data is not checked by default: {:?}", snapshot.included);
    // Checked by hand, it goes to the review as destructive: its own acknowledgement.
    rig.click("schema-compare-include-0");
    rig.click("schema-compare-preview");
    let script = rig.snapshot().script.unwrap();
    assert!(script.contains("-- Destructive changes:") && script.contains("not a pure widening"), "{script}");
    rig.click("schema-compare-execute");
    assert!(rig.visual.debug_bounds("changes-understood").is_some(), "the review asks for the destructive acknowledgement");
    assert!(rig.ran.lock().unwrap().is_empty());
}

#[test]
fn two_databases_of_one_sqlite_connection_are_refused_and_other_pairs_are_not() {
    use crate::app::data_transfer::Namespace;
    use crate::app::schema_compare::compare_refusal;
    let namespace = |connection: &str, database: &str| Namespace { connection: connection.into(), database: database.into(), schema: "main".into() };
    assert!(compare_refusal(&namespace("a", "x"), ConnectionKind::Sqlite, &namespace("a", "y"), ConnectionKind::Sqlite).is_some_and(|text| text.contains("SQLite")));
    assert!(compare_refusal(&namespace("a", "x"), ConnectionKind::Sqlite, &namespace("b", "x"), ConnectionKind::Sqlite).is_none(), "two files are two connections");
    assert!(compare_refusal(&namespace("a", "x"), ConnectionKind::Postgres, &namespace("a", "y"), ConnectionKind::Postgres).is_none());
    assert!(compare_refusal(&namespace("a", "x"), ConnectionKind::Mysql, &namespace("b", "x"), ConnectionKind::Mariadb).is_none());
    assert!(compare_refusal(&namespace("a", "x"), ConnectionKind::Postgres, &namespace("b", "x"), ConnectionKind::Mysql).is_some());
}

#[gpui::test]
fn the_sqlite_fixture_offers_no_second_database_of_its_own_connection(cx: &mut TestAppContext) {
    use crate::app::data_transfer::Namespace;
    let mut rig = sc_rig(cx);
    let source = Namespace { connection: crate::ui_fixture::SQLITE_ID.into(), database: "main".into(), schema: "main".into() };
    let namespaces = rig.app.read_with(rig.visual, |this, _| this.schema_compare_namespaces(crate::ui_fixture::SQLITE_ID, &source));
    assert!(namespaces.is_empty(), "{namespaces:?}");
    let tabs = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len());
    let target = Namespace { database: "attached".into(), ..source.clone() };
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_schema_compare(source, Some(target), window, cx)));
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len()), tabs + 1, "the tab opens");
    assert!(rig.snapshot().target.is_none(), "without that target");
    assert!(rig.app.read_with(rig.visual, |this, _| this.sidebar.notice.clone()).is_some_and(|text| text.contains("SQLite")));
}

#[gpui::test]
fn the_filter_row_keeps_select_all_and_none_inside_the_window_in_vietnamese(cx: &mut TestAppContext) {
    let mut rig = sc_rig(cx);
    crate::i18n::set(crate::i18n::Locale::Vi);
    rig.visual.simulate_resize(gpui::size(gpui::px(1000.0), gpui::px(700.0)));
    rig.open_compared();
    settle(rig.visual);
    let window = rig.visual.update(|window, _| window.viewport_size());
    for selector in ["schema-compare-count", "schema-compare-all", "schema-compare-none"] {
        let bounds = rig.visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is rendered"));
        assert!(bounds.right() <= window.width && bounds.bottom() <= window.height, "{selector} stays in the window: {bounds:?} in {window:?}");
    }
    crate::i18n::set(crate::i18n::Locale::En);
}

// ---- the schema-wide read ----------------------------------------------------------------------------------------------------

/// `public` with `tables` tables (each with columns, an index and a foreign key) and `views` views; `analytics` is empty.
fn sc_wide(tables: usize, views: usize) -> ScState {
    let state = sc_server();
    {
        let mut server = state.lock().unwrap();
        let mut objects: Vec<(String, bool, TableProperties)> = (0..tables)
            .map(|n| {
                let columns = vec![sc_serial("id", &format!("t{n}_seq")), sc_column("name", "text", true), sc_column(&format!("c{n}"), "integer", n % 2 == 0)];
                (format!("table_{n:04}"), false, sc_table(columns, vec![sc_index(&format!("t{n}_name"), "name")], vec![sc_fk(&format!("t{n}_fk"), "name", "public.table_0000")]))
            })
            .collect();
        objects.extend((0..views).map(|n| (format!("view_{n:02}"), true, sc_view(&format!("SELECT {n}")))));
        server.schemas.insert("public".into(), objects);
        server.schemas.insert("analytics".into(), Vec::new());
    }
    state
}

type ScRead = Result<crate::sql_ddl::compare::SchemaSnapshot, crate::app::schema_compare::read::ReadFail>;

/// One side as a tab reads it: the snapshot and the `(done, total)` it reported.
fn sc_read_side(state: &ScState, only: Option<&[&str]>, cancel: &std::sync::atomic::AtomicBool) -> (ScRead, Vec<(usize, usize)>) {
    let namespace = crate::app::data_transfer::Namespace { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() };
    let rules = crate::sql_ddl::NameRules { ignore_case: false };
    let mut reader = ScReader { state: state.clone(), schema: "public".into() };
    let mut progress = Vec::new();
    let result = crate::app::schema_compare::read::read_side(
        &mut reader,
        crate::connections::ConnectionKind::Postgres,
        &namespace,
        only.map(|names| (names, rules)),
        rules,
        &crate::sql_ddl::compare::CompareOptions::default(),
        cancel,
        &mut |done, total| progress.push((done, total)),
    );
    (result, progress)
}

fn sc_reset(state: &ScState, bulk: bool) {
    let mut server = state.lock().unwrap();
    server.described.clear();
    server.bulk_pages = 0;
    server.bulk = bulk;
}

#[test]
fn a_bulk_read_gives_the_snapshot_the_per_table_reads_give_in_a_few_requests() {
    let state = sc_wide(120, 3);
    let idle = std::sync::atomic::AtomicBool::new(false);
    state.lock().unwrap().bulk_page = 50;
    sc_reset(&state, false);
    let (one_by_one, one_progress) = sc_read_side(&state, None, &idle);
    let (single, single_progress) = (one_by_one.expect("per-table read"), one_progress);
    assert_eq!(state.lock().unwrap().described.len(), 123, "a description per object");
    assert_eq!(single.objects.len(), 123);

    sc_reset(&state, true);
    let (bulk, progress) = sc_read_side(&state, None, &idle);
    assert_eq!(bulk.expect("bulk read"), single, "the same snapshot");
    {
        let server = state.lock().unwrap();
        assert!(server.described.is_empty(), "nothing is described on its own: {:?}", server.described);
        assert_eq!(server.bulk_pages, 3, "123 objects, 50 a page");
    }
    // Progress starts at 0 of the total, never goes back and ends at the total, as the per-table read's does.
    assert_eq!(progress.first(), Some(&(0, 123)));
    assert_eq!(progress.last(), Some(&(123, 123)));
    assert!(progress.windows(2).all(|pair| pair[0].0 <= pair[1].0 && pair[0].1 == pair[1].1), "{progress:?}");
    assert_eq!(single_progress.last(), Some(&(123, 123)));

    // The target of a few tables in a large schema is described one by one; of many, a page at a time.
    let few: Vec<String> = (0..4).map(|n| format!("table_{n:04}")).collect();
    let few: Vec<&str> = few.iter().map(String::as_str).collect();
    sc_reset(&state, true);
    let (target, _) = sc_read_side(&state, Some(&few), &idle);
    let target = target.expect("target read");
    assert_eq!(state.lock().unwrap().described.len(), 4);
    assert_eq!(state.lock().unwrap().bulk_pages, 0);
    assert_eq!(target.objects.values().filter(|object| object.properties.is_some()).count(), 4);
    let many: Vec<String> = (0..40).map(|n| format!("table_{n:04}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    sc_reset(&state, true);
    let (target, _) = sc_read_side(&state, Some(&many), &idle);
    assert_eq!(target.expect("target read").objects.values().filter(|object| object.properties.is_some()).count(), 40);
    assert!(state.lock().unwrap().described.is_empty());
    assert_eq!(state.lock().unwrap().bulk_pages, 3, "the pages are read whole, the others dropped");
}

#[test]
fn what_no_page_had_is_described_one_by_one_and_a_failed_page_only_costs_the_requests_it_saved() {
    let state = sc_wide(30, 2);
    let idle = std::sync::atomic::AtomicBool::new(false);
    sc_reset(&state, false);
    let (expected, _) = sc_read_side(&state, None, &idle);
    let expected = expected.expect("per-table read");

    {
        let mut server = state.lock().unwrap();
        server.bulk_leave_out = vec!["table_0004".into(), "view_01".into()];
    }
    sc_reset(&state, true);
    let (got, _) = sc_read_side(&state, None, &idle);
    assert_eq!(got.expect("bulk read"), expected);
    assert_eq!(state.lock().unwrap().described, ["public.table_0004", "public.view_01"], "only what the pages left out");

    // The fourth page fails: its objects and the later ones are described one by one, and the result is the same.
    {
        let mut server = state.lock().unwrap();
        server.bulk_leave_out.clear();
        server.bulk_fail_at = Some(3);
    }
    sc_reset(&state, true);
    let (got, _) = sc_read_side(&state, None, &idle);
    assert_eq!(got.expect("bulk read with a failed page"), expected);
    let server = state.lock().unwrap();
    assert_eq!(server.bulk_pages, 3);
    assert_eq!(server.described.len(), 32 - 9, "the objects of pages 3 and on");
}

#[test]
fn cancelling_between_two_pages_stops_a_bulk_read() {
    let state = sc_wide(60, 0);
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    state.lock().unwrap().cancel_at_page = Some((2, cancel.clone()));
    sc_reset(&state, true);
    let (result, _) = sc_read_side(&state, None, &cancel);
    assert_eq!(result.unwrap_err(), crate::app::schema_compare::read::ReadFail::Cancelled);
    let server = state.lock().unwrap();
    assert_eq!(server.bulk_pages, 3, "no page after the one that was cancelled");
    assert!(server.described.is_empty(), "and nothing one by one: {:?}", server.described);
}

/// Round trips and wall time for a schema of 200 tables and 5 views at 4 ms a request: the numbers of the 0.1.14 notes. On demand:
/// `cargo test -p tablex-gpui schema_wide_read_cost -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, on demand"]
fn schema_wide_read_cost() {
    let state = sc_wide(200, 5);
    state.lock().unwrap().latency = std::time::Duration::from_millis(4);
    state.lock().unwrap().bulk_page = 50;
    let idle = std::sync::atomic::AtomicBool::new(false);
    for bulk in [false, true] {
        sc_reset(&state, bulk);
        let started = std::time::Instant::now();
        let (result, _) = sc_read_side(&state, None, &idle);
        let elapsed = started.elapsed();
        result.expect("read");
        let server = state.lock().unwrap();
        let requests = server.described.len() + 2 * server.bulk_pages;
        eprintln!("bulk={bulk}: {} descriptions, {} pages, {requests} requests, {elapsed:?}", server.described.len(), server.bulk_pages);
    }
}
