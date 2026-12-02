// Fixes of the review of the 0.1.15 navigator work: Maintenance in plain auto-commit, bulk Truncate and Drop of tables that
// reference each other, the database a connection's own session is in, and what a selection may act on.
//
// * SQLite and DuckDB run through the REAL drivers behind real host sessions.
// * The PostgreSQL fixture tree uses the injected executor (it logs the statements instead of running them).

/// Gives the connection `key` a connection type with the commit settings given.
fn nf_connection_type(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: &str, auto_commit: bool, smart_commit: bool) {
    let connection = key.to_owned();
    app.update(visual, |this, cx| {
        let mut settings = (**this.settings).clone();
        settings.connection_types.push(crate::settings::connection::ConnectionType {
            id: "nf-type".into(),
            name: "nf".into(),
            auto_commit,
            smart_commit,
            ..Default::default()
        });
        *this.settings = std::sync::Arc::new(settings);
        let profile = crate::settings::connection::ConnectionProfile { type_id: "nf-type".into(), ..Default::default() };
        this.connection_policy.set_profile(&connection, profile);
        cx.notify();
    });
    settle(visual);
}

/// The review of a bulk action opens when the foreign keys of the tables are read.
fn nf_wait_review(visual: &mut gpui::VisualTestContext) {
    wait_until(visual, "the review dialog", |visual| visual.debug_bounds("changes-subject").is_some());
}

/// What the active tab is in: its commit mode, and whether it has a transaction open or a session of its own.
fn nf_active_tab_state(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> (CommitMode, bool, usize) {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("the maintenance tab").id;
        (this.commit_mode(tab), this.tab_tx(tab).is_some_and(TabTx::is_open), this.driver_runtime.tab_sessions.len())
    })
}

// ---- 2. Maintenance runs in auto-commit -------------------------------------------------------------------------------

/// A connection type that starts tabs in manual commit would send a BEGIN first, which SQLite's VACUUM refuses.
#[gpui::test]
fn maintenance_runs_in_autocommit_on_a_connection_type_that_starts_tabs_in_manual_commit(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    nf_connection_type(&rig.app, rig.visual, &key, false, false);
    let database = database_node(&key, "main");
    let (sql, failures) = b2_run_maintenance(&rig.app, rig.visual, &database, "maintenance-vacuum");
    assert_eq!(sql, "VACUUM \"main\";");
    assert_eq!(failures, 0, "VACUUM ran outside a transaction");
    // The run is over: the tab is the connection type's again (manual commit), so what is typed in it next is not forced to auto-commit.
    assert_eq!(nf_active_tab_state(&rig.app, rig.visual), (CommitMode::Manual, false, 0), "no BEGIN was sent, no session of its own");
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    assert!(rig.app.read_with(rig.visual, |this, _| this.tab_tx(tab).is_some_and(|tx| !tx.autocommit_only)), "forced auto-commit ended with the run");
    // A tab of the same type that is not the maintenance one still starts in manual commit.
    let fresh = rig.app.update(rig.visual, |this, _| {
        this.workspace.open_query_tab_with_metadata("SQL 2", TabMetadata { connection_id: key.clone(), ..Default::default() })
    });
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.commit_mode(fresh)), CommitMode::Manual);
}

/// Smart commit rates REINDEX of a table a modification and would hold its lock in a transaction until Commit.
#[gpui::test]
fn maintenance_leaves_no_transaction_open_on_a_connection_type_with_smart_commit(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    nf_connection_type(&rig.app, rig.visual, &key, true, true);
    let items = oa_table(&rig, "items");
    b2_select(&rig.app, rig.visual, &[&items]);
    let (sql, failures) = b2_run_maintenance(&rig.app, rig.visual, &items, "maintenance-reindex");
    assert_eq!(sql, "REINDEX \"main\".\"items\";");
    assert_eq!(failures, 0);
    assert_eq!(nf_active_tab_state(&rig.app, rig.visual), (CommitMode::Auto, false, 0), "no transaction, no session of its own");
    // The forced auto-commit ended with the run: the tab is under the connection type's rules again for what is typed in it next (the
    // run itself went out on the shared session, which a tab never leaves, so smart commit has no session of its own to give it).
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    assert!(rig.app.read_with(rig.visual, |this, _| this.tab_tx(tab).is_some_and(|tx| !tx.autocommit_only)));
}

