// The second navigator batch of 0.1.15: bulk Drop / Truncate / Export of the tables selected in the tree, Rename and Drop of a
// schema, a database and a column, and the Maintenance submenu (VACUUM, ANALYZE, OPTIMIZE, ...).
//
// * SQLite and DuckDB run through the REAL drivers behind real host sessions (the apply session of the review, the SQL tab of
//   a Maintenance run), then the file is read back from outside.
// * The PostgreSQL fixture tree uses the injected executor (it logs the statements instead of running them).

const BATCH2_SEED: &str = "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, qty INTEGER); \
     CREATE INDEX items_by_name ON items(name); \
     INSERT INTO items(name, qty) VALUES ('a', 1), ('b', 2), ('c', 3); \
     CREATE TABLE other(id INTEGER PRIMARY KEY); \
     INSERT INTO other(id) VALUES (1), (2); \
     CREATE TABLE third(id INTEGER PRIMARY KEY); \
     CREATE VIEW item_names AS SELECT name FROM items; \
     CREATE VIEW other_ids AS SELECT id FROM other;";

/// Selects `ids` in the tree (the first one alone, the others added), as ctrl-clicking them does.
fn b2_select(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, ids: &[&NavigatorNodeId]) {
    app.update(visual, |this, _| {
        for (at, id) in ids.iter().enumerate() {
            this.navigator.select_visible(id, at > 0, false);
        }
    });
    settle(visual);
}

/// The object-action selectors the menu of `id` shows (all of them, not only the ones `oa_entries_on` knows).
fn b2_entries(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) -> Vec<&'static str> {
    settle(visual);
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    right_click_row(visual, index);
    settle(visual);
    let found = [
        "object-menu-copy",
        "object-menu-compare",
        "object-menu-new-table",
        "object-menu-export",
        "object-menu-transfer",
        "object-menu-import",
        "object-menu-new-schema",
        "object-menu-new-database",
        "object-menu-truncate",
        "object-menu-rename",
        "object-menu-drop",
    ]
    .into_iter()
    .filter(|selector| visual.debug_bounds(selector).is_some())
    .collect();
    visual.simulate_keystrokes("escape");
    settle(visual);
    found
}

/// Opens the row's menu and arrows down until a Maintenance entry shows (no entry: the menu is left open).
fn b2_open_maintenance(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) {
    settle(visual);
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    right_click_row(visual, index);
    settle(visual);
    let shown = |visual: &mut gpui::VisualTestContext| crate::sql_ddl::MaintenanceOp::ALL.iter().any(|op| visual.debug_bounds(op.selector()).is_some());
    for _ in 0..40 {
        if shown(visual) {
            return;
        }
        visual.simulate_keystrokes("down");
        settle(visual);
    }
}

/// The Maintenance entries the submenu of `id` shows.
fn b2_maintenance_entries(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) -> Vec<&'static str> {
    b2_open_maintenance(app, visual, id);
    let found = crate::sql_ddl::MaintenanceOp::ALL.iter().map(|op| op.selector()).filter(|selector| visual.debug_bounds(selector).is_some()).collect();
    visual.simulate_keystrokes("escape");
    visual.simulate_keystrokes("escape");
    settle(visual);
    found
}

/// Picks a Maintenance entry of `id` and waits for the SQL tab it opens to finish; returns that tab's text and how many of its
/// statements failed.
fn b2_run_maintenance(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId, selector: &'static str) -> (String, usize) {
    let before = app.read_with(visual, |this, _| this.workspace.tabs().len());
    b2_open_maintenance(app, visual, id);
    let entry = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is in the Maintenance submenu"));
    visual.simulate_click(entry.center(), Default::default());
    settle(visual);
    let waiting = app.clone();
    wait_until(visual, "the maintenance tab", |visual| waiting.read_with(visual, |this, _| this.workspace.tabs().len() > before));
    let waiting = app.clone();
    wait_until(visual, "the maintenance run to end", |visual| {
        waiting.read_with(visual, |this, _| {
            let tab = this.workspace.active_tab().expect("the maintenance tab");
            let runtime = this.workspace.runtime(tab.id).expect("its runtime");
            runtime.script_run.is_none()
                && !matches!(runtime.query.status(), crate::query::QueryStatus::Running { .. })
                && (runtime.script.is_some() || !matches!(runtime.query.status(), crate::query::QueryStatus::Idle))
        })
    });
    settle(visual);
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("the maintenance tab");
        let runtime = this.workspace.runtime(tab.id).unwrap();
        let failures = match (&runtime.script, runtime.query.status()) {
            (Some(script), _) => script.failures(),
            (None, crate::query::QueryStatus::Failed(_)) => 1,
            _ => 0,
        };
        (tab.sql.clone(), failures)
    })
}

/// The tables the PostgreSQL fixture lists in `public`, in tree order.
fn b2_pg_tables(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, group: ObjectGroup) -> Vec<String> {
    app.read_with(visual, |this, _| {
        this.navigator
            .loaded_children(&fixture_group(group))
            .unwrap_or_default()
            .iter()
            .filter_map(|child| match child {
                NavigatorNodeId::Object { object, .. } => Some(object.clone()),
                _ => None,
            })
            .collect()
    })
}

