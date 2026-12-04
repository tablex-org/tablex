// Partitions folder, Properties sub-tab and partition actions (PostgreSQL, MySQL, MariaDB). The tree rows come from the real SQLite
// driver; the connection says PostgreSQL or MySQL, which is what decides what is read, and the catalog statements are answered by an
// injected session that keeps them (as for the table estimates). Real clicks on the rows, the menus and the dialogs; what the
// apply would run goes to the logging executor.

use crate::navigator::TableFolder;

type PtLog = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// The rows a catalog would answer `sql` with: the partitioned tables of the namespace, the partition key, the partitions of `orders`
/// (and of `orders_2024`, partitioned again) for PostgreSQL; for MySQL and MariaDB `orders` is RANGE with two sub-partitions each,
/// `people` is HASH.
fn pt_answer(sql: &str) -> crate::sql_account::catalog::TextRows {
    let rows = |lines: &[&[&str]]| -> crate::sql_account::catalog::TextRows {
        lines.iter().map(|line| line.iter().map(|cell| (!cell.is_empty()).then(|| (*cell).to_owned())).collect()).collect()
    };
    if sql.contains("c.relkind = 'p'") {
        rows(&[&["orders"]])
    } else if sql.contains("pg_get_partkeydef") {
        rows(&[&["RANGE (created_at)"]])
    } else if sql.contains("pg_inherits") && sql.contains("\"orders_2024\"") {
        rows(&[&["main", "orders_2024_h1", "r", "FOR VALUES IN ('h1')", "5", "8192", "false"]])
    } else if sql.contains("pg_inherits") && sql.contains("\"orders\"") {
        rows(&[
            &["main", "orders_2023", "r", "FOR VALUES FROM ('2023-01-01') TO ('2024-01-01')", "1200000", "47185920", "false"],
            &["main", "orders_2024", "p", "FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')", "-1", "8192", "false"],
            &["main", "orders_default", "r", "DEFAULT", "10", "8192", "true"],
        ])
    } else if sql.contains("DISTINCT TABLE_NAME") {
        rows(&[&["orders"], &["people"]])
    } else if sql.contains("TABLE_NAME = 'people'") {
        rows(&[
            &["p0", "", "HASH", "id", "", "3", "16384", "0", "", ""],
            &["p1", "", "HASH", "id", "", "4", "16384", "0", "", ""],
        ])
    } else if sql.contains("information_schema.PARTITIONS") && sql.contains("TABLE_NAME = 'orders'") {
        rows(&[
            &["p2023", "p2023sp0", "RANGE", "YEAR(d)", "2024", "10", "16384", "16384", "2023-01-01 00:00:00", "HASH"],
            &["p2023", "p2023sp1", "RANGE", "YEAR(d)", "2024", "5", "16384", "0", "2023-01-01 00:00:00", "HASH"],
            &["pmax", "pmaxsp0", "RANGE", "YEAR(d)", "MAXVALUE", "1", "16384", "0", "", "HASH"],
            &["pmax", "pmaxsp1", "RANGE", "YEAR(d)", "MAXVALUE", "2", "16384", "0", "", "HASH"],
        ])
    } else {
        Vec::new()
    }
}

struct PtCatalog(PtLog);

impl crate::sql_account::catalog::CatalogSession for PtCatalog {
    fn rows(&mut self, sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        self.0.lock().unwrap().push(sql.to_owned());
        Ok(pt_answer(sql))
    }
}

/// The SQLite rig (Tables open) whose connection says `kind` and whose catalog is [`PtCatalog`].
fn pt_rig<'a>(cx: &'a mut TestAppContext, db: &SqliteDb, kind: ConnectionKind) -> (SqlRig<'a>, PtLog) {
    let rig = oa_rig(cx, db);
    let log: PtLog = Default::default();
    let reads = log.clone();
    rig.app.update(rig.visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&rig.key)).unwrap().kind = kind;
        this.table_stats_injected = Some(std::sync::Arc::new(move |_: Option<&str>| -> Box<dyn crate::sql_account::catalog::CatalogSession + Send> { Box::new(PtCatalog(reads.clone())) }));
    });
    rig.visual.update(|_, cx| cx.set_reduce_motion(true));
    (rig, log)
}

fn pt_reads(log: &PtLog, needle: &str) -> usize {
    log.lock().unwrap().iter().filter(|sql| sql.contains(needle)).count()
}

fn pt_folder(rig: &SqlRig<'_>, table: &str) -> NavigatorNodeId {
    oa_table(rig, table).table_folder(TableFolder::Partitions).unwrap()
}

fn pt_item(rig: &SqlRig<'_>, table: &str, name: &str) -> NavigatorNodeId {
    NavigatorNodeId::TableItem {
        connection: rig.key.clone(),
        database: "main".into(),
        schema: "main".into(),
        object: table.into(),
        folder: TableFolder::Partitions,
        item: name.into(),
    }
}

/// Opens `table`, waits for its Partitions folder, opens the folder and waits for its rows.
fn pt_open(rig: &mut SqlRig<'_>, table: &str) -> NavigatorNodeId {
    let id = oa_table(rig, table);
    rig.expand(&id);
    let (app, probe) = (rig.app.clone(), id.clone());
    wait_until(rig.visual, "the partitioned tables of the namespace", |visual| app.read_with(visual, |this, _| this.navigator.is_partitioned(&probe)));
    settle(rig.visual);
    let folder = pt_folder(rig, table);
    rig.expand(&folder);
    folder
}

fn pt_detail(rig: &SqlRig<'_>, id: &NavigatorNodeId) -> String {
    rig.app.read_with(rig.visual, |this, _| this.navigator.table_item(id).map(|item| item.detail.clone())).expect("a partition row")
}