/// PostgreSQL: the statements Maintenance builds, and the tab they open, in plain auto-commit.
#[gpui::test]
fn postgres_maintenance_tabs_are_in_auto_commit_whatever_the_connection_type_says(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    for (auto_commit, smart_commit) in [(false, false), (true, true)] {
        nf_connection_type(&app, visual, OA_PG, auto_commit, smart_commit);
        let schema = schema_node(OA_PG, "warehouse", "public");
        app.update(visual, |this, cx| this.run_maintenance(crate::sql_ddl::MaintenanceOp::Reindex, &schema, cx));
        settle(visual);
        app.read_with(visual, |this, _| {
            let tab = this.workspace.active_tab().expect("the maintenance tab");
            assert_eq!(tab.sql, "REINDEX SCHEMA \"public\";");
            assert_eq!(this.commit_mode(tab.id), CommitMode::Auto, "auto_commit {auto_commit}, smart_commit {smart_commit}");
            assert!(this.tab_tx(tab.id).is_some_and(|tx| tx.autocommit_only));
            assert!(!this.smart_session_wanted(tab.id));
        });
    }
}

// ---- 3. several tables that reference each other ----------------------------------------------------------------------------

const NF_FK_SEED: &str = "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT); \
     CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id)); \
     INSERT INTO customers VALUES (1, 'a'), (2, 'b'); \
     INSERT INTO orders VALUES (1, 1), (2, 2);";

/// The tree lists the parent first; the review puts the table that references it before it, so neither statement is refused.
#[gpui::test]
fn sqlite_empties_and_drops_tables_that_reference_each_other_without_cascade(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NF_FK_SEED);
    let mut rig = oa_rig(cx, &db);
    let (customers, orders) = (oa_table(&rig, "customers"), oa_table(&rig, "orders"));
    b2_select(&rig.app, rig.visual, &[&customers, &orders]);
    oa_menu_on(&rig.app, rig.visual, &customers, "object-menu-truncate");
    nf_wait_review(rig.visual);
    assert_eq!(oa_script(rig.visual), "DELETE FROM \"main\".\"orders\";\nDELETE FROM \"main\".\"customers\";");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(db.sql("SELECT (SELECT count(*) FROM customers) + (SELECT count(*) FROM orders)"), "0");

    b2_select(&rig.app, rig.visual, &[&customers, &orders]);
    oa_menu_on(&rig.app, rig.visual, &orders, "object-menu-drop");
    nf_wait_review(rig.visual);
    assert_eq!(oa_script(rig.visual), "DROP TABLE \"main\".\"orders\";\nDROP TABLE \"main\".\"customers\";");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name IN ('customers', 'orders')"), "0");
}