fn b2_wait_group(rig: &mut SqlRig<'_>, group: &NavigatorNodeId, expected: &'static [&'static str]) {
    let (app, group) = (rig.app.clone(), group.clone());
    wait_until(rig.visual, "the group to list what is left", |visual| {
        app.read_with(visual, |this, _| this.navigator.loaded_children(&group).is_some_and(|children| children.len() == expected.len()))
    });
    settle(rig.visual);
}

// ---- A. several tables selected ----------------------------------------------------------------------------------------

#[gpui::test]
fn several_selected_tables_offer_the_bulk_actions_and_a_single_row_offers_its_own(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let rig = oa_rig(cx, &db);
    let (items, other, third, view) = (oa_table(&rig, "items"), oa_table(&rig, "other"), oa_table(&rig, "third"), oa_table(&rig, "item_names"));
    // One table: all of its own actions, Rename among them.
    b2_select(&rig.app, rig.visual, &[&items]);
    assert_eq!(b2_entries(&rig.app, rig.visual, &items), ["object-menu-copy", "object-menu-export", "object-menu-transfer", "object-menu-import", "object-menu-truncate", "object-menu-rename", "object-menu-drop"]);
    // Two tables (Compare DDL takes exactly two): what acts on all of them, no Rename and no Import.
    b2_select(&rig.app, rig.visual, &[&items, &other]);
    assert_eq!(b2_entries(&rig.app, rig.visual, &items), ["object-menu-copy", "object-menu-compare", "object-menu-export", "object-menu-transfer", "object-menu-truncate", "object-menu-drop"]);
    // Three tables: the same without Compare.
    b2_select(&rig.app, rig.visual, &[&items, &other, &third]);
    assert_eq!(b2_entries(&rig.app, rig.visual, &third), ["object-menu-copy", "object-menu-export", "object-menu-transfer", "object-menu-truncate", "object-menu-drop"]);
    // A table and a view: nothing destructive acts on one row of a selection of two kinds.
    b2_select(&rig.app, rig.visual, &[&items, &view]);
    assert_eq!(b2_entries(&rig.app, rig.visual, &items), ["object-menu-copy", "object-menu-compare"]);
    // Two views: Drop only (a view is neither emptied nor exported).
    let other_view = oa_table(&rig, "other_ids");
    b2_select(&rig.app, rig.visual, &[&view, &other_view]);
    assert_eq!(b2_entries(&rig.app, rig.visual, &view), ["object-menu-copy", "object-menu-compare", "object-menu-drop"]);
    // A right click on a row that is not in the selection acts on that row alone.
    b2_select(&rig.app, rig.visual, &[&items, &other]);
    assert_eq!(b2_entries(&rig.app, rig.visual, &third), ["object-menu-copy", "object-menu-export", "object-menu-transfer", "object-menu-import", "object-menu-truncate", "object-menu-rename", "object-menu-drop"]);
}

#[gpui::test]
fn dropping_the_selected_tables_reviews_every_statement_and_runs_them_in_one_transaction(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    oa_open_table_tab(&mut rig, "other");
    let (items, other) = (oa_table(&rig, "items"), oa_table(&rig, "other"));
    b2_select(&rig.app, rig.visual, &[&items, &other]);
    oa_menu_on(&rig.app, rig.visual, &items, "object-menu-drop");

    // The one review shows the whole list, in the order of the tree.
    assert_eq!(oa_script(rig.visual), "DROP TABLE \"main\".\"items\";\nDROP TABLE \"main\".\"other\";");
    assert!(rig.visual.debug_bounds("changes-mode").is_some(), "SQLite drops them in one transaction, and says so");
    assert!(rig.visual.debug_bounds("changes-understood").is_some(), "dropping tables loses data");
    rig.click("changes-apply");
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name IN ('items', 'other')"), "2", "not without the acknowledgement");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);

    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name IN ('items', 'other')"), "0", "both are gone");
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name = 'third'"), "1");
    // The Tables group reloaded once, in place; the Views group stays as it was; the dropped table's tab closed.
    b2_wait_group(&mut rig, &group_node(&key, "main", "main", ObjectGroup::Tables), &["third"]);
    assert_eq!(rig.tree_children(&group_node(&key, "main", "main", ObjectGroup::Tables)), ["third"]);
    assert!(oa_tabs(&rig.app, rig.visual).is_empty(), "the tab of the dropped table closed");
    assert!(rig.navigator_errors().is_empty(), "{:?}", rig.navigator_errors());
}

#[gpui::test]
fn emptying_the_selected_tables_deletes_the_rows_of_each(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let mut rig = oa_rig(cx, &db);
    let (items, other) = (oa_table(&rig, "items"), oa_table(&rig, "other"));
    b2_select(&rig.app, rig.visual, &[&items, &other]);
    oa_menu_on(&rig.app, rig.visual, &other, "object-menu-truncate");
    assert_eq!(oa_script(rig.visual), "DELETE FROM \"main\".\"items\";\nDELETE FROM \"main\".\"other\";");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(db.sql("SELECT (SELECT count(*) FROM items) + (SELECT count(*) FROM other)"), "0");
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name IN ('items', 'other')"), "2", "the tables stay");
}

#[gpui::test]
fn exporting_the_selected_tables_opens_the_transfer_with_all_of_them(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let rig = oa_rig(cx, &db);
    let (items, other) = (oa_table(&rig, "items"), oa_table(&rig, "other"));
    b2_select(&rig.app, rig.visual, &[&items, &other]);
    // The wizard starts on every selected table of the namespace, as a file export.
    let init = rig.app.read_with(rig.visual, |this, _| this.transfer_init_for_node(&other, true)).expect("a transfer start");
    let mut tables = init.tables.clone();
    tables.sort();
    assert_eq!(tables, ["items", "other"]);
    assert!(init.to_file && !init.all);
    let before = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len());
    oa_menu_on(&rig.app, rig.visual, &items, "object-menu-export");
    rig.app.read_with(rig.visual, |this, _| {
        assert_eq!(this.workspace.tabs().len(), before + 1);
        assert_eq!(this.workspace.active_tab().map(|tab| tab.kind), Some(TabKind::Transfer));
    });
}

