// Live verification of the 0.1.15 navigator and Map work on ClickHouse and SQL Server (slot c). Everything here is `#[ignore]`d
// and needs a server of its own:
//
//   TABLEX_TEST_CLICKHOUSE_URI=clickhouse://tablex:tablex@HOST:PORT/tablex
//   TABLEX_TEST_MSSQL_URI='sqlserver://sa:<password>@HOST:PORT/tablex?trustServerCertificate=true'   (database `tablex` exists)
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 -E 'test(live_verify_c)'
//
// Every database, schema and table the tests create has a unique `cf_vc_` name and is dropped again, pass or fail.

fn vc_uri(env: &str) -> Option<String> {
    let uri = std::env::var(env).ok();
    if uri.is_none() {
        eprintln!("skipped: set {env} to a dedicated test server URI");
    }
    uri
}

fn vc_name(prefix: &str) -> String {
    format!("{prefix}_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8])
}

/// The database of a URI (`scheme://user:pw@host:port/<database>?query`).
fn vc_database(uri: &str) -> String {
    uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string()
}

/// The review of the open dialog: (text of the report, failed), once the apply answered.
fn vc_report(rig: &mut SqlRig<'_>) -> (String, bool) {
    oa_host(&rig.app, rig.visual).read_with(rig.visual, |host, _| host.review_report()).expect("a report")
}

/// The name dialog of a Duplicate Table on `table`: `copy_rows` ticks the box, the default name is taken; returns the review's SQL.
fn vc_duplicate(rig: &mut SqlRig<'_>, table: &NavigatorNodeId, copy_rows: bool) -> String {
    b3_open_duplicate(&rig.app, rig.visual, table);
    if copy_rows {
        oa_click(rig.visual, "duplicate-copy-rows");
    }
    rig.click("object-name-submit");
    settle(rig.visual);
    oa_script(rig.visual)
}

/// The statements of a review script (ended by `;` at the end of a line).
fn vc_statements(script: &str) -> usize {
    script.lines().filter(|line| line.trim_end().ends_with(';')).count()
}

// ---- ClickHouse ------------------------------------------------------------------------------------------------------------

#[gpui::test]
#[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI (a ClickHouse server of its own)"]
fn live_verify_c_clickhouse_navigator_duplicate_bulk_rename_and_drop(cx: &mut TestAppContext) {
    use crate::sql_ddl::{MaintenanceOp, NamespaceKind as Ns};
    let Some(uri) = vc_uri("TABLEX_TEST_CLICKHOUSE_URI") else { return };
    let database = vc_database(&uri);
    let scratch = vc_name("cf_vc_ch");
    let renamed = format!("{scratch}_r");
    let mut rig = nav_rig(cx, ConnectionKind::Clickhouse, CLICKHOUSE_DRIVER, &uri);
    let key = rig.key.clone();
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP DATABASE IF EXISTS {scratch}"), format!("DROP DATABASE IF EXISTS {renamed}")]);

    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));

    // Create Database (the menu), then the scratch tables: `orders` with a key column, `orders_f` for the failing copy, two for the
    // bulk actions.
    oa_menu(&mut rig, &database_node(&key, &database), "object-menu-new-database");
    oa_type(rig.visual, "object-name-input", &scratch);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &database_node(&key, &scratch));
    // The engine of a database created by tablex: Atomic is what RENAME DATABASE needs.
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT engine FROM system.databases WHERE name = '{scratch}'")), "Atomic");
    for name in ["orders", "orders_f", "bulk_a", "bulk_b"] {
        run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.{name}(id Int32, customer_id Int32, note String DEFAULT 'x') ENGINE = MergeTree ORDER BY id"));
        run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.{name} VALUES (1, 1, 'a'), (2, 2, 'b'), (3, 0, 'c')"));
    }
    rig.expand(&database_node(&key, &scratch));
    rig.expand(&schema_node(&key, &scratch, &scratch));
    let tables = group_node(&key, &scratch, &scratch, ObjectGroup::Tables);
    rig.expand(&tables);
    assert_eq!(rig.tree_children(&tables), ["bulk_a", "bulk_b", "orders", "orders_f"]);
    let node = |name: &str| object_node(&key, &scratch, &scratch, name);
    let app = rig.app.clone();

    // 1. Maintenance is not offered: not for a table, not for several, not for the database, and the menu shows no entry.
    for id in [node("orders"), database_node(&key, &scratch), schema_node(&key, &scratch, &scratch)] {
        assert!(app.read_with(rig.visual, |this, _| this.maintenance_ops_of(&id)).is_empty(), "{id:?}");
    }
    b2_select(&app, rig.visual, &[&node("bulk_a"), &node("bulk_b")]);
    assert!(app.read_with(rig.visual, |this, _| this.maintenance_ops_of(&node("bulk_a"))).is_empty());
    assert!(b2_maintenance_entries(&app, rig.visual, &node("bulk_a")).is_empty(), "no Maintenance entry on a selection");
    assert!(b2_maintenance_entries(&app, rig.visual, &node("orders")).is_empty(), "no Maintenance entry on a table");
    assert!(b2_maintenance_entries(&app, rig.visual, &database_node(&key, &scratch)).is_empty(), "no Maintenance entry on a database");
    assert!(MaintenanceOp::ALL.iter().all(|op| rig.visual.debug_bounds(op.selector()).is_none()));
    // What the database row offers: rename and drop of a database, no schema ones.
    let items = app.read_with(rig.visual, |this, _| this.object_menu_items(&database_node(&key, &scratch)));
    assert!(items.contains(&ObjectMenuItem::RenameNamespace(Ns::Database)) && items.contains(&ObjectMenuItem::DropNamespace(Ns::Database)), "{items:?}");
    b2_select(&app, rig.visual, &[&node("orders")]);

    // 2. Duplicate Table, structure only: no BEGIN, no INSERT; the engine is not copied and the note says so.
    let script = vc_duplicate(&mut rig, &node("orders"), false);
    eprintln!("--- duplicate (structure) ---\n{script}");
    assert!(script.contains("orders_copy") && !script.contains("INSERT INTO") && !script.contains("BEGIN"), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &node("orders_copy"));
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {scratch}.orders_copy")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT engine FROM system.tables WHERE database = '{scratch}' AND name = 'orders_copy'")), "MergeTree");
    let sorting_key = oa_scalar(&mut rig, &format!("SELECT sorting_key FROM system.tables WHERE database = '{scratch}' AND name = 'orders_copy'"));
    assert_eq!(sorting_key.trim_matches(['(', ')']), "id", "the ORDER BY is carried over ({sorting_key})");

    // 3. Duplicate Table with its rows: one INSERT ... SELECT, no BEGIN / COMMIT, every row copied.
    let script = vc_duplicate(&mut rig, &node("orders"), true);
    eprintln!("--- duplicate (copy rows) ---\n{script}");
    assert!(script.contains("orders_copy2") && script.contains("INSERT INTO") && !script.contains("BEGIN") && !script.contains("COMMIT"), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &node("orders_copy2"));
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {scratch}.orders_copy2")), "3");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT arrayStringConcat(groupArray(note), ',') FROM (SELECT note FROM {scratch}.orders_copy2 ORDER BY id)")), "a,b,c");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {scratch}.orders")), "3", "the original is untouched");

    // 4. One by one, with a report that says what ran and what failed: the source goes away behind the dialog's back, so the CREATE
    // runs and the INSERT ... SELECT is refused. No rollback is claimed, the empty copy stays.
    let script = vc_duplicate(&mut rig, &node("orders_f"), true);
    let statements = vc_statements(&script);
    eprintln!("--- duplicate (failing rows), {statements} statements ---\n{script}");
    assert!(script.contains("orders_f_copy") && script.contains("INSERT INTO") && !script.contains("BEGIN"), "{script}");
    exec_confirmed(&rig.session, &format!("DROP TABLE {scratch}.orders_f"));
    rig.click("changes-apply");
    oa_wait_applied(&mut rig);
    let (report, failed) = vc_report(&mut rig);
    eprintln!("--- the report ---\n{report}");
    assert!(failed, "the apply failed: {report}");
    assert!(report.contains(&format!("Statement {statements} of {statements} failed")), "the INSERT is the last statement: {report}");
    assert!(!report.contains("rolled back"), "ClickHouse has no rollback to claim: {report}");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM system.tables WHERE database = '{scratch}' AND name = 'orders_f_copy'")), "1", "what ran stays");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {scratch}.orders_f_copy")), "0");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);

    // 5. Bulk Truncate of two selected tables, then bulk Drop (a ClickHouse database has no transaction: statement by statement).
    b2_select(&app, rig.visual, &[&node("bulk_a"), &node("bulk_b")]);
    oa_menu(&mut rig, &node("bulk_a"), "object-menu-truncate");
    let script = oa_script(rig.visual);
    eprintln!("--- bulk truncate ---\n{script}");
    assert!(script.contains(&format!("TRUNCATE TABLE `{scratch}`.`bulk_a`")) && script.contains(&format!("TRUNCATE TABLE `{scratch}`.`bulk_b`")) && !script.contains("BEGIN"), "{script}");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {scratch}.bulk_a")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {scratch}.bulk_b")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {scratch}.orders")), "3", "an unselected table keeps its rows");
    b2_select(&app, rig.visual, &[&node("bulk_a"), &node("bulk_b")]);
    oa_menu(&mut rig, &node("bulk_a"), "object-menu-drop");
    let script = oa_script(rig.visual);
    eprintln!("--- bulk drop ---\n{script}");
    assert!(script.contains("bulk_a") && script.contains("bulk_b") && !script.contains("BEGIN"), "{script}");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM system.tables WHERE database = '{scratch}' AND name LIKE 'bulk%'")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM system.tables WHERE database = '{scratch}' AND name = 'orders'")), "1");

    // 6. Rename Database: RENAME DATABASE on the Atomic engine moves the tables with it.
    let before = oa_scalar(&mut rig, &format!("SELECT count() FROM system.tables WHERE database = '{scratch}'"));
    oa_menu(&mut rig, &database_node(&key, &scratch), "object-menu-rename");
    assert!(rig.visual.debug_bounds("object-name-blocked").is_none(), "ClickHouse does not refuse the database the session is in");
    oa_type(rig.visual, "object-name-input", &renamed);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    assert_eq!(script, format!("RENAME DATABASE `{scratch}` TO `{renamed}`;"), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &database_node(&key, &renamed));
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM system.databases WHERE name = '{scratch}'")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT engine FROM system.databases WHERE name = '{renamed}'")), "Atomic");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM system.tables WHERE database = '{renamed}'")), before, "the tables moved with the database");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM {renamed}.orders")), "3");

    // 7. Drop Database.
    oa_menu(&mut rig, &database_node(&key, &renamed), "object-menu-drop");
    assert_eq!(oa_script(rig.visual), format!("DROP DATABASE `{renamed}`;"));
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count() FROM system.databases WHERE name = '{renamed}'")), "0");

    // 8. The server never heard a BEGIN / COMMIT / ROLLBACK from any of it.
    run_confirmed(&mut rig, "SYSTEM FLUSH LOGS");
    let sent = oa_scalar(
        &mut rig,
        "SELECT count() FROM system.query_log WHERE position(lower(query), 'begin') = 1 OR position(lower(query), 'commit') = 1 OR position(lower(query), 'rollback') = 1 OR position(lower(query), 'start transaction') = 1",
    );
    assert_eq!(sent, "0", "a transaction statement reached ClickHouse");
    eprintln!("navigator errors the Error Log heard of: {:?}", rig.navigator_errors());
}

