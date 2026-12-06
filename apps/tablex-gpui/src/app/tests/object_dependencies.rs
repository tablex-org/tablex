// Dependencies: the real dialog, opened from the real navigator menu of a table row (the Postgres fixture describes the table: its foreign
// keys and triggers) over a scripted catalog (a fake session that answers the dependency reads with canned rows, keeps every statement and can
// refuse one). The checkbox, Refresh and the clicks on an item are driven with real clicks. What each statement reads per dialect is proved in
// `dependencies::tests`, on a real SQLite database for that dialect.

use crate::app::object_actions::ObjectMenuItem;
use crate::app::object_dependencies::{last_dialog, DependenciesDialog, Note};
use crate::dependencies::{Direction, Grade, Kind};
use crate::sql_account::catalog::{CatalogSession, ReadError, TextRows};

type DepLog = std::sync::Arc<std::sync::Mutex<Vec<(Option<String>, String)>>>;

struct DepCatalog {
    log: DepLog,
    database: Option<String>,
    /// A statement that contains this text fails with it.
    refuse: Option<&'static str>,
}

fn dep_row(parts: [&str; 6]) -> Vec<Option<String>> {
    parts.iter().map(|part| Some((*part).to_owned())).collect()
}

impl CatalogSession for DepCatalog {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        self.log.lock().unwrap().push((self.database.clone(), sql.to_owned()));
        if self.refuse.is_some_and(|needle| sql.contains(needle)) {
            return Err(ReadError::Failed("Unknown table 'VIEW_TABLE_USAGE' in information_schema".into()));
        }
        Ok(if sql.contains("pg_depend") && sql.contains("pg_rewrite") && !sql.contains("'uses'") {
            vec![
                dep_row(["used_by", "view", "public", "v_orders", "catalog", "SELECT o.id, o.status FROM public.orders o"]),
                dep_row(["used_by", "matview", "reports", "m_daily", "catalog", "SELECT count(*) FROM public.orders"]),
                dep_row(["used_by", "view", "public", "v_star", "catalog", "SELECT * FROM public.orders"]),
            ]
        } else if sql.contains("FROM pg_proc") {
            vec![
                dep_row(["used_by", "routine", "public", "refresh()", "text", "BEGIN UPDATE public.orders SET status = 'x'; END"]),
                dep_row(["used_by", "routine", "public", "mention()", "text", "BEGIN PERFORM 1 FROM orders; END"]),
            ]
        } else if sql.contains("'related'") {
            vec![dep_row(["related", "column", "public", "invoices", "name", "status"])]
        } else if sql.contains("information_schema.VIEWS") && sql.contains("'used_by'") {
            vec![dep_row(["used_by", "view", "shop", "v_text", "text", "select status from orders"])]
        } else {
            Vec::new()
        })
    }
}

/// The Postgres fixture with the scripted catalog wired in (`kind` changes what the app thinks the server is, which decides what it reads).
fn dep_rig<'a>(cx: &'a mut TestAppContext, kind: ConnectionKind, refuse: Option<&'static str>) -> (gpui::Entity<AppRoot>, &'a mut gpui::VisualTestContext, DepLog) {
    let (app, visual, ..) = oa_pg(cx);
    let log: DepLog = Default::default();
    let reads = log.clone();
    app.update(visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().kind = kind;
        this.table_stats_injected = Some(std::sync::Arc::new(move |database: Option<&str>| -> Box<dyn CatalogSession + Send> { Box::new(DepCatalog { log: reads.clone(), database: database.map(str::to_owned), refuse }) }));
    });
    (app, visual, log)
}

fn dep_open(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, table: &str) -> gpui::Entity<DependenciesDialog> {
    oa_menu_on(app, visual, &oa_pg_object(table), "object-menu-dependencies");
    let dialog = last_dialog().expect("the dialog opened");
    wait_until(visual, "the dependencies", |visual| !dialog.read_with(visual, |dialog, _| dialog.snapshot().loading));
    settle(visual);
    dialog
}