// ---- A. several tables on PostgreSQL (the injected executor) ----------------------------------------------------------

#[gpui::test]
fn postgres_bulk_drop_shares_one_cascade_box_and_runs_in_one_transaction(cx: &mut TestAppContext) {
    let (app, visual, ran, _) = oa_pg(cx);
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    assert!(tables.len() >= 2, "the fixture lists tables: {tables:?}");
    let (first, second) = (oa_pg_object(&tables[0]), oa_pg_object(&tables[1]));
    b2_select(&app, visual, &[&first, &second]);
    oa_menu_on(&app, visual, &first, "object-menu-drop");
    // One statement for the list: PostgreSQL orders the drops itself, a foreign key between the tables is no obstacle.
    let drop = |cascade: &str| format!("DROP TABLE \"public\".\"{}\", \"public\".\"{}\"{cascade};", tables[0], tables[1]);
    assert_eq!(oa_script(visual), drop(""));
    assert!(visual.debug_bounds("changes-option-cascade").is_some(), "PostgreSQL has CASCADE: one box for both");
    oa_click(visual, "changes-option-cascade");
    assert_eq!(oa_script(visual), drop(" CASCADE"));
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    let statements = ran.lock().unwrap().clone();
    assert_eq!(statements.first().map(String::as_str), Some("BEGIN"), "{statements:?}");
    assert_eq!(statements.last().map(String::as_str), Some("COMMIT"), "{statements:?}");
    let drops: Vec<&String> = statements.iter().filter(|sql| sql.starts_with("DROP TABLE")).collect();
    assert_eq!(drops.len(), 1, "{statements:?}");
}

#[gpui::test]
fn postgres_bulk_drop_that_fails_on_the_second_table_is_rolled_back_whole(cx: &mut TestAppContext) {
    let (app, visual, ran, fail) = oa_pg(cx);
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    let (first, second) = (oa_pg_object(&tables[0]), oa_pg_object(&tables[1]));
    b2_select(&app, visual, &[&first, &second]);
    oa_menu_on(&app, visual, &first, "object-menu-drop");
    *fail.lock().unwrap() = Some(Box::leak(format!("\"public\".\"{}\"", tables[1]).into_boxed_str()));
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    let report = oa_host(&app, visual).read_with(visual, |host, _| host.review_report()).expect("a report");
    assert!(report.1, "it failed: {}", report.0);
    assert!(report.0.contains("Statement 1 of 1 failed") && report.0.contains("rolled back"), "{}", report.0);
    let statements = ran.lock().unwrap().clone();
    assert!(statements.iter().any(|sql| sql == "ROLLBACK") && !statements.iter().any(|sql| sql == "COMMIT"), "{statements:?}");
    assert!(visual.debug_bounds("changes-subject").is_some(), "the dialog stays with the report");
}

/// Production keeps the extra confirmation of a single drop, for the whole list.
#[gpui::test]
fn a_production_connection_asks_for_its_confirmation_before_dropping_several_tables(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let (app, visual, ran, _) = oa_pg(cx);
    publish_types(&app, visual, false);
    give_profile(&app, visual, OA_PG, typed(PRODUCTION));
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    let (first, second) = (oa_pg_object(&tables[0]), oa_pg_object(&tables[1]));
    b2_select(&app, visual, &[&first, &second]);
    oa_menu_on(&app, visual, &first, "object-menu-drop");
    assert!(visual.debug_bounds("changes-confirm").is_some(), "Production asks for a named confirmation");
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-apply");
    assert!(ran.lock().unwrap().is_empty(), "without the confirmation nothing runs");
    oa_click(visual, "changes-confirm");
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    assert_eq!(ran.lock().unwrap().iter().filter(|sql| sql.starts_with("DROP TABLE")).count(), 1);
    ran.lock().unwrap().clear();
    // Read-only: the review of the list says why and nothing can run.
    publish_types(&app, visual, true);
    b2_select(&app, visual, &[&first, &second]);
    oa_menu_on(&app, visual, &first, "object-menu-truncate");
    assert!(visual.debug_bounds("changes-disabled").is_some(), "the read-only reason is shown");
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-confirm");
    oa_click(visual, "changes-apply");
    assert!(ran.lock().unwrap().is_empty(), "a read-only connection refuses");
}

// ---- B. schema, database and column ------------------------------------------------------------------------------------