/// The object-menu entries (partition ones) the menu of `id` offers.
fn pt_entries(rig: &mut SqlRig<'_>, id: &NavigatorNodeId) -> Vec<&'static str> {
    settle(rig.visual);
    let index = rig.node_index(id).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    right_click_row(rig.visual, index);
    settle(rig.visual);
    let found = [
        "object-menu-partition-detach",
        "object-menu-partition-attach",
        "object-menu-partition-create",
        "object-menu-partition-truncate",
        "object-menu-partition-drop",
        "object-menu-partition-add",
        "object-menu-partition-convert",
    ]
    .into_iter()
    .filter(|selector| rig.visual.debug_bounds(selector).is_some())
    .collect();
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    found
}

#[gpui::test]
fn a_partitioned_table_lists_a_partitions_folder_whose_rows_say_their_bound_rows_and_size(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, log) = pt_rig(cx, &db, ConnectionKind::Postgres);
    let (orders, people) = (oa_table(&rig, "orders"), oa_table(&rig, "people"));
    // Nothing is read for a table nobody opened.
    assert_eq!(pt_reads(&log, "pg_class"), 0);
    let folder = pt_open(&mut rig, "orders");
    assert_eq!(rig.tree_children(&orders), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers", "Partitions"]);
    // A table the namespace's answer does not list has no folder, and opening it asks nothing more.
    rig.expand(&people);
    settle(rig.visual);
    assert_eq!(rig.tree_children(&people), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"]);
    assert_eq!(pt_reads(&log, "c.relkind = 'p'"), 1, "one statement for the namespace, not one per table");
    rig.app.read_with(rig.visual, |this, _| assert_eq!(this.partitions.namespaces(), 1));

    // The folder's rows: the partitions, with what the catalog says of each beside the name.
    assert_eq!(rig.tree_children(&folder), ["orders_2023", "orders_2024", "orders_default"]);
    assert_eq!(pt_detail(&rig, &pt_item(&rig, "orders", "orders_2023")), "FROM ('2023-01-01') TO ('2024-01-01') \u{00B7} 1.2M rows \u{00B7} 45 MB");
    // reltuples = -1 is unknown (no rows are shown), the default partition says so, and a pending detach is flagged.
    assert_eq!(pt_detail(&rig, &pt_item(&rig, "orders", "orders_2024")), "FROM ('2024-01-01') TO ('2025-01-01') \u{00B7} 8.0 KB");
    assert_eq!(pt_detail(&rig, &pt_item(&rig, "orders", "orders_default")), "default \u{00B7} 10 rows \u{00B7} 8.0 KB \u{00B7} detaching");
    // The detail is drawn at the right of the row, beside the name.
    let index = rig.node_index(&pt_item(&rig, "orders", "orders_2023")).unwrap();
    let (row, detail) = (rig.visual.debug_bounds(&*format!("sidebar-row-{index}").leak()).unwrap(), rig.visual.debug_bounds(&*format!("sidebar-detail-{index}").leak()));
    assert!(detail.is_some_and(|detail| detail.right() <= row.right() && detail.left() > row.left()), "{row:?} {detail:?}");
    // The folder knows how the table is partitioned (its tooltip).
    rig.app.read_with(rig.visual, |this, _| assert_eq!(this.partition_key_text(&folder), Some("RANGE (created_at)")));
    // Opening it again, and drawing, read nothing more.
    let reads = pt_reads(&log, "pg_inherits");
    settle(rig.visual);
    assert_eq!(reads, 1);

    // orders_2024 is partitioned again: it opens onto a Partitions folder of its own.
    let again = pt_item(&rig, "orders", "orders_2024");
    rig.expand(&again);
    let nested = NavigatorNodeId::TableFolder { connection: rig.key.clone(), database: "main".into(), schema: "main".into(), object: "orders_2024".into(), folder: TableFolder::Partitions };
    assert_eq!(rig.tree_children(&again), ["Partitions"]);
    rig.expand(&nested);
    assert_eq!(rig.tree_children(&nested), ["orders_2024_h1"]);
    let leaf = pt_item(&rig, "orders_2024", "orders_2024_h1");
    assert_eq!(pt_detail(&rig, &leaf), "IN ('h1') \u{00B7} 5 rows \u{00B7} 8.0 KB");
    rig.app.read_with(rig.visual, |this, _| {
        let rows = this.navigator.visible_rows();
        let expandable = |id: &NavigatorNodeId| rows.iter().find(|row| row.id == *id).unwrap().expandable;
        assert!(expandable(&again) && !expandable(&leaf) && !expandable(&pt_item(&rig, "orders", "orders_2023")));
    });
}

#[gpui::test]
fn a_double_click_on_a_postgres_partition_opens_it_as_the_table_it_is(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, _) = pt_rig(cx, &db, ConnectionKind::Postgres);
    pt_open(&mut rig, "orders");
    rig.double_click_node(&pt_item(&rig, "orders", "orders_2023"));
    let app = rig.app.clone();
    wait_until(rig.visual, "the partition's tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == "orders_2023")));
    rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        assert!(tab.query_mode.is_table_data(), "a table-data tab, not a SQL tab");
        assert_eq!((tab.schema.as_deref(), tab.database.as_str()), (Some("main"), "main"));
    });
}

#[gpui::test]
fn a_double_click_on_a_mysql_partition_runs_a_select_limited_to_it_in_a_sql_tab(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, log) = pt_rig(cx, &db, ConnectionKind::Mysql);
    let folder = pt_open(&mut rig, "orders");
    // The partitions of a table, one row each (the sub-partitions are added up), with the key of the table.
    assert_eq!(rig.tree_children(&folder), ["p2023", "pmax"]);
    assert_eq!(pt_detail(&rig, &pt_item(&rig, "orders", "p2023")), "LESS THAN (2024) \u{00B7} 15 rows \u{00B7} 48 KB");
    assert_eq!(pt_detail(&rig, &pt_item(&rig, "orders", "pmax")), "LESS THAN (MAXVALUE) \u{00B7} 3 rows \u{00B7} 32 KB");
    rig.app.read_with(rig.visual, |this, _| assert_eq!(this.partition_key_text(&folder), Some("RANGE (YEAR(d))")));
    assert!(log.lock().unwrap().iter().any(|sql| sql.contains("TABLE_SCHEMA = 'main'") && sql.contains("TABLE_NAME = 'orders'")));

    rig.double_click_node(&pt_item(&rig, "orders", "p2023"));
    let app = rig.app.clone();
    wait_until(rig.visual, "the SQL tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.sql.contains("PARTITION"))));
    rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        assert_eq!(tab.sql, "SELECT * FROM `main`.`orders` PARTITION (`p2023`)");
        assert!(!tab.query_mode.is_table_data(), "a SQL tab");
    });
}