#[gpui::test]
fn duckdb_empties_and_drops_tables_that_reference_each_other_without_cascade(cx: &mut TestAppContext) {
    let (path, database) = duckdb_file();
    let _guard = DuckdbFileGuard(path.clone());
    let mut rig = duckdb_rig(cx, &path);
    rig.seed(
        "CREATE TABLE owners(id INTEGER PRIMARY KEY); \
         CREATE TABLE pets(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES owners(id)); \
         INSERT INTO owners VALUES (1), (2); INSERT INTO pets VALUES (1, 1), (2, 2);",
    );
    let key = rig.key.clone();
    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, "main"));
    rig.expand(&group_node(&key, &database, "main", ObjectGroup::Tables));
    let (owners, pets) = (object_node(&key, &database, "main", "owners"), object_node(&key, &database, "main", "pets"));
    let (app, visual) = (rig.app.clone(), &mut *rig.visual);

    b2_select(&app, visual, &[&owners, &pets]);
    oa_menu_on(&app, visual, &owners, "object-menu-truncate");
    nf_wait_review(visual);
    // The table that references the other first. (DuckDB then still refuses to empty a table whose referencing rows went in the
    // same transaction, a limitation it documents; the review is not applied here.)
    assert_eq!(oa_script(visual), "TRUNCATE TABLE \"main\".\"pets\";\nTRUNCATE TABLE \"main\".\"owners\";");
    visual.simulate_keystrokes("escape");
    settle(visual);

    let visual = &mut *rig.visual;
    b2_select(&app, visual, &[&owners, &pets]);
    oa_menu_on(&app, visual, &pets, "object-menu-drop");
    nf_wait_review(visual);
    // The table that references the other first (DuckDB drops one table per statement).
    assert_eq!(oa_script(visual), "DROP TABLE \"main\".\"pets\";\nDROP TABLE \"main\".\"owners\";");
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    let report = oa_host(&app, visual).read_with(visual, |host, _| host.review_report()).expect("a report");
    assert!(!report.1, "the drop ran: {}", report.0);
    // (`committed` counts the rows of the query.)
    assert_eq!(committed(&rig, "SELECT table_name FROM information_schema.tables WHERE table_name IN ('owners', 'pets')"), 0, "both tables are gone");
}

/// PostgreSQL takes one statement for the list: the order of the tree is fine, and CASCADE touches nothing unasked.
#[gpui::test]
fn postgres_empties_and_drops_several_tables_in_one_statement(cx: &mut TestAppContext) {
    let (app, visual, ran, _) = oa_pg(cx);
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    let (first, second) = (oa_pg_object(&tables[0]), oa_pg_object(&tables[1]));
    let list = format!("\"public\".\"{}\", \"public\".\"{}\"", tables[0], tables[1]);
    b2_select(&app, visual, &[&first, &second]);
    oa_menu_on(&app, visual, &first, "object-menu-truncate");
    assert_eq!(oa_script(visual), format!("TRUNCATE TABLE {list};"));
    oa_click(visual, "changes-option-restart_identity");
    assert_eq!(oa_script(visual), format!("TRUNCATE TABLE {list} RESTART IDENTITY;"));
    oa_click(visual, "changes-option-cascade");
    assert_eq!(oa_script(visual), format!("TRUNCATE TABLE {list} RESTART IDENTITY CASCADE;"));
    oa_click(visual, "changes-understood");
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    let statements = ran.lock().unwrap().clone();
    assert_eq!(statements.iter().filter(|sql| sql.starts_with("TRUNCATE")).count(), 1, "{statements:?}");
    ran.lock().unwrap().clear();

    b2_select(&app, visual, &[&first, &second]);
    oa_menu_on(&app, visual, &first, "object-menu-drop");
    assert_eq!(oa_script(visual), format!("DROP TABLE {list};"));
    oa_click(visual, "changes-option-cascade");
    assert_eq!(oa_script(visual), format!("DROP TABLE {list} CASCADE;"));
}

// ---- 4. the database the connection's own session is in ----------------------------------------------------------------------