// ---- SQL Server: navigator ---------------------------------------------------------------------------------------------------

/// `DROP DATABASE` that works while a session of the test is still connected to it.
fn vc_drop_database_sql(name: &str) -> String {
    format!("IF DB_ID(N'{name}') IS NOT NULL BEGIN ALTER DATABASE [{name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{name}]; END")
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server of its own, database tablex)"]
fn live_verify_c_mssql_navigator_duplicate_bulk_schema_and_database(cx: &mut TestAppContext) {
    use crate::sql_ddl::NamespaceKind as Ns;
    let Some(uri) = vc_uri("TABLEX_TEST_MSSQL_URI") else { return };
    let database = vc_database(&uri);
    let scratch = vc_name("cf_vc_ms");
    let renamed = format!("{scratch}_r");
    let mut rig = nav_rig(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), &uri);
    let key = rig.key.clone();
    let _cleanup = OaCleanup(rig.session.clone(), vec![vc_drop_database_sql(&scratch), vc_drop_database_sql(&renamed)]);

    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    assert!(app_has_items(&rig, &database_node(&key, &database), ObjectMenuItem::NewNamespace(Ns::Database)), "SQL Server creates a database");

    oa_menu(&mut rig, &database_node(&key, &database), "object-menu-new-database");
    oa_type(rig.visual, "object-name-input", &scratch);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    eprintln!("--- new database ---\n{script}");
    assert_eq!(script, format!("CREATE DATABASE [{scratch}];"));
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &database_node(&key, &scratch));

    let sql = |rig: &mut SqlRig<'_>, text: &str| run_confirmed(rig, &text.replace("{s}", &scratch));
    sql(&mut rig, "CREATE TABLE {s}.dbo.customers(id int primary key)");
    sql(&mut rig, "CREATE TABLE {s}.dbo.orders(id int identity(1,1) primary key, customer_id int, note varchar(50) not null default 'x', constraint orders_customer_fk foreign key (customer_id) references {s}.dbo.customers(id))");
    sql(&mut rig, "CREATE INDEX orders_by_note ON {s}.dbo.orders(note)");
    sql(&mut rig, "CREATE UNIQUE INDEX orders_cust ON {s}.dbo.orders(customer_id)");
    sql(&mut rig, "INSERT INTO {s}.dbo.customers VALUES (1), (2), (3)");
    sql(&mut rig, "INSERT INTO {s}.dbo.orders(customer_id, note) VALUES (1, 'a'), (2, 'b'), (NULL, 'c')");
    // A parent and a child for the bulk drop, a schema with nothing in it and one that holds a table.
    sql(&mut rig, "CREATE TABLE {s}.dbo.bulk_parent(id int primary key)");
    sql(&mut rig, "CREATE TABLE {s}.dbo.bulk_child(id int primary key, parent_id int not null, constraint bulk_child_fk foreign key (parent_id) references {s}.dbo.bulk_parent(id))");
    sql(&mut rig, "EXEC {s}.sys.sp_executesql N'CREATE SCHEMA empty_s'");
    sql(&mut rig, "EXEC {s}.sys.sp_executesql N'CREATE SCHEMA full_s'");
    sql(&mut rig, "CREATE TABLE {s}.full_s.keep(id int)");
    rig.expand(&database_node(&key, &scratch));
    rig.expand(&schema_node(&key, &scratch, "dbo"));
    let tables = group_node(&key, &scratch, "dbo", ObjectGroup::Tables);
    rig.expand(&tables);
    let node = |name: &str| object_node(&key, &scratch, "dbo", name);
    let app = rig.app.clone();
    eprintln!("tables listed: {:?}", rig.tree_children(&tables));

    // 1. Duplicate Table with its rows, on a table with an IDENTITY column and a foreign key.
    let script = vc_duplicate(&mut rig, &node("orders"), true);
    eprintln!("--- duplicate (copy rows) ---\n{script}");
    assert!(script.contains("orders_copy") && script.contains("BEGIN TRY") && script.contains("SET IDENTITY_INSERT") && script.contains("BEGIN CATCH") && script.contains("THROW"), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &node("orders_copy"));
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.dbo.orders_copy")), "3");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT string_agg(CAST(id AS varchar(10)), ',') WITHIN GROUP (ORDER BY id) FROM {scratch}.dbo.orders_copy")), "1,2,3", "the identity values are the original's");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.sys.foreign_keys WHERE parent_object_id = OBJECT_ID('{scratch}.dbo.orders_copy')")), "1");
    // Recorded, not asserted on the spot: the rest of the run does not depend on it.
    let mut known_bugs: Vec<String> = Vec::new();
    let copied_indexes = oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.sys.indexes WHERE object_id = OBJECT_ID('{scratch}.dbo.orders_copy') AND name IN ('orders_by_note', 'orders_cust')"));
    eprintln!("indexes the copy has of the original's two: {copied_indexes}");
    if copied_indexes != "2" {
        known_bugs.push(format!("the copy has {copied_indexes} of the original's 2 indexes"));
    }
    // The copy's own identity moved past the rows it was given.
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.dbo.orders_copy(customer_id, note) VALUES (3, 'new')"));
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT max(id) FROM {scratch}.dbo.orders_copy")), "4");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.dbo.orders")), "3", "the original is untouched");

    // 2. A copy whose rows are refused (an orphan row the original was given with the key check off): the CATCH rethrows, the
    // transaction is rolled back, so the new table is gone too, and the report says so.
    run_confirmed(&mut rig, &format!("ALTER TABLE {scratch}.dbo.orders NOCHECK CONSTRAINT orders_customer_fk"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.dbo.orders(customer_id, note) VALUES (99, 'orphan')"));
    let script = vc_duplicate(&mut rig, &node("orders"), true);
    assert!(script.contains("INSERT INTO"), "{script}");
    eprintln!("--- duplicate (failing rows) ---\n{script}");
    rig.click("changes-apply");
    oa_wait_applied(&mut rig);
    let (report, failed) = vc_report(&mut rig);
    eprintln!("--- the report ---\n{report}");
    assert!(failed && report.contains("failed"), "{report}");
    assert!(report.contains("rolled back"), "SQL Server rolls the change-set back: {report}");
    let copy_name = if script.contains("orders_copy3") { "orders_copy3" } else { "orders_copy2" };
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.sys.tables WHERE name = '{copy_name}'")), "0", "the rolled back table is gone ({copy_name})");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);

    // 3. Bulk Drop of a parent and its child, the parent selected first: the child goes first.
    b2_select(&app, rig.visual, &[&node("bulk_parent"), &node("bulk_child")]);
    oa_menu(&mut rig, &node("bulk_parent"), "object-menu-drop");
    let script = oa_script(rig.visual);
    eprintln!("--- bulk drop ---\n{script}");
    let (child, parent) = (script.find("bulk_child").expect("the child"), script.find("bulk_parent").expect("the parent"));
    assert!(child < parent, "children first: {script}");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.sys.tables WHERE name LIKE 'bulk[_]%'")), "0");

    // 4. Schemas: a schema row offers Drop and not Rename; an empty one is dropped, one that holds a table is refused by the
    // server and nothing changes.
    let schemas = rig.tree_children(&database_node(&key, &scratch));
    eprintln!("schemas listed: {schemas:?}");
    let items = app.read_with(rig.visual, |this, _| this.object_menu_items(&schema_node(&key, &scratch, "empty_s")));
    assert!(items.contains(&ObjectMenuItem::DropNamespace(Ns::Schema)) && !items.contains(&ObjectMenuItem::RenameNamespace(Ns::Schema)), "{items:?}");
    oa_menu(&mut rig, &schema_node(&key, &scratch, "empty_s"), "object-menu-drop");
    let script = oa_script(rig.visual);
    eprintln!("--- drop schema ---\n{script}");
    assert_eq!(script, "DROP SCHEMA [empty_s];");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.sys.schemas WHERE name = 'empty_s'")), "0");
    oa_menu(&mut rig, &schema_node(&key, &scratch, "full_s"), "object-menu-drop");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_applied(&mut rig);
    let (report, failed) = vc_report(&mut rig);
    eprintln!("--- the refused schema drop ---\n{report}");
    assert!(failed, "{report}");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.sys.schemas WHERE name = 'full_s'")), "1");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);

    // 5. Database: Rename (MODIFY NAME) and Drop of the scratch one.
    oa_menu(&mut rig, &database_node(&key, &scratch), "object-menu-rename");
    assert!(rig.visual.debug_bounds("object-name-blocked").is_none(), "the connection is in another database");
    oa_type(rig.visual, "object-name-input", &renamed);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    eprintln!("--- rename database ---\n{script}");
    assert_eq!(script, format!("ALTER DATABASE [{scratch}] MODIFY NAME = [{renamed}];"));
    rig.click("changes-apply");
    oa_wait_applied(&mut rig);
    let (report, failed) = vc_report(&mut rig);
    eprintln!("--- the rename report ---\n{report}");
    assert!(!failed, "{report}");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM sys.databases WHERE name = '{scratch}'")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM sys.databases WHERE name = '{renamed}'")), "1");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {renamed}.sys.tables WHERE name = 'orders_copy'")), "1", "the tables moved with it");
    oa_wait_selected(&mut rig, &database_node(&key, &renamed));
    oa_menu(&mut rig, &database_node(&key, &renamed), "object-menu-drop");
    let script = oa_script(rig.visual);
    eprintln!("--- drop database ---\n{script}");
    assert_eq!(script, format!("DROP DATABASE [{renamed}];"));
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_applied(&mut rig);
    let (report, failed) = vc_report(&mut rig);
    eprintln!("--- the drop report ---\n{report}");
    assert!(!failed, "{report}");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM sys.databases WHERE name = '{renamed}'")), "0");

    // 6. The database the connection is in: Rename is explained and refused before a review, Drop gives no review either.
    oa_menu(&mut rig, &database_node(&key, &database), "object-menu-rename");
    assert!(rig.visual.debug_bounds("object-name-blocked").is_some(), "the connection's own database is explained");
    oa_type(rig.visual, "object-name-input", &format!("{database}_x"));
    oa_click(rig.visual, "object-name-submit");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("object-name-error").is_some(), "and refused");
    assert!(rig.visual.debug_bounds("changes-subject").is_none(), "no review was opened");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    oa_menu(&mut rig, &database_node(&key, &database), "object-menu-drop");
    assert!(rig.visual.debug_bounds("changes-subject").is_none(), "no review was opened");
    let notice = app.read_with(rig.visual, |this, _| this.sidebar.notice.clone());
    eprintln!("sidebar notice: {notice:?}");
    assert!(notice.as_deref().is_some_and(|notice| notice.contains(&format!("connected to {database}"))), "{notice:?}");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM sys.databases WHERE name = '{database}'")), "1", "the connection's database is still there");
    eprintln!("navigator errors the Error Log heard of: {:?}", rig.navigator_errors());
    assert!(known_bugs.is_empty(), "{known_bugs:?}");
}

