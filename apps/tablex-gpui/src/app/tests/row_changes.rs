// Row Changes: the real dialog, opened from the menu of a table row, over an answer of the test's own. What the driver reads from a
// server's log, and that its statements undo the changes, is proved by the driver's live tests; the last test here goes through both.

use crate::app::object_actions::ObjectMenuItem;
use crate::app::row_changes::{last_dialog, Answer, RowChange, RowChangesDialog};

fn rc_change(time: i64, kind: &str, transaction: &str, undo: Option<&str>) -> RowChange {
    let row = |name: &str| serde_json::json!({"id": time, "name": name}).as_object().unwrap().clone();
    RowChange {
        time,
        kind: kind.into(),
        transaction: transaction.into(),
        before: if kind == "insert" { Default::default() } else { row("before") },
        after: if kind == "delete" { Default::default() } else { row("after") },
        changed: if kind == "update" { vec!["name".into()] } else { Vec::new() },
        statement: None,
        undo: undo.map(str::to_owned),
        blocked: undo.is_none().then(|| "image".to_owned()),
    }
}

/// The Postgres fixture said to be MySQL, with an answer for the dialog; the spans asked for are kept.
#[allow(clippy::type_complexity)]
fn rc_rig(cx: &mut TestAppContext, answer: Result<Answer, String>) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, std::sync::Arc<std::sync::Mutex<Vec<Option<u64>>>>) {
    let (app, visual, ..) = oa_pg(cx);
    let asked: std::sync::Arc<std::sync::Mutex<Vec<Option<u64>>>> = Default::default();
    let log = asked.clone();
    app.update(visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().kind = ConnectionKind::Mysql;
        this.row_changes_injected = Some(std::sync::Arc::new(move |span| {
            log.lock().unwrap().push(span);
            answer.clone()
        }));
    });
    (app, visual, asked)
}

fn rc_open(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> gpui::Entity<RowChangesDialog> {
    oa_menu_on(app, visual, &oa_pg_object("orders"), "object-menu-row-changes");
    let dialog = last_dialog().expect("the dialog opened");
    rc_wait(&dialog, visual);
    dialog
}

fn rc_wait(dialog: &gpui::Entity<RowChangesDialog>, visual: &mut gpui::VisualTestContext) {
    wait_until(visual, "the row changes", |visual| !dialog.read_with(visual, |dialog, _| dialog.snapshot().loading));
    settle(visual);
}

fn rc_sample() -> Answer {
    Answer {
        changes: vec![
            rc_change(4, "delete", "log:9", Some("INSERT 4")),
            rc_change(3, "update", "log:9", Some("UPDATE 3")),
            rc_change(2, "update", "log:5", None),
            rc_change(1, "insert", "log:1", Some("DELETE 1")),
        ],
        truncated: false,
    }
}

#[gpui::test]
fn row_changes_are_offered_on_the_tables_of_mysql_and_mariadb_only(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let offered = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, kind: ConnectionKind| {
        app.update(visual, |this, _| {
            this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().kind = kind;
            this.object_menu_items(&oa_pg_object("orders")).contains(&ObjectMenuItem::RowChanges)
        })
    };
    for kind in super::server_tools_coverage_ui::EVERY_KIND {
        assert_eq!(offered(&app, visual, kind), matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb), "{kind:?}");
    }
}

/// BigQuery's table menu: what its driver and dialect can do, and nothing that reads the table by itself.
#[gpui::test]
fn a_bigquery_table_offers_what_bigquery_can_do(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let items = app.update(visual, |this, _| {
        let orders = oa_pg_object("orders");
        let NavigatorNodeId::Object { database, .. } = &orders else { panic!("an object") };
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap();
        (saved.kind, saved.uri) = (ConnectionKind::Bigquery, format!("bigquery://{database}"));
        this.object_menu_items(&orders)
    });
    for offered in [ObjectMenuItem::DuplicateTable, ObjectMenuItem::Truncate, ObjectMenuItem::ImportData, ObjectMenuItem::TransferData, ObjectMenuItem::GenerateTestData, ObjectMenuItem::GenerateCode] {
        assert!(items.contains(&offered), "{offered:?}: {items:?}");
    }
    for hidden in [ObjectMenuItem::Dependencies, ObjectMenuItem::ProfileTable, ObjectMenuItem::RowChanges] {
        assert!(!items.contains(&hidden), "{hidden:?}: {items:?}");
    }
}