/// What the menus of a table, a column, a schema and a database offer for each dialect (the kind of the fixture connection is
/// swapped: the entries come from the dialect's capabilities, nothing is asked of a server).
#[gpui::test]
fn the_menus_offer_what_each_dialect_can_do_and_hide_the_rest(cx: &mut TestAppContext) {
    use crate::connections::ConnectionKind::{Clickhouse, Duckdb, Mariadb, Mssql, Mysql, Postgres, Sqlite};
    use crate::sql_ddl::{MaintenanceOp as Op, NamespaceKind as Ns};
    let (app, visual, ..) = oa_pg(cx);
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    let table = oa_pg_object(&tables[0]);
    let column = NavigatorNodeId::Column { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into(), object: tables[0].clone(), column: "id".into() };
    let schema = schema_node(OA_PG, "warehouse", "public");
    let database = database_node(OA_PG, "warehouse");
    let items = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, kind, id: &NavigatorNodeId| {
        app.update(visual, |this, _| {
            this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().kind = kind;
            this.object_menu_items(id)
        })
    };
    let ops = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId| app.read_with(visual, |this, _| this.maintenance_ops_of(id));
    let has = |items: &[ObjectMenuItem], wanted: ObjectMenuItem| items.contains(&wanted);

    // (kind, schema rename, schema drop, database rename, database drop, column items, table ops, schema ops, database ops)
    #[allow(clippy::type_complexity)]
    let expected: [(crate::connections::ConnectionKind, bool, bool, bool, bool, bool, Vec<Op>, Vec<Op>, Vec<Op>); 7] = [
        (Postgres, true, true, true, true, true, vec![Op::Vacuum, Op::VacuumAnalyze, Op::Analyze, Op::Reindex], vec![Op::Reindex], vec![Op::Vacuum, Op::VacuumAnalyze, Op::Analyze, Op::Reindex]),
        (Mysql, false, false, false, true, true, vec![Op::Optimize, Op::Analyze, Op::Check, Op::Repair], vec![], vec![]),
        (Mariadb, false, false, false, true, true, vec![Op::Optimize, Op::Analyze, Op::Check, Op::Repair], vec![], vec![]),
        (Sqlite, false, false, false, false, true, vec![Op::Analyze, Op::Reindex], vec![], vec![Op::Vacuum, Op::Analyze, Op::Reindex]),
        (Duckdb, false, true, false, false, true, vec![Op::Analyze], vec![], vec![Op::Vacuum, Op::Analyze, Op::Checkpoint]),
        (Clickhouse, false, false, true, true, true, vec![], vec![], vec![]),
        (Mssql, false, true, true, true, true, vec![], vec![], vec![]),
    ];
    for (kind, rename_schema, drop_schema, rename_database, drop_database, columns, table_ops, schema_ops, database_ops) in expected {
        let schema_items = items(&app, visual, kind, &schema);
        let database_items = items(&app, visual, kind, &database);
        assert_eq!(has(&schema_items, ObjectMenuItem::RenameNamespace(Ns::Schema)), rename_schema, "{kind:?} rename schema");
        assert_eq!(has(&schema_items, ObjectMenuItem::DropNamespace(Ns::Schema)), drop_schema, "{kind:?} drop schema");
        assert_eq!(has(&database_items, ObjectMenuItem::RenameNamespace(Ns::Database)), rename_database, "{kind:?} rename database");
        assert_eq!(has(&database_items, ObjectMenuItem::DropNamespace(Ns::Database)), drop_database, "{kind:?} drop database");
        // A schema row never offers a database drop and a database row never a schema drop.
        assert!(!has(&schema_items, ObjectMenuItem::DropNamespace(Ns::Database)) && !has(&database_items, ObjectMenuItem::DropNamespace(Ns::Schema)), "{kind:?}");
        let column_items = items(&app, visual, kind, &column);
        assert_eq!(column_items == [ObjectMenuItem::RenameColumn, ObjectMenuItem::DropColumn, ObjectMenuItem::Dependencies], columns, "{kind:?} column");
        assert_eq!(ops(&app, visual, &table), table_ops, "{kind:?} table maintenance");
        assert_eq!(ops(&app, visual, &schema), schema_ops, "{kind:?} schema maintenance");
        assert_eq!(ops(&app, visual, &database), database_ops, "{kind:?} database maintenance");
    }
    // A view's column cannot be renamed or dropped with ALTER TABLE, and a view is not maintained.
    app.update(visual, |this, _| this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().kind = Postgres);
    let views = b2_pg_tables(&app, visual, ObjectGroup::Views);
    if let Some(view) = views.first() {
        let view_column = NavigatorNodeId::Column { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into(), object: view.clone(), column: "id".into() };
        assert_eq!(items(&app, visual, Postgres, &view_column), [ObjectMenuItem::Dependencies]);
        assert!(ops(&app, visual, &oa_pg_object(view)).is_empty());
    }
    // A Mongo row has none of it.
    let mongo = NavigatorNodeId::Database { connection: crate::ui_fixture::MONGO_ID.into(), database: "sample".into() };
    assert!(ops(&app, visual, &mongo).is_empty() && app.read_with(visual, |this, _| this.object_menu_items(&mongo)).is_empty());
}

#[gpui::test]
fn postgres_renames_a_schema_through_the_name_dialog_and_the_review(cx: &mut TestAppContext) {
    let (app, visual, ran, _) = oa_pg(cx);
    let schema = schema_node(OA_PG, "warehouse", "public");
    oa_menu_on(&app, visual, &schema, "object-menu-rename");
    assert!(visual.debug_bounds("object-name-input").is_some(), "the name dialog is open");
    // The current name, a blank and a name in use are refused where they are typed.
    for typed in ["public", " padded"] {
        oa_type(visual, "object-name-input", typed);
        oa_click(visual, "object-name-submit");
        assert!(visual.debug_bounds("object-name-error").is_some(), "{typed:?} is refused");
    }
    oa_type(visual, "object-name-input", "sales");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(oa_script(visual), "ALTER SCHEMA \"public\" RENAME TO \"sales\";");
    assert!(visual.debug_bounds("changes-understood").is_none(), "a rename loses no data");
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    let statements = ran.lock().unwrap().clone();
    assert!(statements.iter().any(|sql| sql == "ALTER SCHEMA \"public\" RENAME TO \"sales\""), "{statements:?}");
    assert_eq!(statements.first().map(String::as_str), Some("BEGIN"), "a schema rename is transactional: {statements:?}");
}