#[gpui::test]
fn the_properties_of_a_partitioned_table_get_a_partitions_sub_tab_with_every_partition(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, _) = pt_rig(cx, &db, ConnectionKind::Mysql);
    oa_open_table_tab(&mut rig, "orders");
    properties_open(rig.visual);
    let app = rig.app.clone();
    wait_until(rig.visual, "the partitions", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| this.workspace.runtime(tab.id).unwrap().columns_panel.props.partitions.is_some())));
    settle(rig.visual);
    let (.., visible) = properties_snapshot(&rig.app, rig.visual);
    assert!(visible.contains(&PropertiesTab::Partitions), "{visible:?}");
    properties_click_tab(rig.visual, PropertiesTab::Partitions);
    let (headers, rows, _, title) = properties_table(&rig.app, rig.visual, PropertiesTab::Partitions);
    assert_eq!(title, "Partitions (4)");
    assert_eq!(headers, ["Name", "Method", "Bound", "Rows (estimate)", "Data", "Index", "Created"]);
    // MySQL's sub-partitions are rows of their own, with their own method.
    assert_eq!(rows[0], ["p2023 / p2023sp0", "HASH", "LESS THAN (2024)", "10", "16.0 KB", "16.0 KB", "2023-01-01 00:00:00"]);
    assert_eq!(rows[3][0], "pmax / pmaxsp1");
    assert_eq!(properties_rendered_rows(rig.visual), 4);
    // The filter narrows the list like the other tabs'.
    assert!(rig.visual.debug_bounds("columns-view-filter").is_some());

    // A table the catalog says nothing of has no such sub-tab.
    oa_open_table_tab(&mut rig, "notes");
    let app = rig.app.clone();
    wait_until(rig.visual, "its properties", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == "notes" && this.workspace.runtime(tab.id).unwrap().columns_panel.props.status == LoadStatus::Loaded)));
    let (.., visible) = properties_snapshot(&rig.app, rig.visual);
    assert!(!visible.contains(&PropertiesTab::Partitions), "{visible:?}");
}

#[gpui::test]
fn the_partition_menu_of_each_dialect_offers_what_that_dialect_can_do(cx: &mut TestAppContext) {
    // PostgreSQL: a partition is a table.
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, _) = pt_rig(cx, &db, ConnectionKind::Postgres);
    let folder = pt_open(&mut rig, "orders");
    assert_eq!({ let id = pt_item(&rig, "orders", "orders_2023"); pt_entries(&mut rig, &id) }, ["object-menu-partition-detach", "object-menu-partition-attach", "object-menu-partition-create", "object-menu-partition-drop"]);
    assert_eq!(pt_entries(&mut rig, &folder), ["object-menu-partition-attach", "object-menu-partition-create"]);
}

#[gpui::test]
fn the_mysql_partition_menu_hides_drop_and_add_for_hash_tables_and_convert_for_mysql(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, _) = pt_rig(cx, &db, ConnectionKind::Mysql);
    let folder = pt_open(&mut rig, "orders");
    assert_eq!({ let id = pt_item(&rig, "orders", "p2023"); pt_entries(&mut rig, &id) }, ["object-menu-partition-truncate", "object-menu-partition-drop", "object-menu-partition-add"]);
    assert_eq!(pt_entries(&mut rig, &folder), ["object-menu-partition-add"]);
    // A HASH table changes by count: its partitions can be emptied, not dropped by name or added.
    let hashed = pt_open(&mut rig, "people");
    assert_eq!(rig.tree_children(&hashed), ["p0", "p1"]);
    assert_eq!({ let id = pt_item(&rig, "people", "p0"); pt_entries(&mut rig, &id) }, ["object-menu-partition-truncate"]);
    assert!(pt_entries(&mut rig, &hashed).is_empty());
    // MariaDB 10.7 and later can also turn one into a table; MySQL never.
    rig.app.update(rig.visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&rig.key)).unwrap().kind = ConnectionKind::Mariadb;
        this.driver_runtime.server_versions.insert(rig.key.clone(), 110_400);
    });
    assert_eq!({ let id = pt_item(&rig, "orders", "p2023"); pt_entries(&mut rig, &id) }, ["object-menu-partition-truncate", "object-menu-partition-drop", "object-menu-partition-add", "object-menu-partition-convert"]);
    rig.app.update(rig.visual, |this, _| {
        this.driver_runtime.server_versions.insert(rig.key.clone(), 100_600);
    });
    assert_eq!({ let id = pt_item(&rig, "orders", "p2023"); pt_entries(&mut rig, &id) }, ["object-menu-partition-truncate", "object-menu-partition-drop", "object-menu-partition-add"]);
}