fn dep_summary(dialog: &gpui::Entity<DependenciesDialog>, visual: &mut gpui::VisualTestContext) -> Vec<(Direction, Kind, String, Grade)> {
    let snapshot = dialog.read_with(visual, |dialog, _| dialog.snapshot());
    snapshot.report.expect("an answer").items.iter().map(|item| (item.direction, item.kind, item.name.clone(), item.grade)).collect()
}

#[gpui::test]
fn the_menu_offers_dependencies_on_tables_views_and_columns_and_not_on_a_schema(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    app.read_with(visual, |this, _| {
        assert!(this.object_menu_items(&oa_pg_object("orders")).contains(&ObjectMenuItem::Dependencies));
        let column = NavigatorNodeId::Column { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into(), column: "status".into() };
        assert!(this.object_menu_items(&column).contains(&ObjectMenuItem::Dependencies));
        let schema = NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() };
        assert!(!this.object_menu_items(&schema).contains(&ObjectMenuItem::Dependencies));
        assert!(!this.object_menu_items(&NavigatorNodeId::Database { connection: crate::ui_fixture::MONGO_ID.into(), database: "sample".into() }).contains(&ObjectMenuItem::Dependencies));
    });
}

#[gpui::test]
fn a_table_lists_its_foreign_keys_triggers_views_and_routines_graded_and_reads_the_catalog_on_a_session_of_its_own(cx: &mut TestAppContext) {
    let (app, visual, log) = dep_rig(cx, ConnectionKind::Postgres, None);
    let dialog = dep_open(&app, visual, "orders");
    let found = dep_summary(&dialog, visual);
    use {Direction::*, Grade::*, Kind::*};
    let has = |direction, kind, name: &str, grade| found.iter().any(|(d, k, n, g)| (*d, *k, n.as_str(), *g) == (direction, kind, name, grade));
    // The table's own description: foreign keys out and in, triggers.
    assert!(has(Uses, ForeignKey, "customers", Certain) && has(Uses, ForeignKey, "regions", Certain), "{found:?}");
    assert!(has(UsedBy, ForeignKey, "order_items", Certain), "{found:?}");
    assert!(has(UsedBy, Trigger, "orders_audit", Certain) && has(UsedBy, Trigger, "orders_touch", Certain), "{found:?}");
    // The dependency catalog is certain; a routine that writes `public.orders` is likely, one that says `orders` possible.
    assert!(has(UsedBy, View, "v_orders", Certain) && has(UsedBy, MaterializedView, "m_daily", Certain), "{found:?}");
    assert!(has(UsedBy, Routine, "refresh()", Likely) && has(UsedBy, Routine, "mention()", Possible), "{found:?}");
    // The list is in the dialog's order: the surest first inside each direction.
    let used_by: Vec<Grade> = found.iter().filter(|(d, ..)| *d == UsedBy).map(|(.., g)| *g).collect();
    assert!(used_by.windows(2).all(|pair| pair[0] <= pair[1]), "{used_by:?}");
    // The rows are drawn, with their grade.
    assert!(visual.debug_bounds("deps-body").is_some() && visual.debug_bounds("deps-grade-1").is_some());
    // The catalog was read on a session of its own in the table's database, with plain SELECTs.
    let statements = log.lock().unwrap().clone();
    assert!(!statements.is_empty() && statements.iter().all(|(database, sql)| database.as_deref() == Some("warehouse") && sql.starts_with("SELECT")), "{statements:?}");
    assert!(statements.iter().any(|(_, sql)| sql.contains("to_regclass('\"public\".\"orders\"')")));
}