#[gpui::test]
fn postgres_drops_a_schema_with_an_opt_in_cascade_and_acknowledgement(cx: &mut TestAppContext) {
    let (app, visual, ran, _) = oa_pg(cx);
    let schema = schema_node(OA_PG, "warehouse", "public");
    oa_menu_on(&app, visual, &schema, "object-menu-drop");
    assert_eq!(oa_script(visual), "DROP SCHEMA \"public\";");
    assert!(visual.debug_bounds("changes-option-cascade").is_some());
    assert!(visual.debug_bounds("changes-understood").is_some(), "a schema drop loses data");
    oa_click(visual, "changes-option-cascade");
    assert_eq!(oa_script(visual), "DROP SCHEMA \"public\" CASCADE;");
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    let statements = ran.lock().unwrap().clone();
    assert!(statements.iter().any(|sql| sql == "DROP SCHEMA \"public\" CASCADE"), "{statements:?}");
}

/// DROP DATABASE and the rename of a database run outside a transaction, from a session in another database; one the connection's
/// own session is in cannot be renamed, and the dialog says why.
#[gpui::test]
fn postgres_drops_and_renames_a_database_outside_a_transaction_and_explains_the_one_in_use(cx: &mut TestAppContext) {
    let (app, visual, ran, _) = oa_pg(cx);
    let database = database_node(OA_PG, "warehouse");
    // The connection is made through another database: the server accepts the drop.
    app.update(visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().uri = "postgres://tablex@127.0.0.1:5432/other".into();
    });
    oa_menu_on(&app, visual, &database, "object-menu-drop");
    assert_eq!(oa_script(visual), "DROP DATABASE \"warehouse\";");
    assert!(visual.debug_bounds("changes-option-cascade").is_none(), "DROP DATABASE has no CASCADE");
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    let statements = ran.lock().unwrap().clone();
    assert!(statements.iter().any(|sql| sql == "DROP DATABASE \"warehouse\""), "{statements:?}");
    assert!(!statements.iter().any(|sql| sql == "BEGIN"), "DROP DATABASE cannot run in a transaction: {statements:?}");
    ran.lock().unwrap().clear();
    visual.simulate_keystrokes("escape");
    settle(visual);

    // The rename dialog tells what the server would refuse; for the connection's own database it refuses first.
    app.update(visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().uri = "postgres://tablex@127.0.0.1:5432/other".into();
    });
    oa_menu_on(&app, visual, &database, "object-menu-rename");
    assert!(visual.debug_bounds("object-name-hint").is_some(), "the server's rule is told up front");
    assert!(visual.debug_bounds("object-name-blocked").is_none(), "tablex is connected through another database");
    oa_type(visual, "object-name-input", "sales");
    oa_click(visual, "object-name-submit");
    settle(visual);
    assert_eq!(oa_script(visual), "ALTER DATABASE \"warehouse\" RENAME TO \"sales\";");
    visual.simulate_keystrokes("escape");
    settle(visual);

    app.update(visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().uri = "postgres://tablex@127.0.0.1:5432/warehouse".into();
    });
    oa_menu_on(&app, visual, &database, "object-menu-rename");
    assert!(visual.debug_bounds("object-name-blocked").is_some(), "the connection's own database is explained");
    oa_type(visual, "object-name-input", "sales");
    oa_click(visual, "object-name-submit");
    assert!(visual.debug_bounds("object-name-error").is_some(), "and refused");
    assert!(visual.debug_bounds("changes-subject").is_none(), "no review was opened");
    visual.simulate_keystrokes("escape");
    settle(visual);

    // The same for the drop: the server refuses the database the connection is in, so no review is offered.
    oa_menu_on(&app, visual, &database, "object-menu-drop");
    assert!(visual.debug_bounds("changes-subject").is_none(), "no review was opened");
    app.read_with(visual, |this, _| assert!(this.sidebar.notice.as_deref().is_some_and(|notice| notice.contains("tablex is connected to warehouse")), "{:?}", this.sidebar.notice));
}

/// A column renamed and dropped from the tree, on a real SQLite file: the Columns folder lists what is left.
#[gpui::test]
fn a_column_is_renamed_and_dropped_from_its_row_and_the_folder_follows(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let items = oa_table(&rig, "items");
    rig.expand(&items);
    let folder = NavigatorNodeId::TableFolder { connection: key.clone(), database: "main".into(), schema: "main".into(), object: "items".into(), folder: crate::navigator::TableFolder::Columns };
    rig.expand(&folder);
    assert_eq!(rig.tree_children(&folder), ["id", "name", "qty"]);
    let column = |name: &str| NavigatorNodeId::Column { connection: key.clone(), database: "main".into(), schema: "main".into(), object: "items".into(), column: name.into() };

    assert_eq!(b2_entries(&rig.app, rig.visual, &column("qty")), ["object-menu-rename", "object-menu-drop"]);
    oa_menu(&mut rig, &column("qty"), "object-menu-rename");
    for typed in ["qty", "name", " x"] {
        oa_type(rig.visual, "object-name-input", typed);
        rig.click("object-name-submit");
        assert!(rig.visual.debug_bounds("object-name-error").is_some(), "{typed:?} is refused");
    }
    oa_type(rig.visual, "object-name-input", "amount");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert_eq!(oa_script(rig.visual), "ALTER TABLE \"main\".\"items\" RENAME COLUMN \"qty\" TO \"amount\";");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(db.sql("SELECT group_concat(name) FROM pragma_table_info('items')"), "id,name,amount");
    let (app, wanted) = (rig.app.clone(), folder.clone());
    wait_until(rig.visual, "the Columns folder to list the new name", |visual| {
        app.read_with(visual, |this, _| this.navigator.loaded_children(&wanted).is_some_and(|children| children.contains(&column("amount"))))
    });
    settle(rig.visual);
    assert_eq!(rig.tree_children(&folder), ["id", "name", "amount"]);

    oa_menu(&mut rig, &column("amount"), "object-menu-drop");
    assert_eq!(oa_script(rig.visual), "ALTER TABLE \"main\".\"items\" DROP COLUMN \"amount\";");
    assert!(rig.visual.debug_bounds("changes-understood").is_some(), "dropping a column loses data");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(db.sql("SELECT group_concat(name) FROM pragma_table_info('items')"), "id,name");
    let (app, wanted) = (rig.app.clone(), folder.clone());
    wait_until(rig.visual, "the Columns folder to lose the column", |visual| {
        app.read_with(visual, |this, _| this.navigator.loaded_children(&wanted).is_some_and(|children| children.len() == 2))
    });
    settle(rig.visual);
    assert_eq!(rig.tree_children(&folder), ["id", "name"]);
    // A view's columns are not renamed or dropped with ALTER TABLE: their only entry is the dependencies.
    let view = oa_table(&rig, "item_names");
    rig.expand(&view);
    let view_folder = NavigatorNodeId::TableFolder { connection: key.clone(), database: "main".into(), schema: "main".into(), object: "item_names".into(), folder: crate::navigator::TableFolder::Columns };
    rig.expand(&view_folder);
    let view_column = NavigatorNodeId::Column { connection: key.clone(), database: "main".into(), schema: "main".into(), object: "item_names".into(), column: "name".into() };
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.object_menu_items(&view_column)), [crate::app::object_actions::ObjectMenuItem::Dependencies]);
}

