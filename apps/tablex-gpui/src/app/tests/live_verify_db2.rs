// Live verification of the IBM Db2 integration of the app, through the REAL Db2 driver and the real UI. `#[ignore]`d: it needs a Db2
// server of its own and a user that may create schemas (DBADM):
//
//   TABLEX_TEST_DB2_URI='db2://db2inst1:<password>@HOST:PORT/TESTDB'
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_db2
//
// The scratch schema `CF_VD_<random>` and what is in it are dropped again, pass or fail.

const DB2_DRIVER: (&str, &str) = ("dbengine-db2", "");

/// Drops what the test made, each statement on its own (one that finds nothing to drop is no failure), on success and on a panic alike.
struct Db2Cleanup(std::sync::Arc<engine_driver_host::SharedDriverSession>, Vec<String>);

impl Drop for Db2Cleanup {
    fn drop(&mut self) {
        for sql in &self.1 {
            try_exec(&self.0, sql);
        }
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DB2_URI (a Db2 server of its own, a user with DBADM)"]
fn live_verify_db2_navigator_generate_sql_stats_profile_find_data_and_object_actions(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_DB2_URI") else { return };
    let database = vc_database(&uri);
    let scratch = vc_name("cf_vd").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Db2, DB2_DRIVER, &uri);
    let key = rig.key.clone();
    let _cleanup = Db2Cleanup(
        rig.session.clone(),
        [
            "DROP VIEW {s}.BIG_ORDERS",
            "DROP ALIAS {s}.ORDERS_NOW",
            "DROP TABLE {s}.MQT_ORDERS",
            "DROP TABLE {s}.ORDERS",
            "DROP TABLE {s}.CUSTOMERS",
            "DROP TABLE {s}.BULK_A",
            "DROP TABLE {s}.BULK_B",
            "DROP TABLE {s}.BULK_C",
            "DROP INDEX {s}.\"new_index\"",
            "DROP SEQUENCE {s}.\"new_sequence\"",
            "DROP FUNCTION {s}.\"new_function\"",
            "DROP PROCEDURE {s}.\"new_procedure\"",
            "DROP SEQUENCE {s}.SEQ_A",
            "DROP SCHEMA {s} RESTRICT",
        ]
        .map(|sql| sql.replace("{s}", &scratch))
        .to_vec(),
    );

    // The scratch schema, its tables and rows (every statement of the driver is committed by itself).
    run_confirmed(&mut rig, &format!("CREATE SCHEMA {scratch}"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.CUSTOMERS (ID INTEGER NOT NULL PRIMARY KEY, NAME VARCHAR(40) NOT NULL)"));
    run_confirmed(
        &mut rig,
        &format!(
            "CREATE TABLE {scratch}.ORDERS (ID INTEGER NOT NULL PRIMARY KEY, CUSTOMER_ID INTEGER REFERENCES {scratch}.CUSTOMERS (ID), TOTAL DECIMAL(10,2), PLACED DATE, STAMP TIMESTAMP(6))"
        ),
    );
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.BULK_A (ID SMALLINT)"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.BULK_B (ID SMALLINT)"));
    run_confirmed(&mut rig, &format!("CREATE VIEW {scratch}.BIG_ORDERS AS SELECT ID FROM {scratch}.ORDERS WHERE TOTAL > 10"));
    run_confirmed(&mut rig, &format!("CREATE ALIAS {scratch}.ORDERS_NOW FOR {scratch}.ORDERS"));
    run_confirmed(&mut rig, &format!("CREATE SEQUENCE {scratch}.SEQ_A START WITH 1 INCREMENT BY 1"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.CUSTOMERS VALUES (1, 'Ann'), (2, 'Bob')"));
    for (id, customer, total) in [(1, 1, "10.5"), (2, 1, "20"), (3, 2, "30")] {
        run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.ORDERS VALUES ({id}, {customer}, {total}, '2024-02-0{id}', '2024-02-0{id} 10:20:30.123456')"));
    }
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.BULK_A VALUES (1)"));
    // A materialized query table, made once the rows are there (it lists with the materialized views).
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.MQT_ORDERS AS (SELECT ID FROM {scratch}.ORDERS) DATA INITIALLY DEFERRED REFRESH DEFERRED"));

    // 1. The navigator: the groups of a Db2 schema, the alias among the tables, and the folders of a table and of a view.
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    let schema = schema_node(&key, &database, &scratch);
    rig.expand(&schema);
    assert_eq!(rig.tree_children(&schema), ["Tables", "Views", "Materialized Views", "Functions", "Procedures", "Sequences", "Triggers"]);
    // The small groups first: a row below the window is not rendered, and the tables list grows the tree.
    let views = group_node(&key, &database, &scratch, ObjectGroup::Views);
    rig.expand(&views);
    assert_eq!(rig.tree_children(&views), ["BIG_ORDERS"]);
    let materialized = group_node(&key, &database, &scratch, ObjectGroup::MaterializedViews);
    rig.expand(&materialized);
    assert_eq!(rig.tree_children(&materialized), ["MQT_ORDERS"]);
    let sequences = group_node(&key, &database, &scratch, ObjectGroup::Sequences);
    rig.expand(&sequences);
    assert_eq!(rig.tree_children(&sequences), ["SEQ_A"]);
    let tables = group_node(&key, &database, &scratch, ObjectGroup::Tables);
    rig.expand(&tables);
    assert_eq!(rig.tree_children(&tables), ["BULK_A", "BULK_B", "CUSTOMERS", "ORDERS", "ORDERS_NOW"], "the alias is listed with the tables");
    let node = |name: &str| object_node(&key, &database, &scratch, name);
    // An alias opens and describes like a table.
    rig.expand(&node("ORDERS_NOW"));
    assert_eq!(rig.tree_children(&node("ORDERS_NOW")), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"]);
    rig.expand(&node("ORDERS"));
    assert_eq!(rig.tree_children(&node("ORDERS")), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"]);
    let app = rig.app.clone();

    // 2. Generate SQL: four statements on a table and on an alias, one on a view, and the SELECT is Db2's: FETCH FIRST, quoted names.
    assert_eq!(app.read_with(rig.visual, |this, _| this.generate_sql_kinds(&node("ORDERS")).len()), 4);
    assert_eq!(app.read_with(rig.visual, |this, _| this.generate_sql_kinds(&node("ORDERS_NOW")).len()), 4);
    assert_eq!(app.read_with(rig.visual, |this, _| this.generate_sql_kinds(&node("BIG_ORDERS")).len()), 1);
    gs_pick(&app, rig.visual, &node("ORDERS"), "object-generate-select");
    let generated = wait_active_sql(&mut rig, "FETCH FIRST");
    eprintln!("--- generated SELECT ---\n{generated}");
    assert!(generated.contains(&format!("FROM \"{scratch}\".\"ORDERS\"\nFETCH FIRST 100 ROWS ONLY;")) && generated.contains("\"TOTAL\""), "{generated}");
    rig.run(&generated);
    rig.wait_not_running("the generated select");
    vl_ok(&mut rig, "generated SELECT");
    assert_eq!(rig.rows(), 3);
    // Through the alias the rows are the table's.
    gs_pick(&app, rig.visual, &node("ORDERS_NOW"), "object-generate-select");
    let generated = wait_active_sql(&mut rig, "ORDERS_NOW");
    rig.run(&generated);
    rig.wait_not_running("the generated select of the alias");
    vl_ok(&mut rig, "generated SELECT of the alias");
    assert_eq!(rig.rows(), 3);
    gs_pick(&app, rig.visual, &node("ORDERS"), "object-generate-insert");
    let generated = wait_active_sql(&mut rig, "INSERT INTO");
    assert!(generated.contains(&format!("INSERT INTO \"{scratch}\".\"ORDERS\"")) && generated.contains(":TOTAL"), "{generated}");
    let tab = rig.tab;
    app.update(rig.visual, |this, cx| {
        this.workspace.activate_tab(tab);
        cx.notify();
    });
    settle(rig.visual);

    // 3. A transaction the user manages, in one run (an auto-commit tab ends an open one when the run ends): ROLLBACK takes the
    // insert back, COMMIT keeps it.
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.BULK_B")), "0");
    run_confirmed(&mut rig, &format!("BEGIN TRANSACTION;\nINSERT INTO {scratch}.BULK_B VALUES (1);\nROLLBACK;"));
    vl_ok(&mut rig, "begin, insert, rollback");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.BULK_B")), "0", "rolled back");
    run_confirmed(&mut rig, &format!("BEGIN TRANSACTION;\nINSERT INTO {scratch}.BULK_B VALUES (1);\nCOMMIT;"));
    vl_ok(&mut rig, "begin, insert, commit");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.BULK_B")), "1", "committed");
    // Without one, each statement is committed as it runs.
    run_confirmed(&mut rig, &format!("DELETE FROM {scratch}.BULK_B"));
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.BULK_B")), "0");

    // 3b. Manual commit: the tab's own session opens the transaction before each statement (`BEGIN TRANSACTION`: Db2 has no BEGIN, and
    // the driver would commit the insert by itself otherwise); another tab sees nothing until Commit, and Rollback takes it back.
    let count_b = format!("SELECT COUNT(*) FROM {scratch}.BULK_B");
    let a = rig.tab;
    let b = rig.second_tab();
    rig.activate(a);
    rig.click("tx-mode-manual");
    rig.run_on(a, &format!("INSERT INTO {scratch}.BULK_B VALUES (7)"));
    rig.run_on(a, &count_b);
    assert_eq!(rig.tab_cell(a), "1", "the tab sees its own row");
    rig.run_on(b, &count_b);
    assert_eq!(rig.tab_cell(b), "0", "another tab does not see the uncommitted row");
    rig.activate(a);
    rig.click("tx-rollback");
    rig.wait_tx("the rollback", a, |tx| tx.statements == 0);
    rig.run_on(b, &count_b);
    assert_eq!(rig.tab_cell(b), "0", "rolled back");
    rig.run_on(a, &format!("INSERT INTO {scratch}.BULK_B VALUES (7)"));
    rig.activate(a);
    rig.click("tx-commit");
    rig.wait_tx("the commit", a, |tx| tx.statements == 0);
    rig.run_on(b, &count_b);
    assert_eq!(rig.tab_cell(b), "1", "committed: the other tab sees it");
    rig.activate(a);
    rig.click("tx-mode-auto");
    run_confirmed(&mut rig, &format!("DELETE FROM {scratch}.BULK_B"));
    assert_eq!(oa_scalar(&mut rig, &count_b), "0");

    // 4. Table stats (the sizes shown in the navigator): the estimate is -1 until statistics are gathered, and the statement runs.
    run_confirmed(&mut rig, &format!("CALL SYSPROC.ADMIN_CMD('RUNSTATS ON TABLE {scratch}.ORDERS')"));
    vl_ok(&mut rig, "runstats");
    let sql = crate::app::table_stats::stats_sql(ConnectionKind::Db2, &database, &scratch).unwrap();
    run_confirmed(&mut rig, &sql);
    vl_ok(&mut rig, "table stats");
    assert!(rig.rows() >= 4, "{} tables and the view", rig.rows());
    assert_eq!(
        oa_scalar(&mut rig, &format!("SELECT CARD FROM SYSCAT.TABLES WHERE TABSCHEMA = '{scratch}' AND TABNAME = 'ORDERS'")),
        "3"
    );
    let estimate = crate::app::profile::sql::estimate(ConnectionKind::Db2, Some(&scratch), "ORDERS", "").unwrap();
    assert_eq!(oa_scalar(&mut rig, &estimate), "3");

    // 5. The statements of Profile, Find Data and the keyset read, as the app writes them, run on the server.
    let table = crate::app::profile::sql::quoted_table(ConnectionKind::Db2, Some(&scratch), "ORDERS").unwrap();
    let source = crate::app::profile::sql::Source::new(ConnectionKind::Db2, table.clone(), crate::app::profile::sql::Sample::Whole, false);
    let stats = source.stats("TOTAL", crate::app::profile::sql::Kind::Number).unwrap();
    assert_eq!(oa_scalar(&mut rig, &stats.sql), "3");
    for sql in [
        source.top("CUSTOMER_ID", crate::app::profile::sql::Kind::Number).unwrap().unwrap(),
        source.median("TOTAL", crate::app::profile::sql::Kind::Number, 3).unwrap().unwrap(),
        source.bounds("TOTAL", crate::app::profile::sql::Kind::Number).unwrap(),
        source.buckets("TOTAL", crate::app::profile::sql::Kind::Number, 0.0, 10.0).unwrap(),
        source.stats("PLACED", crate::app::profile::sql::Kind::Date).unwrap().sql,
        source.stats("STAMP", crate::app::profile::sql::Kind::Date).unwrap().sql,
        source.bounds("STAMP", crate::app::profile::sql::Kind::Date).unwrap(),
        source.stats("PLACED", crate::app::profile::sql::Kind::Other).unwrap().sql,
        source.top("PLACED", crate::app::profile::sql::Kind::Other).unwrap().unwrap(),
        crate::app::profile::sql::probe(ConnectionKind::Db2, &table, 2),
    ] {
        run_confirmed(&mut rig, &sql);
        vl_ok(&mut rig, &sql);
    }
    run_confirmed(&mut rig, &crate::app::profile::sql::probe(ConnectionKind::Db2, &table, 2));
    assert_eq!(rig.tab_cell(tab), "2");
    let first = crate::app::profile::sql::Source::new(ConnectionKind::Db2, table.clone(), crate::app::profile::sql::Sample::Rows { limit: 2, percent: None }, false);
    assert_eq!(oa_scalar(&mut rig, &first.stats("TOTAL", crate::app::profile::sql::Kind::Number).unwrap().sql), "2");
    let find = crate::app::find_data::sql::plan(
        ConnectionKind::Db2,
        Some(&scratch),
        "CUSTOMERS",
        &[
            engine_driver_api::sql::TableColumn { name: "ID".into(), data_type: "INTEGER".into(), primary_key: true, ..Default::default() },
            engine_driver_api::sql::TableColumn { name: "NAME".into(), data_type: "VARCHAR(40)".into(), ..Default::default() },
        ],
        &crate::app::find_data::sql::SearchOptions { text: "bo".into(), ..Default::default() },
    )
    .unwrap()
    .unwrap();
    run_confirmed(&mut rig, &find.sql);
    vl_ok(&mut rig, "find data");
    assert_eq!(rig.rows(), 1, "Bob, any case: {}", find.sql);
    let whole_word = crate::app::find_data::sql::SearchOptions { text: "Bob".into(), mode: crate::app::find_data::sql::MatchMode::WholeWord, ..Default::default() };
    let find = crate::app::find_data::sql::plan(
        ConnectionKind::Db2,
        Some(&scratch),
        "CUSTOMERS",
        &[engine_driver_api::sql::TableColumn { name: "NAME".into(), data_type: "VARCHAR(40)".into(), ..Default::default() }],
        &whole_word,
    )
    .unwrap()
    .unwrap();
    run_confirmed(&mut rig, &find.sql);
    vl_ok(&mut rig, "find data, whole word");
    assert_eq!(rig.rows(), 1, "{}", find.sql);
    // Dates and timestamps are written as quoted text, which Db2 reads as the column's own type; bytes as a BLOB of a hex constant.
    let target = crate::app::results::copy::SqlTarget {
        dialect: crate::sql_table::SqlDialect::DB2,
        binary: crate::sql_table::BinaryLiteral::for_kind(ConnectionKind::Db2),
    };
    let day = crate::app::results::copy::sql_literal(Some("2024-02-02"), "DATE", target).unwrap();
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.ORDERS WHERE PLACED >= {day}")), "2");
    let stamp = crate::app::results::copy::sql_literal(Some("2024-02-02 10:20:30.123456"), "TIMESTAMP(6)", target).unwrap();
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.ORDERS WHERE STAMP = {stamp}")), "1");
    let bytes = crate::app::results::copy::sql_literal(Some("0xdeadbeef"), "BLOB(1048576)", target).unwrap();
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM SYSIBM.SYSDUMMY1 WHERE {bytes} = BLOB(X'DEADBEEF')")), "1");
    // The key of a keyset read is a type Db2 orders as a literal does.
    assert!(crate::app::data_transfer::reader::key_type_allowed(ConnectionKind::Db2, "INTEGER"));

    // 6. The templates of the New menu run as they are (Db2 takes each of them).
    let make = |create| {
        crate::app::object_actions::create_templates::template(ConnectionKind::Db2, crate::sql_table::SqlDialect::DB2, create, Some(&scratch), Some("BULK_A"))
            .expect("offered")
            .expect("quotable")
            .text
    };
    use crate::app::object_actions::create_templates::CreateKind as Create;
    run_confirmed(&mut rig, &make(Create::Column));
    vl_ok(&mut rig, "the column template");
    run_confirmed(&mut rig, &make(Create::Sequence));
    vl_ok(&mut rig, "the sequence template");
    run_confirmed(&mut rig, &make(Create::Function));
    vl_ok(&mut rig, "the function template");
    run_confirmed(&mut rig, &make(Create::Procedure));
    vl_ok(&mut rig, "the procedure template");
    run_confirmed(&mut rig, &make(Create::Index));
    run_confirmed(&mut rig, &format!("DROP INDEX {scratch}.\"new_index\""));
    run_confirmed(&mut rig, &format!("DROP SEQUENCE {scratch}.\"new_sequence\""));
    run_confirmed(&mut rig, &format!("DROP FUNCTION {scratch}.\"new_function\""));
    run_confirmed(&mut rig, &format!("DROP PROCEDURE {scratch}.\"new_procedure\""));

    // 7. Rename, bulk Truncate and bulk Drop of tables through the menus, as the Db2 dialect words them.
    oa_menu(&mut rig, &node("BULK_B"), "object-menu-rename");
    oa_type(rig.visual, "object-name-input", "BULK_C");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    assert!(script.contains(&format!("RENAME TABLE \"{scratch}\".\"BULK_B\" TO \"BULK_C\";")), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM SYSCAT.TABLES WHERE TABSCHEMA = '{scratch}' AND TABNAME = 'BULK_C'")), "1");
    b2_select(&app, rig.visual, &[&node("BULK_A")]);
    oa_menu(&mut rig, &node("BULK_A"), "object-menu-truncate");
    let script = oa_script(rig.visual);
    assert!(script.contains(&format!("TRUNCATE TABLE \"{scratch}\".\"BULK_A\" IMMEDIATE;")), "{script}");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.BULK_A")), "0");
    oa_menu(&mut rig, &node("BULK_C"), "object-menu-drop");
    let script = oa_script(rig.visual);
    assert!(script.contains(&format!("DROP TABLE \"{scratch}\".\"BULK_C\";")), "{script}");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM SYSCAT.TABLES WHERE TABSCHEMA = '{scratch}' AND TABNAME = 'BULK_C'")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {scratch}.ORDERS")), "3", "an unselected table keeps its rows");
}

/// Explain on a real Db2: the tables are looked for, made after the user's yes when there are none (and dropped again by the test),
/// and the plan is read back from them into the tree.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_DB2_URI (a Db2 server of its own, a user with DBADM)"]
fn live_verify_db2_explain_reads_the_plan_from_the_explain_tables(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_DB2_URI") else { return };
    let scratch = vc_name("cf_vx").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Db2, DB2_DRIVER, &uri);
    // What the server has before: only the explain tables this test makes are dropped.
    let user = oa_scalar(&mut rig, "VALUES SESSION_USER");
    let count = |rig: &mut SqlRig<'_>, schema: &str| {
        oa_scalar(rig, &format!("SELECT COUNT(*) FROM SYSCAT.TABLES WHERE TABSCHEMA = '{schema}' AND TABNAME = 'EXPLAIN_OPERATOR'")) != "0"
    };
    let (had_own, had_shared) = (count(&mut rig, &user), count(&mut rig, "SYSTOOLS"));
    let mut cleanup = ["DROP TABLE {s}.ORDERS", "DROP TABLE {s}.CUSTOMERS", "DROP SCHEMA {s} RESTRICT"].map(|sql| sql.replace("{s}", &scratch)).to_vec();
    if !had_own && !had_shared {
        cleanup.insert(0, format!("CALL SYSPROC.SYSINSTALLOBJECTS('EXPLAIN', 'D', CAST(NULL AS VARCHAR(128)), '{}')", user.replace('\'', "''")));
    }
    let _cleanup = Db2Cleanup(rig.session.clone(), cleanup);
    run_confirmed(&mut rig, &format!("CREATE SCHEMA {scratch}"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.CUSTOMERS (ID INTEGER NOT NULL PRIMARY KEY, NAME VARCHAR(40) NOT NULL)"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.ORDERS (ID INTEGER NOT NULL PRIMARY KEY, CUSTOMER_ID INTEGER REFERENCES {scratch}.CUSTOMERS (ID), TOTAL DECIMAL(10,2))"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.CUSTOMERS VALUES (1, 'Ann'), (2, 'Bob')"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.ORDERS VALUES (1, 1, 10.5), (2, 1, 20), (3, 2, 30)"));

    let app = rig.app.clone();
    let tab = rig.tab;
    rig.set_sql(&format!("SELECT c.NAME, o.TOTAL FROM {scratch}.CUSTOMERS c JOIN {scratch}.ORDERS o ON o.CUSTOMER_ID = c.ID WHERE o.TOTAL > 5"));
    assert!(rig.rendered("explain-query"));
    rig.click("explain-query");
    if had_own || had_shared {
        // The tables are there: no question, and the plan comes.
        assert!(!rig.rendered("db2-explain-tables-create"));
    } else {
        // None: the user is asked first, and nothing is made before the yes.
        rig.wait_rendered("db2-explain-tables-create");
        assert!(rig.rendered("db2-explain-tables-statement"));
        assert!(!count(&mut rig, &user), "nothing is created before the user says yes");
        rig.click("db2-explain-tables-create");
    }
    let mut waited = 0;
    while rig.plan_nodes().is_none() && waited < 600 {
        settle(rig.visual);
        std::thread::sleep(std::time::Duration::from_millis(50));
        waited += 1;
    }
    let nodes = rig.plan_nodes().unwrap_or_else(|| panic!("the run produced a plan; status {:?}, log {:?}", rig.status(), rig.log_text()));
    assert!(nodes >= 4, "{nodes}");
    assert_eq!(rig.presentation(), crate::columns_panel::Presentation::Plan);
    app.read_with(rig.visual, |this, _| {
        let view = this.workspace.runtime(tab).unwrap().plan.as_ref().unwrap();
        assert_eq!(view.dialect, ExplainDialect::Db2);
        assert!(view.sql.contains("EXPLAIN PLAN SET QUERYTAG = 'tablex_plan' FOR SELECT c.NAME"), "{}", view.sql);
        assert_eq!(view.plan.nodes[0].operation, "RETURN");
        assert!(view.plan.total_cost.is_some_and(|cost| cost > 0.0), "{:?}", view.plan.total_cost);
        let scan = view.plan.nodes.iter().find(|node| node.object.as_deref().is_some_and(|object| object.starts_with(&format!("{scratch}.")))).expect("a scan of a table of the scratch schema");
        assert!(scan.est_rows.is_some());
        assert!(view.plan.nodes.iter().all(|node| node.parent.is_some() || node.depth == 0));
    });
    assert!(rig.rendered("plan-view") && rig.rendered("plan-row-0"));
    // A second Explain replaces the plan: the user's own tables keep one plan of ours, not two.
    rig.set_sql(&format!("SELECT * FROM {scratch}.ORDERS"));
    rig.click("explain-query");
    rig.wait_not_running("the second explain run");
    app.read_with(rig.visual, |this, _| {
        let view = this.workspace.runtime(tab).unwrap().plan.as_ref().unwrap();
        assert!(view.sql.contains(&format!("FROM {scratch}.ORDERS")) && view.plan.nodes.len() <= 3, "{} nodes", view.plan.nodes.len());
    });
    let schema = if had_own || !had_shared { user.clone() } else { "SYSTOOLS".into() };
    if schema == user {
        let plans = oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM \"{schema}\".EXPLAIN_STATEMENT WHERE QUERYTAG = 'tablex_plan' AND EXPLAIN_LEVEL = 'P'"));
        assert_eq!(plans, "1", "the earlier plan of ours was deleted");
    }
    // A Run brings the rows back (the count above ran in the editor: its text is the table's again).
    rig.set_sql(&format!("SELECT * FROM {scratch}.ORDERS"));
    rig.click("run-query");
    rig.wait_not_running("the Run after the plan");
    assert_eq!(rig.rows(), 3);
}
