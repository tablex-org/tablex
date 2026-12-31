// Live verification of the Oracle features of the app (slot l), through the REAL Oracle driver and the real UI. `#[ignore]`d: it needs
// an Oracle Database of its own and a user that may create users:
//
//   TABLEX_TEST_ORACLE_URI='oracle://system:<password>@HOST:PORT/FREEPDB1'
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_l
//
// The scratch user `CF_VL_<random>` (and its tables) is dropped again, pass or fail.

const ORACLE_DRIVER: (&str, &str) = ("dbengine-oracle", "");

/// What a statement that was run left in the tab: `Failed(message)` panics with it.
fn vl_ok(rig: &mut SqlRig<'_>, what: &str) {
    if let crate::query::QueryStatus::Failed(message) = rig.status() {
        panic!("{what}: {message}");
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI (an Oracle server of its own, a user that may create users)"]
fn live_verify_l_oracle_navigator_generate_sql_explain_maintenance_and_object_actions(cx: &mut TestAppContext) {
    use crate::sql_ddl::{MaintenanceOp, MaintenanceTarget, TableId};
    let Some(uri) = vc_uri("TABLEX_TEST_ORACLE_URI") else { return };
    let database = vc_database(&uri);
    let scratch = vc_name("cf_vl").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Oracle, ORACLE_DRIVER, &uri);
    let key = rig.key.clone();
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP USER {scratch} CASCADE")]);

    // The scratch schema, its tables and rows.
    run_confirmed(&mut rig, &format!("CREATE USER {scratch} IDENTIFIED BY \"Tablex_vl_1\""));
    run_confirmed(&mut rig, &format!("GRANT UNLIMITED TABLESPACE TO {scratch}"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.CUSTOMERS (ID NUMBER(10) PRIMARY KEY, NAME VARCHAR2(40 CHAR) NOT NULL)"));
    run_confirmed(
        &mut rig,
        &format!("CREATE TABLE {scratch}.ORDERS (ID NUMBER(10) PRIMARY KEY, CUSTOMER_ID NUMBER(10) REFERENCES {scratch}.CUSTOMERS (ID), TOTAL NUMBER(10,2), PLACED DATE)"),
    );
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.BULK_A (ID NUMBER(5))"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.BULK_B (ID NUMBER(5))"));
    run_confirmed(&mut rig, &format!("CREATE VIEW {scratch}.BIG_ORDERS AS SELECT ID FROM {scratch}.ORDERS WHERE TOTAL > 10"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.CUSTOMERS VALUES (1, 'Ann')"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.CUSTOMERS VALUES (2, 'Bob')"));
    for (id, customer, total) in [(1, 1, "10.5"), (2, 1, "20"), (3, 2, "30")] {
        run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.ORDERS VALUES ({id}, {customer}, {total}, DATE '2024-02-0{id}')"));
    }
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.BULK_A VALUES (1)"));
    run_confirmed(&mut rig, "COMMIT");

    // 1. The navigator: the groups of an Oracle schema, and the folders of a table and of a view.
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    let schema = schema_node(&key, &database, &scratch);
    rig.expand(&schema);
    assert_eq!(
        rig.tree_children(&schema),
        ["Tables", "Views", "Materialized Views", "Functions", "Procedures", "Sequences", "Triggers", "Types"]
    );
    let tables = group_node(&key, &database, &scratch, ObjectGroup::Tables);
    rig.expand(&tables);
    assert_eq!(rig.tree_children(&tables), ["BULK_A", "BULK_B", "CUSTOMERS", "ORDERS"]);
    let node = |name: &str| object_node(&key, &database, &scratch, name);
    rig.expand(&node("ORDERS"));
    assert_eq!(rig.tree_children(&node("ORDERS")), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"]);
    let views = group_node(&key, &database, &scratch, ObjectGroup::Views);
    rig.expand(&views);
    assert_eq!(rig.tree_children(&views), ["BIG_ORDERS"]);
    let app = rig.app.clone();

    // 2. Generate SQL offers all four statements on a table, one on a view, and the SELECT is Oracle's: FETCH FIRST, quoted names.
    assert_eq!(app.read_with(rig.visual, |this, _| this.generate_sql_kinds(&node("ORDERS")).len()), 4);
    assert_eq!(app.read_with(rig.visual, |this, _| this.generate_sql_kinds(&object_node(&key, &database, &scratch, "BIG_ORDERS")).len()), 1);
    gs_pick(&app, rig.visual, &node("ORDERS"), "object-generate-select");
    let generated = wait_active_sql(&mut rig, "FETCH FIRST");
    eprintln!("--- generated SELECT ---\n{generated}");
    assert!(generated.contains(&format!("FROM \"{scratch}\".\"ORDERS\"\nFETCH FIRST 100 ROWS ONLY;")) && generated.contains("\"TOTAL\""), "{generated}");
    // The statement runs as generated.
    rig.run(&generated);
    rig.wait_not_running("the generated select");
    vl_ok(&mut rig, "generated SELECT");
    assert_eq!(rig.rows(), 3);
    gs_pick(&app, rig.visual, &node("ORDERS"), "object-generate-insert");
    let generated = wait_active_sql(&mut rig, "INSERT INTO");
    assert!(generated.contains(&format!("INSERT INTO \"{scratch}\".\"ORDERS\"")) && generated.contains(":TOTAL"), "{generated}");

    // 3. Explain: the plan is read from PLAN_TABLE into the plan tree.
    let tab = rig.tab;
    // The generated statements opened tabs of their own: Explain works on the active one.
    app.update(rig.visual, |this, cx| {
        this.workspace.activate_tab(tab);
        cx.notify();
    });
    settle(rig.visual);
    rig.set_sql(&format!("SELECT c.NAME, o.TOTAL FROM {scratch}.CUSTOMERS c JOIN {scratch}.ORDERS o ON o.CUSTOMER_ID = c.ID WHERE o.TOTAL > 5"));
    assert!(rig.rendered("explain-query"));
    rig.click("explain-query");
    rig.wait_not_running("the explain run");
    let nodes = rig.plan_nodes().unwrap_or_else(|| panic!("the run produced a plan; status {:?}, log {:?}", rig.status(), rig.log_text()));
    assert!(nodes >= 4, "{nodes}");
    assert_eq!(rig.presentation(), crate::columns_panel::Presentation::Plan);
    app.read_with(rig.visual, |this, _| {
        let view = this.workspace.runtime(tab).unwrap().plan.as_ref().unwrap();
        assert_eq!(view.dialect, ExplainDialect::Oracle);
        assert!(view.sql.starts_with("EXPLAIN PLAN SET STATEMENT_ID = 'tablex_plan' FOR SELECT c.NAME"), "{}", view.sql);
        assert_eq!(view.plan.nodes[0].operation, "SELECT STATEMENT");
        assert!(view.plan.total_cost.is_some_and(|cost| cost > 0.0), "{:?}", view.plan.total_cost);
        let scan = view.plan.nodes.iter().find(|node| node.operation.starts_with("TABLE ACCESS")).expect("a table access");
        assert!(scan.object.as_deref().is_some_and(|object| object.starts_with(&format!("{scratch}."))), "{scan:?}");
        assert!(scan.est_rows.is_some());
        assert!(view.plan.nodes.iter().all(|node| node.parent.is_some() || node.depth == 0));
    });
    assert!(rig.rendered("plan-view") && rig.rendered("plan-row-0"));
    // A second Explain replaces the plan (PLAN_TABLE keeps both: the newest is read), and a Run brings the rows back.
    rig.set_sql(&format!("SELECT * FROM {scratch}.ORDERS"));
    rig.click("explain-query");
    rig.wait_not_running("the second explain run");
    app.read_with(rig.visual, |this, _| {
        let view = this.workspace.runtime(tab).unwrap().plan.as_ref().unwrap();
        assert!(view.sql.contains(&format!("FROM {scratch}.ORDERS")) && view.plan.nodes.len() <= 3, "{} nodes", view.plan.nodes.len());
    });
    rig.click("run-query");
    rig.wait_not_running("the Run after the plan");
    assert_eq!(rig.rows(), 3);

    // 4. Maintenance: Gather Stats, as the menu names its statement; the estimates the navigator shows come from it.
    let ops = app.read_with(rig.visual, |this, _| this.maintenance_ops_of(&node("ORDERS")));
    assert_eq!(ops, [MaintenanceOp::Analyze]);
    let dialect = crate::sql_ddl::dialect_for(ConnectionKind::Oracle).unwrap();
    let statements = dialect
        .maintenance_statements(MaintenanceOp::Analyze, &MaintenanceTarget::Tables(vec![TableId { schema: Some(scratch.clone()), name: "ORDERS".into() }]))
        .unwrap();
    assert_eq!(statements, [format!("CALL DBMS_STATS.GATHER_TABLE_STATS('{scratch}', 'ORDERS')")]);
    run_confirmed(&mut rig, &statements[0]);
    vl_ok(&mut rig, "gather stats");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT num_rows FROM all_tables WHERE owner = '{scratch}' AND table_name = 'ORDERS'")), "3");
    // Table stats (the sizes shown in the navigator) read the same catalog.
    let sql = crate::app::table_stats::stats_sql(ConnectionKind::Oracle, &database, &scratch).unwrap();
    run_confirmed(&mut rig, &sql);
    vl_ok(&mut rig, "table stats");
    assert!(rig.rows() >= 5, "{} tables and the view", rig.rows());

    // 5. The statements of Profile, Find Data and the keyset read, as the app writes them, run on the server.
    let table = crate::app::profile::sql::quoted_table(ConnectionKind::Oracle, Some(&scratch), "ORDERS").unwrap();
    let source = crate::app::profile::sql::Source::new(ConnectionKind::Oracle, table.clone(), crate::app::profile::sql::Sample::Whole, false);
    let stats = source.stats("TOTAL", crate::app::profile::sql::Kind::Number).unwrap();
    run_confirmed(&mut rig, &stats.sql);
    vl_ok(&mut rig, "profile stats");
    assert_eq!(oa_scalar(&mut rig, &stats.sql), "3");
    for sql in [
        source.top("CUSTOMER_ID", crate::app::profile::sql::Kind::Number).unwrap().unwrap(),
        source.median("TOTAL", crate::app::profile::sql::Kind::Number, 3).unwrap().unwrap(),
        source.bounds("TOTAL", crate::app::profile::sql::Kind::Number).unwrap(),
        source.buckets("TOTAL", crate::app::profile::sql::Kind::Number, 0.0, 10.0).unwrap(),
        source.stats("PLACED", crate::app::profile::sql::Kind::Date).unwrap().sql,
        crate::app::profile::sql::probe(ConnectionKind::Oracle, &table, 2),
    ] {
        run_confirmed(&mut rig, &sql);
        vl_ok(&mut rig, &sql);
    }
    run_confirmed(&mut rig, &crate::app::profile::sql::probe(ConnectionKind::Oracle, &table, 2));
    assert_eq!(rig.tab_cell(tab), "2");
    let sampled = crate::app::profile::sql::Source::new(ConnectionKind::Oracle, table.clone(), crate::app::profile::sql::Sample::Rows { limit: 100_000, percent: Some(50.0) }, false);
    let check = crate::app::profile::sql::sample_check(ConnectionKind::Oracle, &table, &crate::app::profile::sql::Sample::Rows { limit: 1, percent: Some(50.0) }).unwrap();
    run_confirmed(&mut rig, &check);
    vl_ok(&mut rig, "sample check");
    run_confirmed(&mut rig, &sampled.stats("TOTAL", crate::app::profile::sql::Kind::Number).unwrap().sql);
    vl_ok(&mut rig, "sampled profile");
    let find = crate::app::find_data::sql::plan(
        ConnectionKind::Oracle,
        Some(&scratch),
        "CUSTOMERS",
        &[
            engine_driver_api::sql::TableColumn { name: "ID".into(), data_type: "NUMBER(10)".into(), primary_key: true, ..Default::default() },
            engine_driver_api::sql::TableColumn { name: "NAME".into(), data_type: "VARCHAR2(40 CHAR)".into(), ..Default::default() },
        ],
        &crate::app::find_data::sql::SearchOptions { text: "bo".into(), ..Default::default() },
    )
    .unwrap()
    .unwrap();
    run_confirmed(&mut rig, &find.sql);
    vl_ok(&mut rig, "find data");
    assert_eq!(rig.rows(), 1, "Bob, any case: {}", find.sql);
    assert_eq!(rig.tab_cell(tab), "2");
    // Snapshot reads: a read-only transaction, then the end of it.
    run_confirmed(&mut rig, "SET TRANSACTION READ ONLY");
    vl_ok(&mut rig, "snapshot");
    run_confirmed(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.ORDERS"));
    assert_eq!(rig.tab_cell(tab), "3");
    run_confirmed(&mut rig, "ROLLBACK");
    vl_ok(&mut rig, "end of the snapshot");
    // Mock data / Duplicate use typed literals: a DATE and a TIMESTAMP written as the app writes them.
    let target = crate::app::results::copy::SqlTarget {
        dialect: crate::sql_table::SqlDialect::ORACLE,
        binary: crate::sql_table::BinaryLiteral::for_kind(ConnectionKind::Oracle),
    };
    let day = crate::app::results::copy::sql_literal(Some("2024-02-02"), "DATE", target).unwrap();
    run_confirmed(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.ORDERS WHERE PLACED >= {day}"));
    assert_eq!(rig.tab_cell(tab), "2");
    let stamp = crate::app::results::copy::sql_literal(Some("2024-02-02 00:00:00.5"), "TIMESTAMP(6)", target).unwrap();
    run_confirmed(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.ORDERS WHERE PLACED < {stamp}"));
    assert_eq!(rig.tab_cell(tab), "2");

    // 6. Duplicate Table with its rows: the structure through the Oracle dialect, the rows in one INSERT ... SELECT.
    let script = vc_duplicate(&mut rig, &node("ORDERS"), true);
    eprintln!("--- duplicate ---\n{script}");
    assert!(script.contains("CREATE TABLE") && script.contains("INSERT INTO") && !script.contains("BEGIN"), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &node("ORDERS_copy"));
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.\"ORDERS_copy\"")), "3");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.ORDERS")), "3", "the original is untouched");

    // 7. Rename (ALTER TABLE ... RENAME TO), bulk Truncate and bulk Drop of tables, statement by statement (DDL commits by itself).
    oa_menu(&mut rig, &node("BULK_B"), "object-menu-rename");
    oa_type(rig.visual, "object-name-input", "BULK_C");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    assert_eq!(script, format!("ALTER TABLE \"{scratch}\".\"BULK_B\" RENAME TO \"BULK_C\";"), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM all_tables WHERE owner = '{scratch}' AND table_name = 'BULK_C'")), "1");
    b2_select(&app, rig.visual, &[&node("BULK_A")]);
    oa_menu(&mut rig, &node("BULK_A"), "object-menu-truncate");
    let script = oa_script(rig.visual);
    assert_eq!(script, format!("TRUNCATE TABLE \"{scratch}\".\"BULK_A\";"), "{script}");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.BULK_A")), "0");
    oa_menu(&mut rig, &node("BULK_A"), "object-menu-drop");
    let script = oa_script(rig.visual);
    assert_eq!(script, format!("DROP TABLE \"{scratch}\".\"BULK_A\";"), "{script}");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM all_tables WHERE owner = '{scratch}' AND table_name = 'BULK_A'")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.ORDERS")), "3", "an unselected table keeps its rows");
}