// ---- C. maintenance ------------------------------------------------------------------------------------------------------

#[gpui::test]
fn sqlite_maintenance_of_the_selected_tables_and_of_the_database_runs_in_a_sql_tab(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let (items, other) = (oa_table(&rig, "items"), oa_table(&rig, "other"));
    // A table offers ANALYZE and REINDEX; VACUUM is the database's.
    b2_select(&rig.app, rig.visual, &[&items]);
    assert_eq!(b2_maintenance_entries(&rig.app, rig.visual, &items), ["maintenance-analyze", "maintenance-reindex"]);
    let database = database_node(&key, "main");
    assert_eq!(b2_maintenance_entries(&rig.app, rig.visual, &database), ["maintenance-vacuum", "maintenance-analyze", "maintenance-reindex"]);
    // The schema row of SQLite is its one database: no second copy of the entries.
    assert!(b2_maintenance_entries(&rig.app, rig.visual, &schema_node(&key, "main", "main")).is_empty());

    // Several tables: one statement each, run as a script in a tab of the table's namespace.
    b2_select(&rig.app, rig.visual, &[&items, &other]);
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name = 'sqlite_stat1'"), "0");
    let (sql, failures) = b2_run_maintenance(&rig.app, rig.visual, &items, "maintenance-analyze");
    assert_eq!(sql, "ANALYZE \"main\".\"items\";\nANALYZE \"main\".\"other\";");
    assert_eq!(failures, 0);
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_stat1 WHERE tbl = 'items'"), "1", "the server analyzed the table");

    // VACUUM needs autocommit: it ran (a transaction around it would have been refused).
    let (sql, failures) = b2_run_maintenance(&rig.app, rig.visual, &database, "maintenance-vacuum");
    assert_eq!(sql, "VACUUM \"main\";");
    assert_eq!(failures, 0, "VACUUM ran in autocommit");
    rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        assert_eq!((tab.connection_id.as_str(), tab.database.as_str()), (key.as_str(), "main"));
    });
}

/// A Production connection asks before the run, like any run from a tab; a read-only one refuses before a tab opens.
#[gpui::test]
fn maintenance_obeys_read_only_and_asks_a_production_connection_first(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let (app, visual, ..) = oa_pg(cx);
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    let table = oa_pg_object(&tables[0]);
    publish_types(&app, visual, true);
    give_profile(&app, visual, OA_PG, typed(PRODUCTION));
    let before = app.read_with(visual, |this, _| this.workspace.tabs().len());
    app.update(visual, |this, cx| this.run_maintenance(crate::sql_ddl::MaintenanceOp::VacuumAnalyze, &table, cx));
    settle(visual);
    app.read_with(visual, |this, _| {
        assert_eq!(this.workspace.tabs().len(), before, "no tab opened on a read-only connection");
        assert!(this.sidebar.notice.as_deref().is_some_and(|notice| notice.contains("Maintenance is")), "{:?}", this.sidebar.notice);
    });
    // Not read-only: the tab opens with the statement and waits for the confirmation instead of running it.
    publish_types(&app, visual, false);
    app.update(visual, |this, cx| this.run_maintenance(crate::sql_ddl::MaintenanceOp::VacuumAnalyze, &table, cx));
    settle(visual);
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("the maintenance tab");
        assert_eq!(tab.sql, format!("VACUUM ANALYZE \"public\".\"{}\";", tables[0]));
        assert_eq!((tab.connection_id.as_str(), tab.database.as_str()), (OA_PG, "warehouse"));
        assert!(matches!(this.workspace.runtime(tab.id).unwrap().query.status(), crate::query::QueryStatus::Idle), "a Production connection asks first");
    });
}