#[gpui::test]
fn the_checkbox_hides_the_possible_items_and_a_click_opens_a_table_or_a_definition(cx: &mut TestAppContext) {
    let (app, visual, _) = dep_rig(cx, ConnectionKind::Postgres, None);
    let dialog = dep_open(&app, visual, "orders");
    let all = dialog.read_with(visual, |dialog, _| dialog.snapshot());
    assert!(all.show_possible);
    let possible = all.report.as_ref().unwrap().items.iter().filter(|item| item.grade == Grade::Possible).count();
    assert!(possible > 0);
    oa_click(visual, "deps-possible");
    let fewer = dialog.read_with(visual, |dialog, _| dialog.snapshot());
    assert!(!fewer.show_possible && fewer.shown == all.shown - possible, "{} of {}, {possible} possible", fewer.shown, all.shown);
    oa_click(visual, "deps-possible");
    assert_eq!(dialog.read_with(visual, |dialog, _| dialog.snapshot().shown), all.shown);

    // A foreign key opens the table it points at in a data tab.
    let report = all.report.as_ref().unwrap();
    let rows_of = |name: &str| report.items.iter().position(|item| item.name == name).unwrap_or_else(|| panic!("{name}"));
    let list_index = |at: usize| {
        // Rows are headers and items in the order of the report: count the headers before the item.
        let mut index = 0;
        let mut last = None;
        for (position, item) in report.items.iter().enumerate() {
            if last != Some(item.direction) {
                index += 1;
                last = Some(item.direction);
            }
            if position == at {
                return index + position;
            }
        }
        unreachable!()
    };
    let customers = list_index(rows_of("customers"));
    let row = visual.debug_bounds(d3_sel(format!("deps-row-{customers}"))).expect("the row is drawn");
    visual.simulate_click(row.center(), Default::default());
    settle(visual);
    assert!(visual.debug_bounds("deps-body").is_none(), "the dialog closed");
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().map(|tab| (tab.collection.clone(), tab.query_mode.is_table_data())));
    assert_eq!(tab, Some(("customers".to_owned(), true)));

    // A routine opens its definition in a SQL editor on the table's connection.
    let dialog = dep_open(&app, visual, "orders");
    let routine = list_index(rows_of("refresh()"));
    let row = visual.debug_bounds(d3_sel(format!("deps-row-{routine}"))).expect("the row is drawn");
    visual.simulate_click(row.center(), Default::default());
    settle(visual);
    let (sql, connection) = app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("a tab");
        (tab.sql.clone(), tab.connection_id.clone())
    });
    assert_eq!((sql.as_str(), connection.as_str()), ("BEGIN UPDATE public.orders SET status = 'x'; END", OA_PG));
    drop(dialog);
}

#[gpui::test]
fn the_answer_is_kept_until_refresh_and_a_tree_refresh_drops_it(cx: &mut TestAppContext) {
    let (app, visual, log) = dep_rig(cx, ConnectionKind::Postgres, None);
    let _ = dep_open(&app, visual, "orders");
    let after_first = log.lock().unwrap().len();
    let reads = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| app.read_with(visual, |this, _| this.object_dependencies.reads);
    assert_eq!(reads(&app, visual), 1);
    oa_click(visual, "deps-close");
    settle(visual);

    // Opened again: from what was kept, no read.
    let again = dep_open(&app, visual, "orders");
    assert_eq!((reads(&app, visual), log.lock().unwrap().len()), (1, after_first));
    assert!(dep_summary(&again, visual).len() > 5);

    // Refresh asks the server again.
    oa_click(visual, "deps-refresh");
    wait_until(visual, "the refresh", |visual| !again.read_with(visual, |dialog, _| dialog.snapshot().loading));
    assert_eq!(reads(&app, visual), 2);
    assert!(log.lock().unwrap().len() > after_first);

    // A refresh of the table in the tree drops the kept answer.
    oa_click(visual, "deps-close");
    settle(visual);
    app.update(visual, |this, _| this.invalidate_table_properties(&oa_pg_object("orders")));
    let _ = dep_open(&app, visual, "orders");
    assert_eq!(reads(&app, visual), 3);
}