fn app_has_items(rig: &SqlRig<'_>, id: &NavigatorNodeId, wanted: ObjectMenuItem) -> bool {
    rig.app.read_with(rig.visual, |this, _| this.object_menu_items(id)).contains(&wanted)
}

// ---- SQL Server: IDENTITY_INSERT on one session -------------------------------------------------------------------------------

/// Drops what the identity tests made, pass or fail.
struct VcMssqlCleanup<'a>(&'a engine_driver_conformance::harness::Ctx<'a>, Vec<String>);

impl Drop for VcMssqlCleanup<'_> {
    fn drop(&mut self) {
        self.0.cleanup(&self.1);
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server of its own, database tablex)"]
fn live_verify_c_mssql_identity_insert_is_off_on_the_session_after_a_failed_copy() {
    use engine_driver_conformance::fixtures::MssqlFixture;
    use engine_driver_conformance::harness::{Ctx, Failure};

    use crate::sql_ddl::apply::apply;
    use crate::sql_ddl::duplicate::{copy_rows_statements, duplicate_table};
    use crate::sql_ddl::{dialect_for, plan, Change, TableId};

    let Some(uri) = vc_uri("TABLEX_TEST_MSSQL_URI") else { return };
    let dylib = crate::sql_ddl::live::dylib("dbengine-mssql", "dbengine_mssql", &[]);
    let ctx = Ctx::load(&dylib, &uri, &MssqlFixture).expect("load the driver");
    let unique = ctx.unique();
    let mut conn = ctx.connect().expect("connect");
    let (src, dst, par, chi, copy, ctl) = (
        format!("vc_src_{unique}"),
        format!("vc_dst_{unique}"),
        format!("vc_par_{unique}"),
        format!("vc_chi_{unique}"),
        format!("vc_chi_copy_{unique}"),
        format!("vc_ctl_{unique}"),
    );
    let _cleanup = VcMssqlCleanup(
        &ctx,
        [&copy, &chi, &par, &ctl, &dst, &src].iter().map(|table| format!("DROP TABLE IF EXISTS dbo.{table}")).collect(),
    );
    let message = |failure: Failure| match failure {
        Failure::Fail(text) | Failure::Skip(text) => text,
    };
    let dialect = dialect_for(ConnectionKind::Mssql).unwrap();
    let id = |name: &str| TableId { schema: Some("dbo".into()), name: name.into() };

    conn.exec(&format!("CREATE TABLE dbo.{src}(id int IDENTITY(1,1) PRIMARY KEY, note varchar(20) NOT NULL)")).unwrap();
    conn.exec(&format!("INSERT INTO dbo.{src}(note) VALUES ('a'), ('b'), ('c')")).unwrap();
    conn.exec(&format!("CREATE TABLE dbo.{dst}(id int IDENTITY(1,1) PRIMARY KEY, note varchar(20) NOT NULL)")).unwrap();
    conn.exec(&format!("INSERT INTO dbo.{dst}(note) VALUES ('seed')")).unwrap();

    // Control: without the CATCH, a failed INSERT leaves IDENTITY_INSERT ON for the session (the setting is not part of a
    // transaction), and an INSERT without an id is refused. This is what the wrapper protects from.
    conn.exec(&format!("SET IDENTITY_INSERT dbo.{dst} ON")).unwrap();
    let failure = conn.exec(&format!("INSERT INTO dbo.{dst}(id, note) SELECT id, note FROM dbo.{src}")).expect_err("the id 1 is taken");
    eprintln!("control: the copy fails with: {}", message(failure));
    let refused = conn.exec(&format!("INSERT INTO dbo.{dst}(note) VALUES ('no id')")).expect_err("IDENTITY_INSERT is still ON");
    let refused = message(refused);
    eprintln!("control: an insert without an id is refused with: {refused}");
    assert!(refused.to_ascii_lowercase().contains("identity"), "{refused}");
    conn.exec(&format!("SET IDENTITY_INSERT dbo.{dst} OFF")).unwrap();
    conn.exec(&format!("INSERT INTO dbo.{dst}(note) VALUES ('no id')")).unwrap();
    conn.exec(&format!("DELETE FROM dbo.{dst}")).unwrap();
    conn.exec(&format!("SET IDENTITY_INSERT dbo.{dst} ON; INSERT INTO dbo.{dst}(id, note) VALUES (1, 'seed'); SET IDENTITY_INSERT dbo.{dst} OFF")).unwrap();

    // The product's batch, with the same failing INSERT (the id 1 exists in the target): it fails, and the session's setting is OFF.
    let rows = Change::CopyRows { table: id(&dst), from: id(&src), columns: vec!["id".into(), "note".into()], identity: vec!["id".into()] };
    let statements = copy_rows_statements(dialect, &rows).expect("the statements");
    assert_eq!(statements.len(), 1, "one batch: {statements:?}");
    eprintln!("copy batch: {}", statements[0]);
    let failure = conn.exec(&statements[0]).expect_err("the id 1 is taken");
    let failure = message(failure);
    eprintln!("the wrapped copy fails with: {failure}");
    assert!(failure.contains("PRIMARY KEY") || failure.contains("duplicate"), "the original error is rethrown: {failure}");
    conn.exec(&format!("INSERT INTO dbo.{dst}(note) VALUES ('after the failure')")).unwrap_or_else(|failure| panic!("IDENTITY_INSERT is still ON: {}", message(failure)));
    assert_eq!(conn.scalar(&format!("SELECT count(*) FROM dbo.{dst}")).unwrap(), "2");
    // And ON for another table is allowed (it would be refused while another table of the session has it on).
    conn.exec(&format!("SET IDENTITY_INSERT dbo.{src} ON")).unwrap();
    conn.exec(&format!("SET IDENTITY_INSERT dbo.{src} OFF")).unwrap();
    // A successful run of the same batch: into an empty target, the values are the source's and the setting ends OFF too.
    conn.exec(&format!("DELETE FROM dbo.{dst}")).unwrap();
    conn.exec(&statements[0]).unwrap_or_else(|failure| panic!("{}", message(failure)));
    assert_eq!(conn.scalar(&format!("SELECT string_agg(CAST(id AS varchar(10)), ',') WITHIN GROUP (ORDER BY id) FROM dbo.{dst}")).unwrap(), "1,2,3");
    conn.exec(&format!("INSERT INTO dbo.{dst}(note) VALUES ('d')")).unwrap();
    assert_eq!(conn.scalar(&format!("SELECT max(id) FROM dbo.{dst}")).unwrap(), "4");

    // The whole Duplicate Table change-set through the product's planner and apply, with a failing INSERT (an orphan row the original was
    // given with the key check off): rolled back, and the same session is clean afterwards.
    conn.exec(&format!("CREATE TABLE dbo.{par}(id int PRIMARY KEY)")).unwrap();
    conn.exec(&format!("INSERT INTO dbo.{par} VALUES (1)")).unwrap();
    conn.exec(&format!("CREATE TABLE dbo.{chi}(id int IDENTITY(1,1) PRIMARY KEY, par int, note varchar(20), CONSTRAINT fk_{chi} FOREIGN KEY (par) REFERENCES dbo.{par}(id))")).unwrap();
    conn.exec(&format!("CREATE INDEX ix_{chi} ON dbo.{chi}(note)")).unwrap();
    conn.exec(&format!("ALTER TABLE dbo.{chi} NOCHECK CONSTRAINT fk_{chi}")).unwrap();
    conn.exec(&format!("INSERT INTO dbo.{chi}(par, note) VALUES (1, 'ok'), (99, 'orphan')")).unwrap();
    let properties: engine_driver_api::sql::TableProperties = serde_json::from_value(
        conn.describe(&serde_json::json!({"database": null, "schema": "dbo", "object": chi}))
            .unwrap_or_else(|error| panic!("{}", engine_driver_conformance::harness::describe(&error))),
    )
    .unwrap();
    let duplicate = duplicate_table(dialect, &properties, Some("dbo"), &id(&chi), &id(&copy), true);
    eprintln!("indexes the driver described: {:?}", properties.indexes);
    eprintln!("notes of the duplicate: {:?}", duplicate.notes);
    let index_changes = duplicate.changes.iter().filter(|change| matches!(change, Change::CreateIndex { .. })).count();
    let planned = plan(dialect, &duplicate.changes);
    assert!(planned.executable(), "{:?}", planned.first_error());
    eprintln!("--- duplicate script ---\n{}", planned.script());
    let outcome = apply(&planned, &mut crate::sql_ddl::live::Statements(&mut conn));
    let report = outcome.report(&planned.steps());
    eprintln!("--- outcome ---\n{report}");
    assert!(!outcome.succeeded() && outcome.rolled_back && outcome.transactional, "{report}");
    assert_eq!(conn.scalar(&format!("SELECT count(*) FROM sys.tables WHERE name = '{copy}'")).unwrap(), "0", "the table was rolled back with it");
    assert_eq!(conn.scalar("SELECT @@TRANCOUNT").unwrap(), "0");
    // The session is clean: another table takes IDENTITY_INSERT ON (refused while a leaked one holds it) and a plain insert gets its id.
    conn.exec(&format!("CREATE TABLE dbo.{ctl}(id int IDENTITY(1,1) PRIMARY KEY, v int)")).unwrap();
    conn.exec(&format!("SET IDENTITY_INSERT dbo.{ctl} ON")).unwrap_or_else(|failure| panic!("a leaked IDENTITY_INSERT: {}", message(failure)));
    conn.exec(&format!("SET IDENTITY_INSERT dbo.{ctl} OFF")).unwrap();
    conn.exec(&format!("INSERT INTO dbo.{ctl}(v) VALUES (1)")).unwrap();
    conn.exec(&format!("INSERT INTO dbo.{chi}(par, note) VALUES (1, 'after rollback')")).unwrap_or_else(|failure| panic!("{}", message(failure)));
    assert_eq!(index_changes, 1, "the plain nonclustered index of the original is part of the copy (notes: {:?})", duplicate.notes);
}