/// A project that is only read offers nothing that writes there, says why its rows are not edited, and its names carry it.
#[gpui::test]
fn another_project_of_a_bigquery_connection_offers_no_change(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let orders = oa_pg_object("orders");
    let NavigatorNodeId::Object { connection, database, schema, .. } = orders.clone() else { panic!("an object") };
    let column = NavigatorNodeId::Column { connection: connection.clone(), database: database.clone(), schema: schema.clone(), object: "orders".into(), column: "id".into() };
    let of = |this: &mut AppRoot, uri: &str| {
        let saved = this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap();
        (saved.kind, saved.uri) = (ConnectionKind::Bigquery, uri.into());
    };
    app.update(visual, |this, _| {
        of(this, &format!("bigquery://{database}"));
        assert!(!this.create_menu_kinds(&orders).is_empty() && this.generate_sql_kinds(&orders).len() > 1);
        assert_eq!(this.read_only_project_message(&connection, &database), None);
        let own = this.navigator_name_text(&orders, NameStyle::Qualified).unwrap().unwrap();
        assert!(!own.contains(&database), "{own}");

        of(this, &format!("bigquery://billed?projects={database}"));
        let items = this.object_menu_items(&orders);
        for offered in [ObjectMenuItem::TransferData, ObjectMenuItem::ExportData, ObjectMenuItem::BuildQuery, ObjectMenuItem::CopyObjects] {
            assert!(items.contains(&offered), "{offered:?}: {items:?}");
        }
        for hidden in [ObjectMenuItem::Truncate, ObjectMenuItem::ImportData, ObjectMenuItem::DuplicateTable, ObjectMenuItem::GenerateTestData, ObjectMenuItem::Drop(crate::app::object_actions::ObjectKind::Table)] {
            assert!(!items.contains(&hidden), "{hidden:?}: {items:?}");
        }
        assert_eq!(this.object_menu_items(&column).iter().filter(|item| matches!(item, ObjectMenuItem::DropColumn | ObjectMenuItem::RenameColumn)).count(), 0);
        assert!(this.create_menu_kinds(&orders).is_empty() && this.maintenance_ops_of(&orders).is_empty());
        assert_eq!(this.generate_sql_kinds(&orders).len(), 1, "SELECT only");
        assert!(this.read_only_project_message(&connection, &database).unwrap().contains(&database));
        assert_eq!(this.read_only_project_message(&connection, "billed"), None);

        // Its name says the project, but in an editor that is in it.
        let named = this.navigator_name_text(&orders, NameStyle::Qualified).unwrap().unwrap();
        assert!(named.contains(&database) && named.ends_with(&own), "{named}");
        let dropped = |this: &AppRoot, scope: &str| {
            let scope = crate::app::sidebar_names::EditorScope { connection: connection.clone(), database: scope.into(), schema: None };
            this.editor_drop_text(&orders, &scope).unwrap().unwrap()
        };
        assert_eq!((dropped(this, "billed"), dropped(this, ""), dropped(this, &database)), (named.clone(), named, own));
    });
}

#[gpui::test]
fn row_changes_are_ticked_and_opened_as_a_script_that_is_not_run(cx: &mut TestAppContext) {
    let (app, visual, asked) = rc_rig(cx, Ok(rc_sample()));
    let dialog = rc_open(&app, visual);
    let snapshot = |visual: &mut gpui::VisualTestContext| dialog.read_with(visual, |dialog, _| dialog.snapshot());
    assert_eq!(asked.lock().unwrap().as_slice(), [Some(3_600)], "the last hour first");
    assert_eq!(snapshot(visual).span, Some(3_600));
    assert_eq!(snapshot(visual).rows, ["id 4 · name before", "id 3 · name: before → after", "id 2 · name: before → after", "id 1 · name after"]);
    // A change without an undo cannot be ticked; All ticks the others.
    oa_click(visual, "row-change-tick-2");
    assert!(snapshot(visual).ticked.is_empty());
    oa_click(visual, "row-changes-tick-all");
    assert_eq!(snapshot(visual).ticked, [0, 1, 3]);
    oa_click(visual, "row-changes-tick-all");
    assert!(snapshot(visual).ticked.is_empty());
    // The rest of a transaction, from one of its changes.
    oa_click(visual, "row-change-1");
    assert!(visual.debug_bounds("row-change-undo-query-command").is_some(), "the undo of the change clicked");
    oa_click(visual, "row-changes-transaction");
    assert_eq!(snapshot(visual).ticked, [0, 1]);
    oa_click(visual, "row-change-tick-3");
    oa_click(visual, "row-changes-script");
    let sql = app.read_with(visual, |this, _| this.workspace.active_tab().expect("a new tab").sql.clone());
    let lines: Vec<&str> = sql.lines().filter(|line| !line.starts_with("--")).collect();
    assert_eq!(lines, ["START TRANSACTION;", "INSERT 4;", "UPDATE 3;", "DELETE 1;", "COMMIT;"]);
    assert!(visual.debug_bounds("row-changes-body").is_none(), "the dialog closed");
}