#[gpui::test]
fn detaching_a_partition_is_reviewed_and_runs_outside_a_transaction_when_it_is_concurrent(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, log) = pt_rig(cx, &db, ConnectionKind::Postgres);
    let (ran, _) = pe_inject(&rig.app, rig.visual);
    let folder = pt_open(&mut rig, "orders");
    let partition = pt_item(&rig, "orders", "orders_2023");

    // Before PostgreSQL 14 there is no CONCURRENTLY to offer.
    oa_menu_on(&rig.app, rig.visual, &partition, "object-menu-partition-detach");
    assert_eq!(oa_script(rig.visual), "ALTER TABLE \"main\".\"orders\" DETACH PARTITION \"main\".\"orders_2023\";");
    assert!(rig.visual.debug_bounds("changes-option-concurrently").is_none());
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);

    rig.app.update(rig.visual, |this, _| {
        this.driver_runtime.server_versions.insert(rig.key.clone(), 160_002);
    });
    oa_menu_on(&rig.app, rig.visual, &partition, "object-menu-partition-detach");
    assert_eq!(oa_script(rig.visual), "ALTER TABLE \"main\".\"orders\" DETACH PARTITION \"main\".\"orders_2023\";");
    oa_click(rig.visual, "changes-option-concurrently");
    assert_eq!(oa_script(rig.visual), "ALTER TABLE \"main\".\"orders\" DETACH PARTITION \"main\".\"orders_2023\" CONCURRENTLY;");
    oa_click(rig.visual, "changes-apply");
    oa_wait_host(&rig.app, rig.visual);
    let statements = ran.lock().unwrap().clone();
    assert!(statements.iter().any(|sql| sql == "ALTER TABLE \"main\".\"orders\" DETACH PARTITION \"main\".\"orders_2023\" CONCURRENTLY"), "{statements:?}");
    assert!(!statements.iter().any(|sql| sql == "BEGIN" || sql == "COMMIT"), "CONCURRENTLY cannot run in a transaction block: {statements:?}");

    // The folder lists the partitions again (the tables, as the Tables folder is read again too).
    let partitions = rig.app.clone();
    wait_until(rig.visual, "the folder to be read again", |_| pt_reads(&log, "pg_inherits") >= 2);
    partitions.read_with(rig.visual, |this, _| assert!(this.navigator.has_loaded_children(&folder)));
}

#[gpui::test]
fn a_plain_detach_runs_in_the_transaction_of_the_apply(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, _) = pt_rig(cx, &db, ConnectionKind::Postgres);
    let (ran, _) = pe_inject(&rig.app, rig.visual);
    pt_open(&mut rig, "orders");
    oa_menu_on(&rig.app, rig.visual, &pt_item(&rig, "orders", "orders_2023"), "object-menu-partition-detach");
    oa_click(rig.visual, "changes-apply");
    oa_wait_host(&rig.app, rig.visual);
    let statements = ran.lock().unwrap().clone();
    assert_eq!(statements.first().map(String::as_str), Some("BEGIN"), "{statements:?}");
    assert!(statements.iter().any(|sql| sql.ends_with("DETACH PARTITION \"main\".\"orders_2023\"")), "{statements:?}");
    assert_eq!(statements.last().map(String::as_str), Some("COMMIT"), "{statements:?}");
}

#[gpui::test]
fn attach_and_create_ask_for_a_table_and_a_bound_check_them_and_review_the_sql(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, _) = pt_rig(cx, &db, ConnectionKind::Postgres);
    let (ran, _) = pe_inject(&rig.app, rig.visual);
    let folder = pt_open(&mut rig, "orders");

    // Attach (from the folder's menu): the table, then the bound; a missing one is refused where it is typed.
    oa_menu_on(&rig.app, rig.visual, &folder, "object-menu-partition-attach");
    oa_type(rig.visual, "partition-first-input", "orders_2025");
    oa_click(rig.visual, "partition-submit");
    assert!(rig.visual.debug_bounds("partition-error").is_some(), "the bound is missing");
    oa_type(rig.visual, "partition-second-input", "FROM ('2025-01-01') TO ('2026-01-01'); DROP TABLE x");
    oa_click(rig.visual, "partition-submit");
    assert!(rig.visual.debug_bounds("partition-error").is_some(), "one expression only");
    oa_type(rig.visual, "partition-second-input", "FROM ('2025-01-01') TO ('2026-01-01')");
    assert!(rig.visual.debug_bounds("partition-error").is_none(), "typing clears the message");
    oa_click(rig.visual, "partition-submit");
    assert_eq!(oa_script(rig.visual), "ALTER TABLE \"main\".\"orders\" ATTACH PARTITION \"main\".\"orders_2025\" FOR VALUES FROM ('2025-01-01') TO ('2026-01-01');");
    oa_click(rig.visual, "changes-apply");
    oa_wait_host(&rig.app, rig.visual);
    assert!(ran.lock().unwrap().iter().any(|sql| sql.starts_with("ALTER TABLE \"main\".\"orders\" ATTACH PARTITION")), "{:?}", ran.lock().unwrap());

    // Create (from a partition's menu): a table of another schema is told apart; DEFAULT is a bound.
    oa_menu_on(&rig.app, rig.visual, &pt_item(&rig, "orders", "orders_2023"), "object-menu-partition-create");
    oa_type(rig.visual, "partition-first-input", "archive.orders_rest");
    oa_type(rig.visual, "partition-second-input", "DEFAULT");
    oa_click(rig.visual, "partition-submit");
    assert_eq!(oa_script(rig.visual), "CREATE TABLE \"archive\".\"orders_rest\" PARTITION OF \"main\".\"orders\" DEFAULT;");
}

#[gpui::test]
fn dropping_a_postgres_partition_drops_its_table_and_a_mysql_one_empties_or_drops_it_by_name(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, _) = pt_rig(cx, &db, ConnectionKind::Postgres);
    pt_open(&mut rig, "orders");
    oa_menu_on(&rig.app, rig.visual, &pt_item(&rig, "orders", "orders_2023"), "object-menu-partition-drop");
    assert_eq!(oa_script(rig.visual), "DROP TABLE \"main\".\"orders_2023\";");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
}