/// A statement that the server refuses inside the apply's transaction: the report must not claim a failed rollback.
#[test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server of its own, database tablex)"]
fn live_verify_c_mssql_a_refused_drop_schema_rolls_back_cleanly() {
    use engine_driver_conformance::fixtures::MssqlFixture;
    use engine_driver_conformance::harness::Ctx;

    use crate::sql_ddl::apply::apply;
    use crate::sql_ddl::{dialect_for, plan, Change, NamespaceKind};

    let Some(uri) = vc_uri("TABLEX_TEST_MSSQL_URI") else { return };
    let dylib = crate::sql_ddl::live::dylib("dbengine-mssql", "dbengine_mssql", &[]);
    let ctx = Ctx::load(&dylib, &uri, &MssqlFixture).expect("load the driver");
    let schema = format!("vc_s_{}", ctx.unique());
    let mut conn = ctx.connect().expect("connect");
    let _cleanup = VcMssqlCleanup(&ctx, vec![format!("DROP TABLE IF EXISTS {schema}.keep"), format!("DROP SCHEMA IF EXISTS {schema}")]);
    conn.exec(&format!("CREATE SCHEMA {schema}")).unwrap();
    conn.exec(&format!("CREATE TABLE {schema}.keep(id int)")).unwrap();

    // Raw: what the server does with the transaction when DROP SCHEMA is refused.
    conn.exec("BEGIN TRANSACTION").unwrap();
    let refused = conn.exec(&format!("DROP SCHEMA {schema}"));
    eprintln!("refused: {refused:?}");
    eprintln!("after the refusal: @@TRANCOUNT {:?}, XACT_STATE {:?}, XACT_ABORT {:?}", conn.scalar("SELECT @@TRANCOUNT"), conn.scalar("SELECT XACT_STATE()"), conn.scalar("SELECT CASE WHEN (@@OPTIONS & 16384) = 16384 THEN 'ON' ELSE 'OFF' END"));
    let _ = conn.exec("IF @@TRANCOUNT > 0 ROLLBACK");

    // Through the product's planner and apply.
    let dialect = dialect_for(ConnectionKind::Mssql).unwrap();
    let planned = plan(dialect, &[Change::DropNamespace { kind: NamespaceKind::Schema, name: schema.clone(), cascade: false }]);
    assert!(planned.executable(), "{:?}", planned.first_error());
    eprintln!("--- script (transactional: {}) ---\n{}", planned.transactional, planned.script());
    let outcome = apply(&planned, &mut crate::sql_ddl::live::Statements(&mut conn));
    let report = outcome.report(&planned.steps());
    eprintln!("--- report ---\n{report}");
    assert!(!outcome.succeeded());
    assert!(!report.contains("rollback failed"), "{report}");
    assert_eq!(conn.scalar("SELECT @@TRANCOUNT").unwrap(), "0");
}