#[gpui::test]
fn row_changes_say_why_the_log_cannot_be_read(cx: &mut TestAppContext) {
    let (app, visual, asked) = rc_rig(cx, Err("the server does not write a binary log (log_bin is OFF)".into()));
    let dialog = rc_open(&app, visual);
    assert!(visual.debug_bounds("row-changes-error").is_some());
    assert!(dialog.read_with(visual, |dialog, _| dialog.snapshot().error).unwrap().contains("log_bin"));
    oa_click(visual, "row-changes-refresh");
    rc_wait(&dialog, visual);
    assert_eq!(asked.lock().unwrap().len(), 2, "Refresh reads again");
}

/// Changes made on a live server, undone by running the script the dialog opens (`uri_env`: an account that may read the log).
fn live_row_changes(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), uri_env: &str) {
    let Some(uri) = vc_uri(uri_env) else { return };
    let database = vc_database(&uri);
    let table = vc_name("rowlog");
    let mut rig = nav_rig(cx, kind, driver, &uri);
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP TABLE {table}")]);
    let all = format!("SELECT GROUP_CONCAT(CONCAT_WS(':', id, name, note, seen) ORDER BY id SEPARATOR ' ') FROM {table}");
    // MariaDB logs most statements as they were sent unless told otherwise; those are listed without an undo.
    run_confirmed(&mut rig, "SET SESSION binlog_format = 'ROW'");
    run_confirmed(&mut rig, &format!("CREATE TABLE {table} (id INT PRIMARY KEY, name VARCHAR(40), note TEXT, seen TIMESTAMP NULL)"));
    run_confirmed(&mut rig, &format!("INSERT INTO {table} VALUES (1, 'one', 'it''s; a \\\\ note', '2026-01-02 03:04:05'), (2, 'two', NULL, NULL)"));
    let before = oa_scalar(&mut rig, &all);
    for change in ["UPDATE {t} SET name = 'changed', note = NULL WHERE id = 1", "DELETE FROM {t} WHERE id = 2", "INSERT INTO {t} VALUES (3, 'three', NULL, NULL)"] {
        run_confirmed(&mut rig, &change.replace("{t}", &table));
    }
    assert_ne!(oa_scalar(&mut rig, &all), before);
    let id = object_node(&rig.key, &database, "", &table);
    let app = rig.app.clone();
    let offered = app.read_with(rig.visual, |this, _| this.row_changes_origin_of(&id).is_some());
    assert!(offered);
    app.update_in(rig.visual, |this, window, cx| this.open_row_changes(&id, window, cx));
    let dialog = last_dialog().expect("the dialog opened");
    rc_wait(&dialog, rig.visual);
    let read = dialog.read_with(rig.visual, |dialog, _| dialog.snapshot());
    assert_eq!(read.error, None);
    // The newest first: the three changes, the two rows the table started with, its CREATE TABLE.
    assert_eq!(read.rows.len(), 6, "{:?}", read.rows);
    assert!(read.rows[0].starts_with("id 3") && read.rows[1].starts_with("id 2") && read.rows[2].starts_with("id 1 · name: one → changed · note:"), "{:?}", read.rows);
    for at in ["row-change-tick-0", "row-change-tick-1", "row-change-tick-2"] {
        oa_click(rig.visual, at);
    }
    oa_click(rig.visual, "row-changes-script");
    let script = app.read_with(rig.visual, |this, _| this.workspace.active_tab().expect("a new tab").sql.clone());
    assert_ne!(oa_scalar(&mut rig, &all), before, "opening the script runs nothing");
    for statement in script.lines().filter(|line| !line.starts_with("--")) {
        run_confirmed(&mut rig, statement);
    }
    assert_eq!(oa_scalar(&mut rig, &all), before, "{script}");
}

#[gpui::test]
#[ignore = "needs a dedicated MySQL server (TABLEX_TEST_MYSQL_URI)"]
fn live_row_changes_of_mysql_are_undone_by_the_script(cx: &mut TestAppContext) {
    live_row_changes(cx, ConnectionKind::Mysql, MYSQL_DRIVER, "TABLEX_TEST_MYSQL_URI");
}

#[gpui::test]
#[ignore = "needs a dedicated MariaDB server with a row binary log (TABLEX_TEST_MARIADB_LOG_URI)"]
fn live_row_changes_of_mariadb_are_undone_by_the_script(cx: &mut TestAppContext) {
    live_row_changes(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_MARIADB_LOG_URI");
}