#[test]
fn the_session_database_is_read_as_the_session_reads_the_address() {
    use crate::connections::ConnectionKind::{Clickhouse, Mariadb, Mssql, Mysql, Postgres, Sqlite};
    use super::object_actions::session_database as database;
    // The path.
    assert_eq!(database(Postgres, "postgres://u@h:5432/shop").as_deref(), Some("shop"));
    assert_eq!(database(Postgres, "postgresql://u@h/sh%20op").as_deref(), Some("sh op"));
    // `dbname=` of the query.
    assert_eq!(database(Postgres, "postgres://u@h/?dbname=app").as_deref(), Some("app"));
    assert_eq!(database(Postgres, "postgres://u@h?sslmode=require&dbname=app").as_deref(), Some("app"));
    // None named: the session connects to `postgres`.
    assert_eq!(database(Postgres, "postgres://u@h").as_deref(), Some("postgres"));
    assert_eq!(database(Postgres, "postgres://u@h/").as_deref(), Some("postgres"));
    // MySQL and MariaDB: the path or nothing; SQL Server reads its path only.
    assert_eq!(database(Mysql, "mysql://u@h/shop").as_deref(), Some("shop"));
    assert_eq!(database(Mariadb, "mariadb://u@h:3307/shop").as_deref(), Some("shop"));
    assert_eq!(database(Mysql, "mysql://u@h"), None);
    assert_eq!(database(Mssql, "sqlserver://u@h:1433/master").as_deref(), Some("master"));
    assert_eq!(database(Mssql, "sqlserver://u@h"), None);
    // `database=` / `databaseName=` are JDBC forms the importer turns into the path; the driver refuses them ("unknown SQL Server URI
    // parameter"), so no saved address that connects names its database that way.
    assert_eq!(database(Mssql, "sqlserver://u@h?databaseName=x"), None);
    assert_eq!(database(Mssql, "sqlserver://u@h:1433;database=x"), None);
    assert_eq!(database(Sqlite, "sqlite:///tmp/a.db"), None);
    assert_eq!(database(Clickhouse, "clickhouse://h/db"), None);
}

#[gpui::test]
fn dropping_the_database_the_connections_own_session_is_in_is_refused_before_the_server_is_asked(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let (warehouse, reporting) = (database_node(OA_PG, "warehouse"), database_node(OA_PG, "reporting"));
    let set_uri = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, uri: &str| {
        let uri = uri.to_owned();
        app.update(visual, |this, _| {
            this.saved_connections.iter_mut().filter(|saved| saved.matches_id(OA_PG)).for_each(|saved| saved.uri = uri.clone());
        });
    };
    let drop = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId| {
        app.update_in(visual, |this, window, cx| {
            this.sidebar.notice = None;
            this.object_action = None;
            this.run_object_menu_item(ObjectMenuItem::DropNamespace(crate::sql_ddl::NamespaceKind::Database), id, window, cx);
        });
        settle(visual);
        let answer = app.read_with(visual, |this, _| (this.object_action.is_some(), this.sidebar.notice.clone()));
        // One dialog at a time: the next review needs this one closed.
        visual.simulate_keystrokes("escape");
        settle(visual);
        answer
    };
    // The path, the query, and the one the address leaves out (`postgres`, which the tree does not list).
    for (uri, own) in [("postgres://u@h/reporting", Some(&reporting)), ("postgres://u@h/?dbname=reporting", Some(&reporting)), ("postgres://u@h/warehouse", Some(&warehouse)), ("postgres://u@h", None)] {
        set_uri(&app, visual, uri);
        for id in [&warehouse, &reporting] {
            let (reviewed, notice) = drop(&app, visual, id);
            if own == Some(id) {
                assert!(!reviewed, "{uri}: no review of the database the session is in");
                assert!(notice.as_deref().is_some_and(|notice| notice.contains("tablex is connected to") && notice.contains("drop")), "{uri}: {notice:?}");
            } else {
                assert!(reviewed, "{uri}: another database is reviewed ({notice:?})");
            }
        }
    }
    // The other database is the session the review applies from.
    set_uri(&app, visual, "postgres://u@h/?dbname=reporting");
    drop(&app, visual, &warehouse);
    let origin = oa_host(&app, visual).read_with(visual, |host, _| host.origin());
    assert_eq!(origin.database, "reporting");
}