// ---- SQL Server: Map -----------------------------------------------------------------------------------------------------

#[derive(Debug)]
struct VcMap {
    native: Option<String>,
    bounds: Option<[f64; 4]>,
    skipped: u32,
    issue: String,
}

/// Runs `sql` (one geometry column first) and reads what the result map made of it.
fn vc_map_read(rig: &mut SqlRig<'_>, sql: &str) -> VcMap {
    let tab = rig.tab;
    rig.run_on(tab, sql);
    assert!(!matches!(rig.status(), crate::query::QueryStatus::Failed(_)), "{sql}: {:?}", rig.status());
    let native = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().grid.native_type(0).map(str::to_owned));
    assert!(rig.app.read_with(rig.visual, |this, _| this.map_available(tab)), "the result has a geometry column ({native:?})");
    rig.app.update(rig.visual, |this, cx| this.toggle_map_presentation(tab, cx));
    let app = rig.app.clone();
    wait_until(rig.visual, "the map reads the result", |visual| {
        visual.update(|window, _| window.refresh());
        app.read_with(visual, |this, _| this.av().map.shown_for_test().is_some())
    });
    let set = rig.app.read_with(rig.visual, |this, _| this.av().map.shown_for_test()).unwrap();
    let read = VcMap {
        native,
        bounds: set.bounds(),
        skipped: set.skipped(),
        issue: format!("{:?}", set.first_issue()),
    };
    rig.app.update(rig.visual, |this, cx| this.toggle_map_presentation(tab, cx));
    settle(rig.visual);
    read
}