// ---- DuckDB ---------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn duckdb_drops_tables_and_a_schema_and_runs_its_maintenance(cx: &mut TestAppContext) {
    let (path, database) = duckdb_file();
    let _guard = DuckdbFileGuard(path.clone());
    let mut rig = duckdb_rig(cx, &path);
    rig.seed(&format!("{DUCKDB_SEED} CREATE SCHEMA extras; CREATE TABLE extras.t(id INTEGER);"));
    let key = rig.key.clone();
    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    let (main, extras) = (schema_node(&key, &database, "main"), schema_node(&key, &database, "extras"));
    rig.expand(&main);
    let tables = group_node(&key, &database, "main", ObjectGroup::Tables);
    rig.expand(&tables);
    let (items, owners) = (object_node(&key, &database, "main", "items"), object_node(&key, &database, "main", "owners"));

    // Menus: a schema can be dropped (not renamed); the database file has neither.
    let (app, visual) = (rig.app.clone(), &mut *rig.visual);
    let menu = |this: &AppRoot, id: &NavigatorNodeId| this.object_menu_items(id);
    app.read_with(visual, |this, _| {
        assert!(menu(this, &extras).contains(&ObjectMenuItem::DropNamespace(crate::sql_ddl::NamespaceKind::Schema)));
        assert!(!menu(this, &extras).iter().any(|item| matches!(item, ObjectMenuItem::RenameNamespace(_))));
        assert!(!menu(this, &database_node(&key, &database)).iter().any(|item| matches!(item, ObjectMenuItem::DropNamespace(_) | ObjectMenuItem::RenameNamespace(_))));
    });
    assert_eq!(b2_maintenance_entries(&app, visual, &database_node(&key, &database)), ["maintenance-vacuum", "maintenance-analyze", "maintenance-checkpoint"]);
    assert_eq!(b2_maintenance_entries(&app, visual, &items), ["maintenance-analyze"]);

    // The statements are accepted by the real engine.
    for (id, selector) in [(&database_node(&key, &database), "maintenance-vacuum"), (&database_node(&key, &database), "maintenance-analyze"), (&database_node(&key, &database), "maintenance-checkpoint"), (&items, "maintenance-analyze")] {
        let (sql, failures) = b2_run_maintenance(&app, visual, id, selector);
        assert_eq!(failures, 0, "{sql}");
    }

    // Two tables dropped together: one review, DuckDB's transactional DDL (and, as on every dialect, no Rename for the pair).
    b2_select(&app, visual, &[&items, &owners]);
    assert_eq!(b2_entries(&app, visual, &items), ["object-menu-copy", "object-menu-compare", "object-menu-export", "object-menu-transfer", "object-menu-truncate", "object-menu-drop"]);
    oa_menu_on(&app, visual, &items, "object-menu-drop");
    assert_eq!(oa_script(visual), "DROP TABLE \"main\".\"items\";\nDROP TABLE \"main\".\"owners\";");
    assert!(visual.debug_bounds("changes-mode").is_some());
    visual.simulate_keystrokes("escape");
    settle(visual);

    // A schema is dropped with the option to take what is in it; the schema goes from the tree.
    oa_menu_on(&app, visual, &extras, "object-menu-drop");
    assert_eq!(oa_script(visual), "DROP SCHEMA \"extras\";");
    assert!(visual.debug_bounds("changes-option-cascade").is_some());
    oa_click(visual, "changes-option-cascade");
    assert_eq!(oa_script(visual), "DROP SCHEMA \"extras\" CASCADE;");
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-apply");
    let host = oa_host(&app, visual);
    wait_until(visual, "the apply to answer", |visual| host.read_with(visual, |host, _| !host.review_applying()));
    settle(visual);
    let database_node = database_node(&key, &database);
    wait_until(visual, "the database to list its schemas again", |visual| {
        app.read_with(visual, |this, _| this.navigator.loaded_children(&database_node).is_some_and(|children| children.len() == 1))
    });
    assert_eq!(rig_children(&app, visual, &database_node), ["main"]);
}

fn rig_children(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) -> Vec<String> {
    app.read_with(visual, |this, _| {
        this.navigator.loaded_children(id).unwrap_or_default().iter().filter_map(|child| this.navigator.label(child).map(str::to_owned)).collect()
    })
}

// ---- live servers (dedicated tablex-test-* containers; ignored without the URI) ---------------------------------------------