#[gpui::test]
fn a_server_without_the_dependency_view_says_so_and_the_text_search_goes_on(cx: &mut TestAppContext) {
    let (app, visual, _) = dep_rig(cx, ConnectionKind::Mysql, Some("VIEW_TABLE_USAGE"));
    let dialog = dep_open(&app, visual, "orders");
    let snapshot = dialog.read_with(visual, |dialog, _| dialog.snapshot());
    let report = snapshot.report.expect("an answer even though one read failed");
    assert!(report.notes.iter().any(|note| matches!(note, Note::Gap(crate::dependencies::sql::Gap::CatalogViews, error) if error.contains("VIEW_TABLE_USAGE"))), "{:?}", report.notes);
    // The view found by its text is there, graded by what its text says (it names `orders` without its database: possible).
    assert!(report.items.iter().any(|item| item.name == "v_text" && item.grade == Grade::Possible), "{:?}", report.items);
    assert!(visual.debug_bounds("deps-note-0").is_some(), "the note is on screen above the list");
}

#[gpui::test]
fn a_catalog_that_cannot_be_read_at_all_still_shows_the_keys_the_triggers_and_the_history_and_says_why(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    // No scripted catalog, and the fixture's connection is not an open one: no session to read with.
    let dialog = dep_open(&app, visual, "orders");
    let snapshot = dialog.read_with(visual, |dialog, _| dialog.snapshot());
    let report = snapshot.report.expect("the answer of what is known");
    assert!(report.notes.iter().any(|note| matches!(note, Note::NoSession(_))), "{:?}", report.notes);
    assert!(report.items.iter().any(|item| item.kind == Kind::ForeignKey) && report.items.iter().any(|item| item.kind == Kind::Trigger));
}

#[gpui::test]
fn a_column_lists_what_names_it_the_columns_of_the_same_name_and_the_statements_of_the_history(cx: &mut TestAppContext) {
    let (app, visual, log) = dep_rig(cx, ConnectionKind::Postgres, None);
    // The history is read from the app database: two statements that ran on this connection.
    for statement in ["SELECT status, count(*) FROM orders GROUP BY status", "SELECT id FROM orders"] {
        engine_storage::history::record(&engine_storage::history::Record { conn_uuid: OA_PG, database: "warehouse", collection: "", filter: statement, project: "", sort: "", skip: 0, limit: 0, max_time_ms: 0, result_count: 1, error: None, duration_ms: None, kind: engine_storage::history::KIND_QUERY, conn_name: None }).unwrap();
    }
    let id = NavigatorNodeId::Column { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into(), object: "orders".into(), column: "status".into() };
    app.update_in(visual, |this, window, cx| this.run_object_menu_item(ObjectMenuItem::Dependencies, &id, window, cx));
    let dialog = last_dialog().expect("the dialog opened");
    wait_until(visual, "the dependencies", |visual| !dialog.read_with(visual, |dialog, _| dialog.snapshot().loading));
    settle(visual);
    let found = dep_summary(&dialog, visual);
    use {Direction::*, Grade::*, Kind::*};
    let has = |direction, kind, name: &str, grade| found.iter().any(|(d, k, n, g)| (*d, *k, n.as_str(), *g) == (direction, kind, name, grade));
    // The views that name the column (at most likely: the catalog knows the table), the one that selects everything (possible), and not
    // the one that does not name it.
    assert!(has(UsedBy, View, "v_orders", Likely) && has(UsedBy, View, "v_star", Possible), "{found:?}");
    assert!(!found.iter().any(|(_, _, name, _)| name == "m_daily"), "its text does not name the column: {found:?}");
    // A routine that names the column, the same-name column elsewhere, the statements that name both.
    assert!(has(UsedBy, Routine, "refresh()", Likely), "{found:?}");
    assert!(has(Related, Column, "invoices", Possible), "{found:?}");
    let history: Vec<&String> = found.iter().filter(|(_, kind, ..)| *kind == History).map(|(_, _, name, _)| name).collect();
    assert_eq!(history, ["SELECT status, count(*) FROM orders GROUP BY status"], "{found:?}");
    // The foreign keys that do not involve the column are not listed.
    assert!(!found.iter().any(|(_, kind, ..)| *kind == ForeignKey), "{found:?}");
    // The same-name read is asked with the column, in the table's database.
    assert!(log.lock().unwrap().iter().any(|(_, sql)| sql.contains("'related'") && sql.contains("'status'")));
}