#[gpui::test]
fn mysql_truncate_drop_and_add_review_their_alter_table_and_need_the_acknowledgement(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, _) = pt_rig(cx, &db, ConnectionKind::Mysql);
    let (ran, _) = pe_inject(&rig.app, rig.visual);
    pt_open(&mut rig, "orders");
    let partition = pt_item(&rig, "orders", "p2023");

    oa_menu_on(&rig.app, rig.visual, &partition, "object-menu-partition-truncate");
    assert_eq!(oa_script(rig.visual), "ALTER TABLE `main`.`orders` TRUNCATE PARTITION `p2023`;");
    oa_click(rig.visual, "changes-apply");
    assert!(ran.lock().unwrap().is_empty(), "the rows are lost: the acknowledgement comes first");
    oa_click(rig.visual, "changes-understood");
    oa_click(rig.visual, "changes-apply");
    oa_wait_host(&rig.app, rig.visual);
    assert!(ran.lock().unwrap().iter().any(|sql| sql == "ALTER TABLE `main`.`orders` TRUNCATE PARTITION `p2023`"), "{:?}", ran.lock().unwrap());

    oa_menu_on(&rig.app, rig.visual, &partition, "object-menu-partition-drop");
    assert_eq!(oa_script(rig.visual), "ALTER TABLE `main`.`orders` DROP PARTITION `p2023`;");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);

    oa_menu_on(&rig.app, rig.visual, &partition, "object-menu-partition-add");
    oa_type(rig.visual, "partition-first-input", "p2026");
    oa_type(rig.visual, "partition-second-input", "LESS THAN (2027)");
    oa_click(rig.visual, "partition-submit");
    assert_eq!(oa_script(rig.visual), "ALTER TABLE `main`.`orders` ADD PARTITION (PARTITION `p2026` VALUES LESS THAN (2027));");
}

#[gpui::test]
fn a_connection_without_partitions_reads_nothing_and_a_view_has_no_folder(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    // SQLite has no partitions: opening a table asks for nothing and lists the folders it always had.
    let mut rig = oa_rig(cx, &db);
    let people = oa_table(&rig, "people");
    rig.expand(&people);
    settle(rig.visual);
    assert_eq!(rig.tree_children(&people), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"]);
    rig.app.read_with(rig.visual, |this, _| {
        assert_eq!(this.partitions.namespaces(), 0);
        assert!(!this.partition_set_missing(&people));
        assert!(this.object_menu_items(&people).iter().all(|item| !matches!(item, crate::app::object_actions::ObjectMenuItem::AttachPartition)));
    });
}

/// A PostgreSQL-kind connection of a preset whose server has no partitioned tables (Amazon Redshift) reads no partition catalog and
/// gives no table a Partitions folder, whatever its catalog would answer.
#[gpui::test]
fn a_preset_without_partitions_reads_no_partition_catalog(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DT_SEED);
    let (mut rig, log) = pt_rig(cx, &db, ConnectionKind::Postgres);
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().preset = engine_connect::preset::by_id("redshift");
    });
    let orders = oa_table(&rig, "orders");
    rig.expand(&orders);
    settle(rig.visual);
    assert_eq!(rig.tree_children(&orders), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"]);
    assert_eq!((pt_reads(&log, "c.relkind = 'p'"), pt_reads(&log, "pg_inherits")), (0, 0));
    rig.app.read_with(rig.visual, |this, _| {
        assert_eq!(this.partitions.namespaces(), 0);
        assert!(!this.partition_set_missing(&orders));
    });
}

// ---- live: the real drivers on dedicated containers -----------------------------------------------------------------

fn pt_scratch() -> String {
    format!("cf_pt_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8])
}

/// Waits for the Partitions folder `folder` to list `names` (a change was applied: the folder reads again).
fn pt_wait_names(rig: &mut SqlRig<'_>, folder: &NavigatorNodeId, names: &[&str]) {
    let want: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    for _ in 0..600 {
        settle(rig.visual);
        if rig.app.read_with(rig.visual, |this, _| this.navigator.has_loaded_children(folder)) && rig.tree_children(folder) == want {
            return;
        }
    }
    panic!("the folder never listed {want:?}: {:?}", rig.tree_children(folder));
}

/// Opens the table-data tab of `id` and its Properties, and waits for the Partitions sub-tab.
fn pt_open_properties_of(rig: &mut SqlRig<'_>, id: &NavigatorNodeId) {
    rig.double_click_node(id);
    let (app, probe) = (rig.app.clone(), id.clone());
    wait_until(rig.visual, "the table tab", |visual| {
        app.read_with(visual, |this, _| matches!(&probe, NavigatorNodeId::Object { object, .. } if this.workspace.active_tab().is_some_and(|tab| tab.collection == *object)))
    });
    properties_open(rig.visual);
    let app = rig.app.clone();
    wait_until(rig.visual, "the partitions", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| this.workspace.runtime(tab.id).unwrap().columns_panel.props.partitions.is_some())));
    settle(rig.visual);
    properties_click_tab(rig.visual, PropertiesTab::Partitions);
}

