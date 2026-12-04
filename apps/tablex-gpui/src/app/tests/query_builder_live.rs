// Build Query on live servers (ignored: PostgreSQL and MySQL containers of their own). A three-table join with aggregates is built on the
// canvas with real clicks, run with the Run button, and its rows are compared with the same query written by hand on the same server.
// Included in `query_builder_ui` (it uses its helpers).

/// The rows of the grid of tab `tab`, one line per row, the cells joined by `|`.
fn qb_grid_text(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab: u64) -> String {
    app.read_with(visual, |this, _| {
        let grid = &this.workspace.runtime(tab).unwrap().grid;
        (0..grid.row_count())
            .map(|row| (0..grid.column_count()).map(|column| grid.cell_text(crate::grid::CellPosition { row, column }).map(|text| text.to_string()).unwrap_or_default()).collect::<Vec<_>>().join("|"))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// Waits until the run of `tab` is over.
fn qb_wait_run(rig: &mut SqlRig<'_>, tab: u64) {
    let app = rig.app.clone();
    wait_until(rig.visual, "the run to end", |visual| app.read_with(visual, |this, _| !matches!(this.workspace.runtime(tab).unwrap().query.status(), crate::query::QueryStatus::Running { .. })));
    settle(rig.visual);
}

fn qb_live(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a container URI");
        return;
    };
    let postgres = kind == ConnectionKind::Postgres;
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let schema = if postgres { "public".to_owned() } else { database.clone() };
    let suffix = uuid::Uuid::new_v4().to_simple().to_string()[..8].to_owned();
    let (cust, ord, item) = (format!("qb_cust_{suffix}"), format!("qb_ord_{suffix}"), format!("qb_item_{suffix}"));
    let mut rig = nav_rig(cx, kind, driver, &uri);
    let key = rig.key.clone();
    let q = |name: &str| if postgres { format!("public.{name}") } else { format!("{database}.{name}") };
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP TABLE IF EXISTS {}", q(&item)), format!("DROP TABLE IF EXISTS {}", q(&ord)), format!("DROP TABLE IF EXISTS {}", q(&cust))]);
    run_confirmed(&mut rig, &format!("CREATE TABLE {} (id int PRIMARY KEY, name varchar(40) NOT NULL, city varchar(40))", q(&cust)));
    run_confirmed(&mut rig, &format!("INSERT INTO {} VALUES (1,'ann','x'),(2,'bob','y'),(3,'cy','x')", q(&cust)));
    run_confirmed(&mut rig, &format!("CREATE TABLE {} (id int PRIMARY KEY, customer_id int, total int NOT NULL, FOREIGN KEY (customer_id) REFERENCES {}(id))", q(&ord), q(&cust)));
    run_confirmed(&mut rig, &format!("INSERT INTO {} VALUES (1,1,10),(2,1,20),(3,2,5),(4,NULL,99)", q(&ord)));
    run_confirmed(&mut rig, &format!("CREATE TABLE {} (id int PRIMARY KEY, order_id int NOT NULL, qty int NOT NULL, FOREIGN KEY (order_id) REFERENCES {}(id))", q(&item), q(&ord)));
    run_confirmed(&mut rig, &format!("INSERT INTO {} VALUES (1,1,2),(2,1,3),(3,2,1),(4,3,7),(5,4,4)", q(&item)));

    // Build Query on the orders table, then the other two tables read from the live catalog.
    let namespace = crate::app::data_transfer::Namespace { connection: key.clone(), database: database.clone(), schema: schema.clone() };
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| this.open_query_builder(namespace, Some(ord.clone()), window, cx)));
    settle(rig.visual);
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    let view = qb_view(&rig.app, rig.visual);
    qb_wait_boxes(&mut rig, 1);
    let table = |name: &str| crate::app::results::diagram::model::TableRef { database: database.clone(), schema: Some(schema.clone()), table: name.into() };
    for (at, name) in [&cust, &item].into_iter().enumerate() {
        view.update(rig.visual, |view, cx| view.add_table_for_test(table(name), cx));
        qb_wait_boxes(&mut rig, 2 + at);
    }
    assert_eq!(view.read_with(rig.visual, |view, _| view.builder().joins.iter().map(|join| (join.a, join.b)).collect::<Vec<_>>()), [(0, 1), (2, 0)], "the foreign keys of the live catalog join the boxes");

    // name, SUM(total), COUNT(DISTINCT qty), ordered by name.
    qb_tick(&mut rig, 1, "name");
    qb_tick(&mut rig, 0, "total");
    qb_tick(&mut rig, 2, "qty");
    qb_choose(&mut rig, "qb-agg-1".into(), 3);
    qb_choose(&mut rig, "qb-agg-2".into(), 2);
    qb_choose(&mut rig, "qb-sort-0".into(), 1);
    let generated = qb_sql(&mut rig);
    rig.click("qb-run");
    qb_wait_run(&mut rig, tab);
    let by_hand = |rig: &mut SqlRig<'_>, join: &str, tail: &str| {
        let sql = format!(
            "SELECT c.name, SUM(o.total), COUNT(DISTINCT i.qty) FROM {} o {join} JOIN {} c ON o.customer_id = c.id INNER JOIN {} i ON o.id = i.order_id GROUP BY c.name ORDER BY c.name ASC{tail}",
            q(&ord),
            q(&cust),
            q(&item)
        );
        run_confirmed(rig, &sql);
        qb_grid_text(&rig.app, rig.visual, rig.tab)
    };
    let built = qb_grid_text(&rig.app, rig.visual, tab);
    assert!(!built.is_empty(), "the run gave rows: {generated}");
    assert_eq!(built, by_hand(&mut rig, "INNER", ""), "inner join: {generated}");
    assert_eq!(built.lines().count(), 2);

    // The same with the join of customers LEFT: the order without a customer is a group of its own.
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(tab, cx));
    settle(rig.visual);
    qb_click(rig.visual, "qb-join-0".into());
    rig.click("qb-join-kind");
    let left = rig.visual.debug_bounds("qb-join-kind-left").expect("the kind menu is open");
    rig.visual.simulate_click(left.center(), Default::default());
    settle(rig.visual);
    let generated = qb_sql(&mut rig);
    assert!(generated.contains("LEFT JOIN"), "{generated}");
    rig.click("qb-run");
    qb_wait_run(&mut rig, tab);
    let built = qb_grid_text(&rig.app, rig.visual, tab);
    assert_eq!(built, by_hand(&mut rig, "LEFT", ""), "left join: {generated}");
    assert_eq!(built.lines().count(), 3);

    // LIMIT: the switch and the number.
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(tab, cx));
    settle(rig.visual);
    rig.click("qb-limit-switch");
    qb_type(&mut rig, "qb-limit".into(), "1");
    let generated = qb_sql(&mut rig);
    assert!(generated.ends_with("\nLIMIT 1"), "{generated}");
    rig.click("qb-run");
    qb_wait_run(&mut rig, tab);
    let built = qb_grid_text(&rig.app, rig.visual, tab);
    assert_eq!(built, by_hand(&mut rig, "LEFT", " LIMIT 1"), "limit: {generated}");
    assert_eq!(built.lines().count(), 1);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL container of its own)"]
fn live_postgres_query_builder(cx: &mut TestAppContext) {
    qb_live(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL container of its own)"]
fn live_mysql_query_builder(cx: &mut TestAppContext) {
    qb_live(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI");
}