/// A table of the user's own schema opens from the tree with its rows, and its rows are edited, added and deleted there.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI (an Oracle server of its own)"]
fn live_verify_l_oracle_table_opens_from_the_tree_and_its_rows_are_changed(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_ORACLE_URI") else { return };
    let table = vc_name("CF_VLT").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Oracle, ORACLE_DRIVER, &uri);
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP TABLE {table} PURGE")]);
    run_confirmed(&mut rig, &format!("CREATE TABLE {table} (ID NUMBER(10) PRIMARY KEY, NAME VARCHAR2(40))"));
    run_confirmed(&mut rig, &format!("INSERT INTO {table} VALUES (1, 'one')"));
    run_confirmed(&mut rig, &format!("INSERT INTO {table} VALUES (2, 'two')"));
    run_confirmed(&mut rig, "COMMIT");
    let schema = oa_scalar(&mut rig, "SELECT USER FROM dual");
    let request = Request::OpenObject {
        connection_id: rig.key.clone(),
        database: Some(vc_database(&uri)),
        schema: Some(schema.clone()),
        object: table.clone(),
        nonce: String::new(),
        mac: String::new(),
    };
    let app = rig.app.clone();
    let reply = channel_request(&app, rig.visual, request);
    assert!(reply.ok, "{reply:?}");
    wait_until(rig.visual, "the table tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == table)));
    rig.tab = app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    rig.wait_status("the rows", |status| matches!(status, crate::query::QueryStatus::Ready { .. } | crate::query::QueryStatus::Failed(_)));
    vl_ok(&mut rig, "the table tab");
    rig.wait_structure();
    assert_eq!(rig.rows(), 2);
    let row_of = |rig: &SqlRig<'_>, id: &str| search_cells(rig, "ID").iter().position(|cell| cell == id).unwrap();
    let (row, column) = (row_of(&rig, "1"), ca_column(&mut rig, "NAME"));
    rig.edit_cell(row, column, "new");
    rig.stage_insert(r#"{"ID":3,"NAME":"added"}"#);
    let row = row_of(&rig, "2");
    rig.delete_row(row);
    assert_eq!(rig.staged(), (1, 2), "{:?}", rig.detail_error());
    rig.apply();
    rig.wait_apply_finished_or_error();
    rig.wait_not_running("the reload after Apply");
    assert!(rig.log().is_empty(), "{:?} {:?}", rig.detail_error(), rig.log_text());
    // What another session reads: the changes are committed.
    let read = format!("SELECT LISTAGG(ID || NAME, ',') WITHIN GROUP (ORDER BY ID) FROM {table}");
    rig.tab = rig.second_tab();
    assert_eq!(oa_scalar(&mut rig, &read), "1new,3added");
}

/// New Query on the connection's row opens a tab of that connection, which runs.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI (an Oracle server of its own)"]
fn live_verify_l_oracle_new_query_of_the_connection_runs(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_ORACLE_URI") else { return };
    let mut rig = nav_rig(cx, ConnectionKind::Oracle, ORACLE_DRIVER, &uri);
    let (app, key) = (rig.app.clone(), rig.key.clone());
    let before = rig.tab;
    let opened = app.update(rig.visual, |this, cx| this.new_query_for_sidebar_node(&NavigatorNodeId::Connection { connection: key.clone() }, cx));
    assert!(opened, "New Query is offered");
    rig.tab = app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    assert_ne!(rig.tab, before);
    assert_eq!(app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().connection_id.clone()), key);
    assert_eq!(oa_scalar(&mut rig, "SELECT 40 + 2 FROM dual"), "42");
}

/// The active tab's SQL once it holds `needle` (a generated statement is put in a new tab after the describe).
fn wait_active_sql(rig: &mut SqlRig<'_>, needle: &str) -> String {
    for _ in 0..1500 {
        rig.visual.run_until_parked();
        let sql = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().map(|tab| tab.sql.clone()).unwrap_or_default());
        if sql.contains(needle) {
            return sql;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("no tab got a statement with {needle:?}");
}