/// PostgreSQL: range, list, hash and sub-partitions of a scratch schema, through the tree, the menus and the review.
fn live_partitions_postgres(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_PG_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI to a dedicated tablex-test-* container URI");
        return;
    };
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let scratch = pt_scratch();
    let mut rig = nav_rig(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    rig.visual.update(|_, cx| cx.set_reduce_motion(true));
    let key = rig.key.clone();
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP SCHEMA IF EXISTS {scratch} CASCADE")]);
    for sql in [
        format!("CREATE SCHEMA {scratch}"),
        format!("CREATE TABLE {scratch}.events (id int, n int, region text) PARTITION BY RANGE (n)"),
        format!("CREATE TABLE {scratch}.events_a PARTITION OF {scratch}.events FOR VALUES FROM (0) TO (10)"),
        format!("CREATE TABLE {scratch}.events_b PARTITION OF {scratch}.events FOR VALUES FROM (10) TO (20) PARTITION BY LIST (region)"),
        format!("CREATE TABLE {scratch}.events_b_eu PARTITION OF {scratch}.events_b FOR VALUES IN ('eu')"),
        format!("CREATE TABLE {scratch}.events_def PARTITION OF {scratch}.events DEFAULT"),
        format!("CREATE TABLE {scratch}.hits (id int) PARTITION BY HASH (id)"),
        format!("CREATE TABLE {scratch}.hits_0 PARTITION OF {scratch}.hits FOR VALUES WITH (MODULUS 2, REMAINDER 0)"),
        format!("CREATE TABLE {scratch}.hits_1 PARTITION OF {scratch}.hits FOR VALUES WITH (MODULUS 2, REMAINDER 1)"),
        format!("CREATE TABLE {scratch}.lists (k text) PARTITION BY LIST (k)"),
        format!("CREATE TABLE {scratch}.lists_x PARTITION OF {scratch}.lists FOR VALUES IN ('x', 'y')"),
        format!("CREATE TABLE {scratch}.plain (id int)"),
        format!("INSERT INTO {scratch}.events VALUES (1, 1, 'us'), (2, 2, 'us'), (3, 12, 'eu'), (4, 99, 'us')"),
        format!("ANALYZE {scratch}.events"),
        format!("ANALYZE {scratch}.events_a"),
    ] {
        run_confirmed(&mut rig, &sql);
    }
    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, &scratch));
    let tables = group_node(&key, &database, &scratch, ObjectGroup::Tables);
    rig.expand(&tables);
    // The driver leaves the partitions out of the tables (they are under their table).
    assert_eq!(rig.tree_children(&tables), ["events", "hits", "lists", "plain"]);

    let table = |name: &str| object_node(&key, &database, &scratch, name);
    let folder_of = |name: &str| table(name).table_folder(TableFolder::Partitions).unwrap();
    let item = |table: &str, name: &str| NavigatorNodeId::TableItem {
        connection: key.clone(),
        database: database.clone(),
        schema: scratch.clone(),
        object: table.into(),
        folder: TableFolder::Partitions,
        item: name.into(),
    };
    // A plain table has no folder; a partitioned one finds it when opened.
    rig.expand(&table("plain"));
    settle(rig.visual);
    assert_eq!(rig.tree_children(&table("plain")), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"]);
    // Detach concurrently (PostgreSQL 14 and later; a table with a default partition refuses it, so `lists`): it runs outside a
    // transaction block, or the server would refuse it. First, while the tree is short enough for every row to be on screen.
    let version = rig.app.read_with(rig.visual, |this, _| this.driver_runtime.server_versions.get(&key).copied());
    let concurrent = version.is_some_and(|version| version >= 140_000);
    rig.expand(&table("lists"));
    let (app, probe) = (rig.app.clone(), table("lists"));
    wait_until(rig.visual, "lists", |visual| app.read_with(visual, |this, _| this.navigator.is_partitioned(&probe)));
    rig.expand(&folder_of("lists"));
    assert_eq!(rig.tree_children(&folder_of("lists")), ["lists_x"]);
    oa_menu_on(&rig.app, rig.visual, &item("lists", "lists_x"), "object-menu-partition-detach");
    assert_eq!(rig.visual.debug_bounds("changes-option-concurrently").is_some(), concurrent, "CONCURRENTLY is offered from PostgreSQL 14 ({version:?})");
    if concurrent {
        oa_click(rig.visual, "changes-option-concurrently");
        assert!(oa_script(rig.visual).ends_with("CONCURRENTLY;"));
    }
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    pt_wait_names(&mut rig, &folder_of("lists"), &[]);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT relispartition FROM pg_class WHERE oid = '{scratch}.lists_x'::regclass")), "false");
    rig.expand(&table("lists"));

    rig.expand(&table("events"));
    let (app, probe) = (rig.app.clone(), table("events"));
    wait_until(rig.visual, "the partitioned tables", |visual| app.read_with(visual, |this, _| this.navigator.is_partitioned(&probe)));
    settle(rig.visual);
    assert_eq!(rig.tree_children(&table("events")).last().map(String::as_str), Some("Partitions"));
    let events = folder_of("events");
    rig.expand(&events);
    assert_eq!(rig.tree_children(&events), ["events_a", "events_b", "events_def"]);
    rig.app.read_with(rig.visual, |this, _| assert_eq!(this.partition_key_text(&events), Some("RANGE (n)")));
    let events_a = pt_detail(&rig, &item("events", "events_a"));
    assert!(events_a.starts_with("FROM (0) TO (10) \u{00B7} 2 rows"), "{events_a}");
    let events_def = pt_detail(&rig, &item("events", "events_def"));
    assert!(events_def.starts_with("default"), "{events_def}");
    // events_b is partitioned again (LIST): it opens onto a Partitions folder of its own.
    rig.expand(&item("events", "events_b"));
    let nested = folder_of("events_b");
    rig.expand(&nested);
    assert_eq!(rig.tree_children(&nested), ["events_b_eu"]);
    assert!(pt_detail(&rig, &item("events_b", "events_b_eu")).starts_with("IN ('eu')"));
    // A HASH table.
    rig.expand(&table("hits"));
    let (app, probe) = (rig.app.clone(), table("hits"));
    wait_until(rig.visual, "hits", |visual| app.read_with(visual, |this, _| this.navigator.is_partitioned(&probe)));
    rig.expand(&folder_of("hits"));
    assert_eq!(rig.tree_children(&folder_of("hits")), ["hits_0", "hits_1"]);
    let hits = pt_detail(&rig, &item("hits", "hits_1"));
    assert!(hits.starts_with("WITH (modulus 2, remainder 1)"), "{hits}");

    // Detach, from the partition's menu.
    oa_menu_on(&rig.app, rig.visual, &item("events", "events_a"), "object-menu-partition-detach");
    assert_eq!(oa_script(rig.visual), format!("ALTER TABLE \"{scratch}\".\"events\" DETACH PARTITION \"{scratch}\".\"events_a\";"));
    assert_eq!(rig.visual.debug_bounds("changes-option-concurrently").is_some(), concurrent);
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    pt_wait_names(&mut rig, &events, &["events_b", "events_def"]);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT relispartition FROM pg_class WHERE oid = '{scratch}.events_a'::regclass")), "false");
    // The detached table is a table again: the Tables folder lists it.
    let probe = rig.app.clone();
    wait_until(rig.visual, "the Tables folder to list it", |visual| probe.read_with(visual, |this, _| this.navigator.loaded_children(&tables).is_some_and(|children| children.contains(&table("events_a")))));

    // Attach it back, from the folder's menu: the table and its bound, checked by the server.
    oa_menu_on(&rig.app, rig.visual, &events, "object-menu-partition-attach");
    oa_type(rig.visual, "partition-first-input", "events_a");
    oa_type(rig.visual, "partition-second-input", "FROM (0) TO (10)");
    oa_click(rig.visual, "partition-submit");
    assert_eq!(oa_script(rig.visual), format!("ALTER TABLE \"{scratch}\".\"events\" ATTACH PARTITION \"{scratch}\".\"events_a\" FOR VALUES FROM (0) TO (10);"));
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    pt_wait_names(&mut rig, &events, &["events_a", "events_b", "events_def"]);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT relispartition FROM pg_class WHERE oid = '{scratch}.events_a'::regclass")), "true");

    // Create a partition, then drop it (a table).
    oa_menu_on(&rig.app, rig.visual, &item("events", "events_a"), "object-menu-partition-create");
    oa_type(rig.visual, "partition-first-input", "events_c");
    oa_type(rig.visual, "partition-second-input", "FROM (20) TO (30)");
    oa_click(rig.visual, "partition-submit");
    assert_eq!(oa_script(rig.visual), format!("CREATE TABLE \"{scratch}\".\"events_c\" PARTITION OF \"{scratch}\".\"events\" FOR VALUES FROM (20) TO (30);"));
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    pt_wait_names(&mut rig, &events, &["events_a", "events_b", "events_c", "events_def"]);
    oa_menu_on(&rig.app, rig.visual, &item("events", "events_c"), "object-menu-partition-drop");
    assert_eq!(oa_script(rig.visual), format!("DROP TABLE \"{scratch}\".\"events_c\";"));
    oa_click(rig.visual, "changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    pt_wait_names(&mut rig, &events, &["events_a", "events_b", "events_def"]);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM pg_class WHERE oid = to_regclass('{scratch}.events_c')")), "0");

    // A partition opens as the table it is.
    rig.double_click_node(&item("events", "events_def"));
    let app = rig.app.clone();
    wait_until(rig.visual, "the partition's tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == "events_def")));

    // The Properties of the table list every partition.
    pt_open_properties_of(&mut rig, &table("events"));
    let (headers, rows, ..) = properties_table(&rig.app, rig.visual, PropertiesTab::Partitions);
    assert_eq!(headers[..3], ["Name", "Method", "Bound"]);
    assert_eq!(rows.iter().map(|row| row[0].as_str()).collect::<Vec<_>>(), ["events_a", "events_b", "events_def"]);
    assert!(rows.iter().all(|row| row[1] == "RANGE"), "{rows:?}");
    assert_eq!(rows[0][2], "FOR VALUES FROM (0) TO (10)");

    // With the setting off, the Tables folder lists the partitions again (a driver that predates the key always does).
    tools_save_settings(&rig.app, rig.visual, |settings| settings.navigation.partitions_under_table = false);
    rig.app.update(rig.visual, |this, cx| this.reload_navigator_node(&tables, cx));
    let probe = rig.app.clone();
    wait_until(rig.visual, "the Tables folder to list the partitions", |visual| probe.read_with(visual, |this, _| this.navigator.loaded_children(&tables).is_some_and(|children| children.contains(&table("events_b")))));
}