fn vc_close(found: Option<[f64; 4]>, expected: [f64; 4]) -> bool {
    found.is_some_and(|found| found.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-6))
}

/// Reads `sql`, prints it, and records a bug when the bounds are not `expected` (or a value was skipped) or the column is not labelled `native`.
fn vc_expect(bugs: &mut Vec<String>, rig: &mut SqlRig<'_>, sql: &str, native: &str, expected: [f64; 4]) {
    let read = vc_map_read(rig, sql);
    eprintln!("MAP {sql}\n   -> {read:?}");
    if read.native.as_deref() != Some(native) {
        bugs.push(format!("{sql}: labelled {:?}, not {native}", read.native));
    }
    if read.skipped != 0 || !vc_close(read.bounds, expected) {
        bugs.push(format!("{sql}: bounds {:?} (expected {expected:?}), skipped {} ({})", read.bounds, read.skipped, read.issue));
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server of its own, database tablex)"]
fn live_verify_c_mssql_map_geometry_draws_x_y_and_geography_latitude_first(cx: &mut TestAppContext) {
    use crate::geo::Kind;
    let Some(uri) = vc_uri("TABLEX_TEST_MSSQL_URI") else { return };
    let mut rig = SqlRig::new(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), &uri);
    let table = vc_name("vc_geo");
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP TABLE IF EXISTS dbo.{table}")]);
    let tab = rig.tab;
    let mut bugs: Vec<String> = Vec::new();
    rig.run_on(tab, "SELECT @@VERSION");
    eprintln!("server: {}", rig.tab_cell(tab).lines().next().unwrap_or_default());

    // geometry, SRID 4326: x then y (105.85 east, 21.03 north), drawn as given. A reader that took 4326 for a geographic SRID would
    // swap them.
    let polygon = "POLYGON((105.7 20.9, 105.8 20.9, 105.8 21.0, 105.7 21.0, 105.7 20.9))";
    let geometry = format!(
        "SELECT g FROM (VALUES (1, geometry::STGeomFromText('POINT(105.85 21.03)', 4326)), (2, geometry::STGeomFromText('{polygon}', 4326)), (3, geometry::STGeomFromText('LINESTRING(105.6 21.0, 105.9 21.1)', 4326))) v(n, g) ORDER BY n"
    );
    live_map_checks(&mut rig, &geometry, &[Kind::Point, Kind::Polygon, Kind::Line], Some(4326));
    vc_expect(&mut bugs, &mut rig, &geometry, "geometry", [105.6, 20.9, 105.9, 21.1]);
    vc_expect(&mut bugs, &mut rig, "SELECT geometry::STGeomFromText('POINT(105.85 21.03)', 4326) AS g", "geometry", [105.85, 21.03, 105.85, 21.03]);
    vc_expect(&mut bugs, &mut rig, "SELECT geometry::STGeomFromText('LINESTRING(0 0, 10 5)', 0) AS g", "geometry", [0.0, 0.0, 10.0, 5.0]);
    // Points whose x has its low bytes zero (whole numbers: projected coordinates, `Point(1, 2, 0)`): the first form tried for a
    // `geometry` column must not be one that reads them as something else.
    vc_expect(&mut bugs, &mut rig, "SELECT geometry::Point(1, 2, 0) AS g", "geometry", [1.0, 2.0, 1.0, 2.0]);
    vc_expect(&mut bugs, &mut rig, "SELECT geometry::STGeomFromText('POINT(100 200)', 4326) AS g", "geometry", [100.0, 200.0, 100.0, 200.0]);
    vc_expect(&mut bugs, &mut rig, "SELECT geometry::STGeomFromText('POINT(500000 4649776)', 32633) AS g", "geometry", [500000.0, 4649776.0, 500000.0, 4649776.0]);
    vc_expect(&mut bugs, &mut rig, "SELECT geometry::STGeomFromText('POINT(500000.5 4649776.25)', 32633) AS g", "geometry", [500000.5, 4649776.25, 500000.5, 4649776.25]);
    vc_expect(&mut bugs, &mut rig, "SELECT geometry::STGeomFromText('LINESTRING(500000 4649776, 500100 4649800)', 32633) AS g", "geometry", [500000.0, 4649776.0, 500100.0, 4649800.0]);
    vc_expect(&mut bugs, &mut rig, "SELECT geometry::STGeomFromText('POLYGON((0 0, 4 0, 4 4, 0 4, 0 0))', 0) AS g", "geometry", [0.0, 0.0, 4.0, 4.0]);

    // geography, SRID 4326: WKT is longitude then latitude, the serialisation latitude first; the map shows longitude on x.
    let geography = format!(
        "SELECT g FROM (VALUES (1, geography::STGeomFromText('POINT(105.85 21.03)', 4326)), (2, geography::STGeomFromText('{polygon}', 4326)), (3, geography::STGeomFromText('LINESTRING(105.6 21.0, 105.9 21.1)', 4326))) v(n, g) ORDER BY n"
    );
    live_map_checks(&mut rig, &geography, &[Kind::Point, Kind::Polygon, Kind::Line], Some(4326));
    vc_expect(&mut bugs, &mut rig, &geography, "geography", [105.6, 20.9, 105.9, 21.1]);
    vc_expect(&mut bugs, &mut rig, "SELECT geography::Point(21.03, 105.85, 4326) AS g", "geography", [105.85, 21.03, 105.85, 21.03]);
    // A southern and a western hemisphere point, and whole-number ones: the signs follow the right axes.
    vc_expect(&mut bugs, &mut rig, "SELECT geography::Point(-33.87, -70.65, 4326) AS g", "geography", [-70.65, -33.87, -70.65, -33.87]);
    vc_expect(&mut bugs, &mut rig, "SELECT geography::Point(10, 20, 4326) AS g", "geography", [20.0, 10.0, 20.0, 10.0]);
    vc_expect(&mut bugs, &mut rig, "SELECT geography::STGeomFromText('POINT(100 20)', 4326) AS g", "geography", [100.0, 20.0, 100.0, 20.0]);

    // The same two kinds as columns of a table: the declared column types name them.
    run_confirmed(&mut rig, &format!("CREATE TABLE dbo.{table}(id int primary key, g geometry, a geography)"));
    run_confirmed(
        &mut rig,
        &format!("INSERT INTO dbo.{table} VALUES (1, geometry::STGeomFromText('POINT(105.85 21.03)', 4326), geography::STGeomFromText('POINT(105.85 21.03)', 4326)), (2, geometry::STGeomFromText('POINT(106.0 21.5)', 4326), geography::STGeomFromText('POINT(106.0 21.5)', 4326))"),
    );
    vc_expect(&mut bugs, &mut rig, &format!("SELECT g FROM dbo.{table} ORDER BY id"), "geometry", [105.85, 21.03, 106.0, 21.5]);
    vc_expect(&mut bugs, &mut rig, &format!("SELECT a FROM dbo.{table} ORDER BY id"), "geography", [105.85, 21.03, 106.0, 21.5]);
    // Both in one result: the first spatial column is drawn.
    vc_expect(&mut bugs, &mut rig, &format!("SELECT id, g, a FROM dbo.{table} ORDER BY id"), "int", [105.85, 21.03, 106.0, 21.5]);
    assert!(bugs.is_empty(), "{bugs:#?}");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI (a SQL Server of its own, database tablex)"]
fn live_verify_c_mssql_clr_columns_are_labelled_by_their_type(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_MSSQL_URI") else { return };
    let mut rig = SqlRig::new(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), &uri);
    let tab = rig.tab;
    let native = |rig: &mut SqlRig<'_>, sql: &str, column: usize| {
        rig.run_on(tab, sql);
        let status = rig.status();
        let native = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().grid.native_type(column).map(str::to_owned));
        eprintln!("{sql}\n  -> {status:?}, native type of column {column}: {native:?}");
        (native, matches!(status, crate::query::QueryStatus::Failed(_)))
    };
    // The spatial types arrive under their own names, a non-spatial CLR type as udt:<name>.
    assert_eq!(native(&mut rig, "SELECT geometry::Point(1, 2, 0) AS g", 0).0.as_deref(), Some("geometry"));
    assert_eq!(native(&mut rig, "SELECT geography::Point(1, 2, 4326) AS g", 0).0.as_deref(), Some("geography"));
    let (hierarchy, failed) = native(&mut rig, "SELECT CAST('/1/2/' AS hierarchyid) AS h", 0);
    assert!(!failed, "hierarchyid is not available on this server");
    assert_eq!(hierarchy.as_deref(), Some("udt:hierarchyid"));
    // A hierarchyid is not drawn as a map, and its cell is not mistaken for geometry.
    assert!(!rig.app.read_with(rig.visual, |this, _| this.map_available(tab)), "a hierarchyid column offers no map");
    // Beside a geometry in the same result: each column keeps its own label.
    let (both, failed) = native(&mut rig, "SELECT geometry::Point(1, 2, 0) AS g, CAST('/1/' AS hierarchyid) AS h", 1);
    assert!(!failed);
    assert_eq!(both.as_deref(), Some("udt:hierarchyid"));
    assert!(rig.app.read_with(rig.visual, |this, _| this.map_available(tab)), "the geometry column next to it is still drawn");
}