/// Maintenance of two tables, a column renamed and dropped, both tables dropped in one review, and the namespace itself renamed
/// (PostgreSQL schema) and dropped, all through the menus on one live server.
fn live_navigator_batch2(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated tablex-test-* container URI");
        return;
    };
    let postgres = kind == ConnectionKind::Postgres;
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let scratch = format!("cf_b2_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let renamed = format!("{scratch}_r");
    let mut rig = nav_rig(cx, kind, driver, &uri);
    let key = rig.key.clone();
    let _cleanup = OaCleanup(
        rig.session.clone(),
        if postgres {
            vec![format!("DROP SCHEMA IF EXISTS {scratch} CASCADE"), format!("DROP SCHEMA IF EXISTS {renamed} CASCADE")]
        } else {
            vec![format!("DROP DATABASE IF EXISTS {scratch}")]
        },
    );
    let dialect = crate::sql_ddl::dialect_for(kind).unwrap();
    let quote = |name: &str| dialect.quote(name);
    let (ns_database, ns_schema) = if postgres { (database.clone(), scratch.clone()) } else { (scratch.clone(), scratch.clone()) };

    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    let entry = if postgres { "object-menu-new-schema" } else { "object-menu-new-database" };
    oa_menu(&mut rig, &database_node(&key, &database), entry);
    oa_type(rig.visual, "object-name-input", &scratch);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    let namespace = if postgres { schema_node(&key, &database, &scratch) } else { database_node(&key, &scratch) };
    oa_wait_selected(&mut rig, &namespace);

    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.t_a(id int primary key, note varchar(20))"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.t_b(id int primary key)"));
    if !postgres {
        rig.expand(&database_node(&key, &scratch));
    }
    rig.expand(&schema_node(&key, &ns_database, &ns_schema));
    let tables = group_node(&key, &ns_database, &ns_schema, ObjectGroup::Tables);
    rig.expand(&tables);
    let (t_a, t_b) = (object_node(&key, &ns_database, &ns_schema, "t_a"), object_node(&key, &ns_database, &ns_schema, "t_b"));
    assert_eq!(rig.tree_children(&tables), ["t_a", "t_b"]);

    // 1. Maintenance of both tables: PostgreSQL's VACUUM runs in autocommit (a transaction would refuse it); MySQL's CHECK TABLE
    // answers a row per table, which lands in the tab's result.
    let (app, selector) = (rig.app.clone(), if postgres { "maintenance-vacuum-analyze" } else { "maintenance-check" });
    b2_select(&app, rig.visual, &[&t_a, &t_b]);
    let (sql, failures) = b2_run_maintenance(&app, rig.visual, &t_a, selector);
    assert_eq!(failures, 0, "{sql}");
    let names = format!("{}.{}", quote(&scratch), quote("t_a"));
    if postgres {
        assert_eq!(sql, format!("VACUUM ANALYZE {names};\nVACUUM ANALYZE {}.{};", quote(&scratch), quote("t_b")));
    } else {
        assert_eq!(sql, format!("CHECK TABLE {names}, {}.{};", quote(&scratch), quote("t_b")));
        let rows = app.read_with(rig.visual, |this, _| match this.workspace.runtime(this.workspace.active_tab().unwrap().id).unwrap().query.status() {
            crate::query::QueryStatus::Ready { rows } => Some(*rows),
            _ => None,
        });
        assert_eq!(rows, Some(2), "one result row per table");
    }

    // 2. A column renamed and dropped.
    rig.expand(&t_a);
    let folder = NavigatorNodeId::TableFolder { connection: key.clone(), database: ns_database.clone(), schema: ns_schema.clone(), object: "t_a".into(), folder: crate::navigator::TableFolder::Columns };
    rig.expand(&folder);
    let column = |name: &str| NavigatorNodeId::Column { connection: key.clone(), database: ns_database.clone(), schema: ns_schema.clone(), object: "t_a".into(), column: name.into() };
    oa_menu(&mut rig, &column("note"), "object-menu-rename");
    oa_type(rig.visual, "object-name-input", "memo");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert_eq!(oa_script(rig.visual), format!("ALTER TABLE {names} RENAME COLUMN {} TO {};", quote("note"), quote("memo")));
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    let column_count = format!("SELECT count(*) FROM information_schema.columns WHERE table_schema = '{scratch}' AND table_name = 't_a' AND column_name = ");
    assert_eq!(oa_scalar(&mut rig, &format!("{column_count}'memo'")), "1");
    wait_until(rig.visual, "the Columns folder to list the new name", |visual| {
        app.read_with(visual, |this, _| this.navigator.loaded_children(&folder).is_some_and(|children| children.contains(&column("memo"))))
    });
    oa_menu(&mut rig, &column("memo"), "object-menu-drop");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("{column_count}'memo'")), "0");

    // 3. Both tables dropped in one review.
    b2_select(&app, rig.visual, &[&t_a, &t_b]);
    oa_menu(&mut rig, &t_a, "object-menu-drop");
    let second = format!("{}.{}", quote(&scratch), quote("t_b"));
    // PostgreSQL drops the list in one statement; MySQL and MariaDB, which cannot roll DDL back, one table at a time.
    assert_eq!(oa_script(rig.visual), if postgres { format!("DROP TABLE {names}, {second};") } else { format!("DROP TABLE {names};\nDROP TABLE {second};") });
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.tables WHERE table_schema = '{scratch}'")), "0");

    // 4. The namespace: a schema is renamed and dropped (CASCADE is opt in); a database is dropped.
    if postgres {
        oa_menu(&mut rig, &namespace, "object-menu-rename");
        oa_type(rig.visual, "object-name-input", &renamed);
        rig.visual.simulate_keystrokes("enter");
        settle(rig.visual);
        assert_eq!(oa_script(rig.visual), format!("ALTER SCHEMA {} RENAME TO {};", quote(&scratch), quote(&renamed)));
        rig.click("changes-apply");
        oa_wait_ok(&mut rig);
        let moved = schema_node(&key, &database, &renamed);
        oa_wait_selected(&mut rig, &moved);
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.schemata WHERE schema_name = '{scratch}'")), "0");
        oa_menu(&mut rig, &moved, "object-menu-drop");
        assert_eq!(oa_script(rig.visual), format!("DROP SCHEMA {};", quote(&renamed)));
        rig.click("changes-understood");
        rig.click("changes-apply");
        oa_wait_ok(&mut rig);
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.schemata WHERE schema_name = '{renamed}'")), "0");
    } else {
        oa_menu(&mut rig, &namespace, "object-menu-drop");
        assert_eq!(oa_script(rig.visual), format!("DROP DATABASE {};", quote(&scratch)));
        rig.click("changes-understood");
        rig.click("changes-apply");
        oa_wait_ok(&mut rig);
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.schemata WHERE schema_name = '{scratch}'")), "0");
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (container tablex-test-pg)"]
fn live_postgresql_navigator_batch2(cx: &mut TestAppContext) {
    live_navigator_batch2(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (container tablex-test-mysql)"]
fn live_mysql_navigator_batch2(cx: &mut TestAppContext) {
    live_navigator_batch2(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (container tablex-test-mariadb)"]
fn live_mariadb_navigator_batch2(cx: &mut TestAppContext) {
    live_navigator_batch2(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_MARIADB_URI");
}