/// Opens Dependencies on the row `id` of a real driver's tree and waits for the answer.
fn dep_open_real(rig: &mut SqlRig<'_>, id: &NavigatorNodeId) -> (gpui::Entity<DependenciesDialog>, Vec<(Direction, Kind, String, Grade)>) {
    oa_menu(rig, id, "object-menu-dependencies");
    let dialog = last_dialog().expect("the dialog opened");
    wait_until(rig.visual, "the dependencies", |visual| !dialog.read_with(visual, |dialog, _| dialog.snapshot().loading));
    settle(rig.visual);
    let found = dep_summary(&dialog, rig.visual);
    (dialog, found)
}

#[gpui::test]
fn on_the_real_sqlite_driver_a_table_finds_its_view_and_its_trigger_and_a_view_finds_what_it_reads(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT); CREATE TABLE log(msg TEXT); CREATE VIEW item_names AS SELECT name FROM items; CREATE TRIGGER items_log AFTER INSERT ON items BEGIN INSERT INTO log VALUES ('new'); END;");
    let mut rig = oa_rig(cx, &db);
    let (items, view) = (oa_table(&rig, "items"), oa_table(&rig, "item_names"));
    let (_, found) = dep_open_real(&mut rig, &items);
    use {Direction::*, Grade::*, Kind::*};
    assert!(found.contains(&(UsedBy, View, "item_names".into(), Possible)), "the view that names the table: {found:?}");
    assert!(found.contains(&(UsedBy, Trigger, "items_log".into(), Certain)), "the trigger of the table is certain: {found:?}");
    oa_click(rig.visual, "deps-close");
    settle(rig.visual);
    let (_, found) = dep_open_real(&mut rig, &view);
    assert!(found.contains(&(Uses, Table, "items".into(), Possible)), "the table a view reads: {found:?}");
}

#[gpui::test]
fn on_the_real_duckdb_driver_the_keys_come_from_the_description_and_the_views_from_the_catalog(cx: &mut TestAppContext) {
    let (path, database) = duckdb_file();
    let _guard = DuckdbFileGuard(path.clone());
    let mut rig = duckdb_rig(cx, &path);
    rig.seed("CREATE TABLE owners(id INTEGER PRIMARY KEY, name VARCHAR); CREATE TABLE pets(id INTEGER PRIMARY KEY, name VARCHAR, owner INTEGER REFERENCES owners(id)); CREATE VIEW owner_names AS SELECT name FROM owners;");
    let key = rig.key.clone();
    rig.expand_to_tables(&database, "main");
    let (owners, pets) = (object_node(&key, &database, "main", "owners"), object_node(&key, &database, "main", "pets"));
    use {Direction::*, Grade::*, Kind::*};
    let (_, found) = dep_open_real(&mut rig, &owners);
    assert!(found.contains(&(UsedBy, ForeignKey, "pets".into(), Certain)), "the table that points at it: {found:?}");
    assert!(found.contains(&(UsedBy, View, "owner_names".into(), Possible)), "the view found in duckdb_views(): {found:?}");
    oa_click(rig.visual, "deps-close");
    settle(rig.visual);
    let (_, found) = dep_open_real(&mut rig, &pets);
    assert!(found.contains(&(Uses, ForeignKey, "owners".into(), Certain)), "the table it points at: {found:?}");
}