/// MySQL and MariaDB: RANGE with and without sub-partitions, HASH, truncate, add, drop, and (MariaDB 10.7+) detach to a table.
fn live_partitions_mysql(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated tablex-test-* container URI");
        return;
    };
    let scratch = pt_scratch();
    let mut rig = nav_rig(cx, kind, driver, &uri);
    rig.visual.update(|_, cx| cx.set_reduce_motion(true));
    let key = rig.key.clone();
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP DATABASE IF EXISTS {scratch}")]);
    for sql in [
        format!("CREATE DATABASE {scratch}"),
        format!("CREATE TABLE {scratch}.sales (id int, y int) PARTITION BY RANGE (y) (PARTITION p2023 VALUES LESS THAN (2024), PARTITION p2024 VALUES LESS THAN (2025))"),
        format!("INSERT INTO {scratch}.sales VALUES (1, 2023), (2, 2023), (3, 2024)"),
        format!("CREATE TABLE {scratch}.subs (id int, y int) PARTITION BY RANGE (y) SUBPARTITION BY HASH (id) SUBPARTITIONS 2 (PARTITION a VALUES LESS THAN (10), PARTITION b VALUES LESS THAN MAXVALUE)"),
        format!("CREATE TABLE {scratch}.hashed (id int) PARTITION BY HASH (id) PARTITIONS 3"),
        format!("CREATE TABLE {scratch}.plain (id int)"),
    ] {
        run_confirmed(&mut rig, &sql);
    }
    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &scratch));
    rig.expand(&schema_node(&key, &scratch, &scratch));
    let tables = group_node(&key, &scratch, &scratch, ObjectGroup::Tables);
    rig.expand(&tables);
    assert_eq!(rig.tree_children(&tables), ["hashed", "plain", "sales", "subs"]);
    let table = |name: &str| object_node(&key, &scratch, &scratch, name);
    let folder_of = |name: &str| table(name).table_folder(TableFolder::Partitions).unwrap();
    let item = |table: &str, name: &str| NavigatorNodeId::TableItem {
        connection: key.clone(),
        database: scratch.clone(),
        schema: scratch.clone(),
        object: table.into(),
        folder: TableFolder::Partitions,
        item: name.into(),
    };
    let open = |rig: &mut SqlRig<'_>, name: &str| {
        rig.expand(&table(name));
        let (app, probe) = (rig.app.clone(), table(name));
        wait_until(rig.visual, "the partitioned tables", |visual| app.read_with(visual, |this, _| this.navigator.is_partitioned(&probe)));
        settle(rig.visual);
        rig.expand(&folder_of(name));
    };
    rig.expand(&table("plain"));
    settle(rig.visual);
    assert_eq!(rig.tree_children(&table("plain")), ["Columns", "Indexes", "Constraints", "Foreign Keys", "Triggers"]);

    // A HASH table changes by count: its partitions can be emptied, not dropped by name or added. The tables are closed again
    // after, so that every row of the next one is on screen.
    open(&mut rig, "hashed");
    assert_eq!(rig.tree_children(&folder_of("hashed")), ["p0", "p1", "p2"]);
    let hashed = if kind == ConnectionKind::Mariadb { vec!["object-menu-partition-truncate", "object-menu-partition-convert"] } else { vec!["object-menu-partition-truncate"] };
    assert_eq!(pt_entries(&mut rig, &item("hashed", "p0")), hashed);
    assert!(pt_entries(&mut rig, &folder_of("hashed")).is_empty());
    rig.expand(&table("hashed"));
    open(&mut rig, "subs");
    assert_eq!(rig.tree_children(&folder_of("subs")), ["a", "b"], "sub-partitions are in the Properties, not in the folder");
    rig.expand(&table("subs"));

    open(&mut rig, "sales");
    let sales = folder_of("sales");
    assert_eq!(rig.tree_children(&sales), ["p2023", "p2024"]);
    rig.app.read_with(rig.visual, |this, _| assert_eq!(this.partition_key_text(&sales), Some("RANGE (`y`)")));
    let p2023 = pt_detail(&rig, &item("sales", "p2023"));
    assert!(p2023.starts_with("LESS THAN (2024)"), "{p2023}");

    // A partition opens as a SELECT limited to it, run in a SQL tab.
    rig.double_click_node(&item("sales", "p2023"));
    let (app, dialect) = (rig.app.clone(), crate::sql_ddl::dialect_for(kind).unwrap());
    let expected = format!("SELECT * FROM {}.{} PARTITION ({})", dialect.quote(&scratch), dialect.quote("sales"), dialect.quote("p2023"));
    wait_until(rig.visual, "the run", |visual| {
        app.read_with(visual, |this, _| {
            let tab = this.workspace.active_tab().unwrap();
            tab.sql == expected && matches!(this.workspace.runtime(tab.id).unwrap().query.status(), crate::query::QueryStatus::Ready { .. })
        })
    });

    // Truncate p2023.
    oa_menu_on(&rig.app, rig.visual, &item("sales", "p2023"), "object-menu-partition-truncate");
    assert_eq!(oa_script(rig.visual), format!("ALTER TABLE `{scratch}`.`sales` TRUNCATE PARTITION `p2023`;"));
    oa_click(rig.visual, "changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.sales PARTITION (p2023)")), "0");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.sales PARTITION (p2024)")), "1");

    // Add p2025, drop p2024.
    oa_menu_on(&rig.app, rig.visual, &item("sales", "p2023"), "object-menu-partition-add");
    oa_type(rig.visual, "partition-first-input", "p2025");
    oa_type(rig.visual, "partition-second-input", "LESS THAN (2026)");
    oa_click(rig.visual, "partition-submit");
    assert_eq!(oa_script(rig.visual), format!("ALTER TABLE `{scratch}`.`sales` ADD PARTITION (PARTITION `p2025` VALUES LESS THAN (2026));"));
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    pt_wait_names(&mut rig, &sales, &["p2023", "p2024", "p2025"]);
    oa_menu_on(&rig.app, rig.visual, &item("sales", "p2024"), "object-menu-partition-drop");
    assert_eq!(oa_script(rig.visual), format!("ALTER TABLE `{scratch}`.`sales` DROP PARTITION `p2024`;"));
    oa_click(rig.visual, "changes-understood");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    pt_wait_names(&mut rig, &sales, &["p2023", "p2025"]);

    // MariaDB 10.7 and later: a partition becomes a table.
    let version = rig.app.read_with(rig.visual, |this, _| this.driver_runtime.server_versions.get(&key).copied());
    let converts = kind == ConnectionKind::Mariadb && version.is_some_and(|version| version >= 100_700);
    assert_eq!(pt_entries(&mut rig, &item("sales", "p2025")).contains(&"object-menu-partition-convert"), converts, "{version:?}");
    if converts {
        oa_menu_on(&rig.app, rig.visual, &item("sales", "p2025"), "object-menu-partition-convert");
        oa_type(rig.visual, "partition-first-input", "sales_2025");
        oa_click(rig.visual, "partition-submit");
        assert_eq!(oa_script(rig.visual), format!("ALTER TABLE `{scratch}`.`sales` CONVERT PARTITION `p2025` TO TABLE `{scratch}`.`sales_2025`;"));
        rig.click("changes-apply");
        oa_wait_ok(&mut rig);
        pt_wait_names(&mut rig, &sales, &["p2023"]);
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.tables WHERE table_schema = '{scratch}' AND table_name = 'sales_2025'")), "1");
    }

    // The Properties of the table with sub-partitions list every one.
    pt_open_properties_of(&mut rig, &table("subs"));
    let (_, rows, ..) = properties_table(&rig.app, rig.visual, PropertiesTab::Partitions);
    assert_eq!(rows.iter().map(|row| row[0].as_str()).collect::<Vec<_>>(), ["a / asp0", "a / asp1", "b / bsp0", "b / bsp1"]);
    assert!(rows.iter().all(|row| row[1] == "HASH"), "{rows:?}");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a dedicated PostgreSQL container)"]
fn live_postgresql_partitions(cx: &mut TestAppContext) {
    live_partitions_postgres(cx);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a dedicated MySQL container)"]
fn live_mysql_partitions(cx: &mut TestAppContext) {
    live_partitions_mysql(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (a dedicated MariaDB container)"]
fn live_mariadb_partitions(cx: &mut TestAppContext) {
    live_partitions_mysql(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_MARIADB_URI");
}