/// What a dropped or renamed schema or database leaves behind: the tabs open on it stay, and the notice says so.
#[gpui::test]
fn tabs_open_on_a_dropped_or_renamed_namespace_stay_and_the_notice_says_so(cx: &mut TestAppContext) {
    use crate::sql_ddl::{Change, NamespaceKind};
    let (app, visual, ..) = oa_pg(cx);
    let origin = crate::app::structure_edit::apply::TableOrigin { connection: OA_PG.into(), database: "warehouse".into(), schema: String::new(), object: String::new() };
    app.update(visual, |this, _| {
        let tab = this.workspace.open_query_tab("Query");
        let tab = this.workspace.tab_mut(tab).unwrap();
        (tab.connection_id, tab.database, tab.schema) = (OA_PG.into(), "warehouse".into(), Some("analytics".into()));
    });
    let notice_after = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, change: Change| {
        app.update(visual, |this, cx| {
            this.sidebar.notice = None;
            this.refresh_after_object_action(&origin, &[change], cx);
        });
        app.read_with(visual, |this, _| this.sidebar.notice.clone())
    };
    let dropped = notice_after(&app, visual, Change::DropNamespace { kind: NamespaceKind::Schema, name: "analytics".into(), cascade: false });
    assert!(dropped.as_deref().is_some_and(|notice| notice.contains("1 open tab(s) of analytics stay open") && notice.contains("no longer exists")), "{dropped:?}");
    let renamed = notice_after(&app, visual, Change::RenameNamespace { kind: NamespaceKind::Schema, name: "analytics".into(), to: "stats".into() });
    assert!(renamed.as_deref().is_some_and(|notice| notice.contains("1 open tab(s) of analytics stay open") && notice.contains("old name")), "{renamed:?}");
    // Another schema's tabs are none of its business.
    let other = notice_after(&app, visual, Change::DropNamespace { kind: NamespaceKind::Schema, name: "audit".into(), cascade: false });
    assert_eq!(other, None);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().len()), 2, "the tab stays (the welcome tab and the query)");
    // In Vietnamese, too.
    crate::i18n::set(crate::i18n::Locale::Vi);
    let vi = notice_after(&app, visual, Change::DropNamespace { kind: NamespaceKind::Schema, name: "analytics".into(), cascade: false });
    crate::i18n::set(crate::i18n::Locale::En);
    assert!(vi.as_deref().is_some_and(|notice| notice.contains("tab đang mở của analytics")), "{vi:?}");
}

// ---- 5. what a selection may act on --------------------------------------------------------------------------------------------

/// Tables of two schemas of a database, and of two databases, are not one namespace: nothing destructive acts on them.
#[gpui::test]
fn a_selection_across_schemas_or_databases_offers_copy_and_no_bulk_action(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let (warehouse, reporting) = ("warehouse", "reporting");
    app.update(visual, |this, _| {
        for node in [
            schema_node(OA_PG, warehouse, "analytics"),
            group_node(OA_PG, warehouse, "analytics", ObjectGroup::Tables),
            database_node(OA_PG, reporting),
            schema_node(OA_PG, reporting, "public"),
            group_node(OA_PG, reporting, "public", ObjectGroup::Tables),
        ] {
            this.apply_scenario_expansion(&node);
        }
    });
    settle(visual);
    let first_of = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, database: &str, schema: &str| {
        let group = group_node(OA_PG, database, schema, ObjectGroup::Tables);
        app.read_with(visual, |this, _| this.navigator.loaded_children(&group).and_then(|children| children.iter().find(|child| matches!(child, NavigatorNodeId::Object { .. })).cloned()))
            .unwrap_or_else(|| panic!("{database}.{schema} lists a table"))
    };
    let public = oa_pg_object(&b2_pg_tables(&app, visual, ObjectGroup::Tables)[0]);
    let analytics = first_of(&app, visual, warehouse, "analytics");
    let elsewhere = first_of(&app, visual, reporting, "public");
    for pair in [[&public, &analytics], [&public, &elsewhere]] {
        b2_select(&app, visual, &pair);
        app.read_with(visual, |this, _| {
            for id in pair {
                let items = this.object_menu_items(id);
                assert!(items.contains(&ObjectMenuItem::CopyObjects), "{id:?}: {items:?}");
                let destructive = items.iter().any(|item| {
                    matches!(item, ObjectMenuItem::Drop(_) | ObjectMenuItem::Truncate | ObjectMenuItem::ExportData | ObjectMenuItem::TransferData | ObjectMenuItem::Rename(_) | ObjectMenuItem::ImportData)
                });
                assert!(!destructive, "{id:?}: {items:?}");
                assert!(this.bulk_selection(id).is_none(), "{id:?}");
                assert!(this.maintenance_ops_of(id).is_empty(), "{id:?}");
            }
        });
    }
}

/// A search that hides some of the selected tables just before a bulk drop leaves them out: only what the tree shows goes.
#[gpui::test]
fn a_bulk_drop_after_a_filter_hid_some_of_the_selected_tables_drops_only_the_visible_ones(cx: &mut TestAppContext) {
    let db = SqliteDb::new(BATCH2_SEED);
    let mut rig = oa_rig(cx, &db);
    let (items, other, third) = (oa_table(&rig, "items"), oa_table(&rig, "other"), oa_table(&rig, "third"));
    b2_select(&rig.app, rig.visual, &[&items, &other, &third]);
    rig.app.update(rig.visual, |this, cx| this.update_sidebar_search(crate::navigator::SearchOptions { query: "th".into(), ..Default::default() }, cx));
    settle(rig.visual);
    let shown = rig.app.read_with(rig.visual, |this, _| this.navigator.selection_in_visible_order());
    assert_eq!(shown, [other.clone(), third.clone()], "items is selected, and hidden");
    oa_menu_on(&rig.app, rig.visual, &other, "object-menu-drop");
    nf_wait_review(rig.visual);
    assert_eq!(oa_script(rig.visual), "DROP TABLE \"main\".\"other\";\nDROP TABLE \"main\".\"third\";");
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name = 'items'"), "1", "the hidden table is still there");
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name IN ('other', 'third')"), "0");
}

// ---- live server (a dedicated tablex-test-* container; ignored without the URI) ---------------------------------------------

/// Two tables of a scratch schema where one references the other, emptied and dropped together through the menus on a live
/// PostgreSQL: one statement each, no CASCADE, nothing else touched.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (container tablex-test-pg)"]
fn live_postgresql_empties_and_drops_tables_that_reference_each_other_without_cascade(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_PG_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI to a dedicated tablex-test-* container URI");
        return;
    };
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let scratch = format!("cf_fk_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let mut rig = nav_rig(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let key = rig.key.clone();
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP SCHEMA IF EXISTS {scratch} CASCADE")]);
    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    oa_menu(&mut rig, &database_node(&key, &database), "object-menu-new-schema");
    oa_type(rig.visual, "object-name-input", &scratch);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &schema_node(&key, &database, &scratch));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.parent(id int primary key)"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.child(id int primary key, parent_id int references {scratch}.parent(id))"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.parent VALUES (1)"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.child VALUES (1, 1)"));
    rig.expand(&schema_node(&key, &database, &scratch));
    rig.expand(&group_node(&key, &database, &scratch, ObjectGroup::Tables));
    let (parent, child) = (object_node(&key, &database, &scratch, "parent"), object_node(&key, &database, &scratch, "child"));
    let app = rig.app.clone();

    let list = format!("\"{scratch}\".\"child\", \"{scratch}\".\"parent\"");
    b2_select(&app, rig.visual, &[&child, &parent]);
    oa_menu(&mut rig, &child, "object-menu-truncate");
    assert_eq!(oa_script(rig.visual), format!("TRUNCATE TABLE {list};"));
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT (SELECT count(*) FROM {scratch}.parent) + (SELECT count(*) FROM {scratch}.child)")), "0");

    b2_select(&app, rig.visual, &[&child, &parent]);
    oa_menu(&mut rig, &child, "object-menu-drop");
    assert_eq!(oa_script(rig.visual), format!("DROP TABLE {list};"));
    rig.click("changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.tables WHERE table_schema = '{scratch}'")), "0");
}
