// Scrolling to the end of the rows loads the next page below them (`results/more_rows.rs`): SQLite here on every run, and the
// same steps on the servers whose address is given (`TABLEX_TEST_PG_URI`, `TABLEX_TEST_MSSQL_URI`, `TABLEX_TEST_ORACLE_URI`,
// `TABLEX_TEST_MONGO_URI`, `TABLEX_TEST_REDIS_URI`), `#[ignore]`d: `-E 'test(live_more_rows)'`.

impl SqlRig<'_> {
    /// The mouse wheel turned over the grid, `down` pixels: beside the columns when they are narrow, which scrolls the rows too.
    fn wheel(&mut self, down: f32) {
        settle(self.visual);
        let bounds = self.visual.debug_bounds("grid-scroll-area").expect("the rows are shown");
        self.visual.simulate_event(gpui::ScrollEvent {
            position: gpui::point(bounds.center().x, bounds.bottom() - gpui::px(60.0)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-down))),
            ..Default::default()
        });
        settle(self.visual);
    }

    fn wait_rows(&mut self, rows: usize) {
        let (app, tab) = (self.app.clone(), self.tab);
        let mut last = String::new();
        wait_until(self.visual, "the rows", |visual| {
            app.read_with(visual, |this, _| {
                let runtime = this.workspace.runtime(tab).unwrap();
                last = format!("{} {:?}", runtime.grid.row_count(), runtime.query.status());
                assert!(!matches!(runtime.query.status(), crate::query::QueryStatus::Failed(_)), "{last}");
                runtime.grid.row_count() == rows && matches!(runtime.query.status(), crate::query::QueryStatus::Ready { .. })
            })
        });
        settle(self.visual);
    }

    fn scrolled(&self) -> f32 {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| f32::from(this.view(tab).grid_scroll.0.borrow().base_handle.offset().y))
    }

    /// The first column's texts, row by row.
    fn all_first_cells(&self) -> Vec<String> {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| {
            let grid = &this.workspace.runtime(tab).unwrap().grid;
            (0..grid.row_count()).map(|row| grid.cell_text(crate::grid::CellPosition { row, column: 0 }).unwrap_or_default().to_string()).collect()
        })
    }

    fn select_row_cell(&mut self, row: usize) {
        let tab = self.tab;
        self.app.update(self.visual, |this, _| this.view(tab).grid_ui.selection.borrow_mut().select(crate::grid::CellPosition { row, column: 0 }));
    }

    fn selected(&self) -> Option<usize> {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| this.view(tab).grid_ui.selection.borrow().range.map(|range| range.end.row))
    }

    /// The steps every kind takes over a shown result of 250 rows, 100 a page: scroll to the end twice, then read it again.
    fn scroll_through_250_rows(&mut self) {
        self.wait_rows(100);
        let first = self.all_first_cells();
        self.select_row_cell(3);
        self.wheel(100_000.0);
        self.wait_rows(200);
        assert_eq!(self.paging(), (0, true));
        assert_eq!(self.all_first_cells()[..100], first[..], "the rows before stay");
        assert_eq!(self.selected(), Some(3), "and so does the selection");
        let at = self.scrolled();
        assert!(at < 0.0);
        settle(self.visual);
        assert_eq!((self.rows(), self.scrolled()), (200, at), "nothing more loads without scrolling on");
        self.wheel(100_000.0);
        self.wait_rows(250);
        assert_eq!(self.paging(), (0, false));
        let all = self.all_first_cells();
        assert_eq!(all.iter().collect::<std::collections::HashSet<_>>().len(), 250, "every row once");
        self.wheel(100_000.0);
        assert_eq!(self.rows(), 250);
        // Refresh reads all of them again.
        let tab = self.tab;
        self.app.update(self.visual, |this, cx| this.rerun_shown_result(tab, false, cx));
        self.wait_not_running("the refresh");
        self.wait_rows(250);
        assert_eq!((self.paging(), self.all_first_cells()), ((0, false), all));
    }
}

const NUMBERS: &str = "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM n WHERE id < 250) SELECT id FROM n";

#[gpui::test]
fn scrolling_to_the_end_loads_the_next_rows_below(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.set_page_size(100);
    rig.run(NUMBERS);
    rig.scroll_through_250_rows();
    assert_eq!(rig.all_first_cells()[..3], ["1", "2", "3"]);
    assert_eq!(rig.all_first_cells()[249], "250");
}

#[gpui::test]
fn the_pager_goes_on_after_the_rows_scrolling_loaded(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.set_page_size(60);
    rig.run(NUMBERS);
    rig.wait_rows(60);
    rig.wheel(100_000.0);
    rig.wait_rows(120);
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| this.page_tab_query(tab, true, cx));
    rig.wait_rows(60);
    assert_eq!((rig.all_first_cells()[0].as_str(), rig.paging()), ("121", (2, true)), "the page after the loaded rows");
    assert_eq!(rig.scrolled(), 0.0);
    rig.app.update(rig.visual, |this, cx| this.page_tab_query(tab, false, cx));
    rig.wait_status("the page before", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
    assert_eq!((rig.all_first_cells()[0].as_str(), rig.paging()), ("61", (1, true)));
}

#[gpui::test]
fn rows_that_all_fit_ask_for_more_when_the_wheel_turns_down(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.set_page_size(2);
    rig.run("SELECT id FROM items ORDER BY id");
    rig.wait_rows(2);
    settle(rig.visual);
    assert_eq!(rig.rows(), 2, "showing a page loads nothing");
    rig.wheel(-40.0);
    assert_eq!(rig.rows(), 2, "nor does scrolling up");
    rig.wheel(40.0);
    rig.wait_rows(4);
    rig.wheel(40.0);
    rig.wait_rows(5);
}

#[gpui::test]
fn the_setting_off_and_a_sorted_page_load_nothing(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.set_page_size(100);
    rig.run(NUMBERS);
    rig.wait_rows(100);
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, _| std::sync::Arc::make_mut(&mut this.settings).results.load_on_scroll = false);
    rig.wheel(100_000.0);
    settle(rig.visual);
    assert_eq!(rig.rows(), 100);
    rig.app.update(rig.visual, |this, _| {
        std::sync::Arc::make_mut(&mut this.settings).results.load_on_scroll = true;
        this.workspace.runtime_mut(tab).unwrap().grid.sort_page(0, crate::grid::SortKind::Number, true).unwrap();
    });
    rig.wheel(-100_000.0);
    rig.wheel(100_000.0);
    settle(rig.visual);
    assert_eq!(rig.rows(), 100, "the order covers the rows it was made with");
}

#[gpui::test]
fn staged_changes_stay_when_more_rows_load(cx: &mut TestAppContext) {
    let mut seed = String::from("CREATE TABLE many(id INTEGER PRIMARY KEY, name TEXT);");
    seed.push_str("INSERT INTO many WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM n WHERE id < 250) SELECT id, 'n' || id FROM n;");
    let db = SqliteDb::new(&seed);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.set_page_size(100);
    rig.open_table("many");
    rig.wait_rows(100);
    rig.wait_driver_idle();
    rig.delete_row(5);
    assert_eq!(rig.staged(), (0, 1));
    rig.wheel(100_000.0);
    rig.wait_rows(200);
    assert_eq!(rig.staged(), (0, 1));
    rig.select_row_cell(150);
    rig.delete_row(150);
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(db.sql("SELECT group_concat(id) FROM (SELECT id FROM many WHERE id IN (6, 7, 151, 152))"), "7,152", "each deletes its own row");
}

fn live_more_rows(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str, sql: &str) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: {env} is not set");
        return;
    };
    let mut rig = SqlRig::new(cx, kind, driver, &uri);
    rig.set_page_size(100);
    rig.run(sql);
    rig.scroll_through_250_rows();
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI"]
fn live_more_rows_postgres(cx: &mut TestAppContext) {
    live_more_rows(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI", "SELECT g FROM generate_series(1, 250) g ORDER BY g");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI"]
fn live_more_rows_sql_server(cx: &mut TestAppContext) {
    live_more_rows(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), "TABLEX_TEST_MSSQL_URI", "SELECT TOP 250 ROW_NUMBER() OVER (ORDER BY (SELECT 1)) AS n FROM sys.all_objects ORDER BY n");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn live_more_rows_oracle(cx: &mut TestAppContext) {
    live_more_rows(cx, ConnectionKind::Oracle, ("dbengine-oracle", ""), "TABLEX_TEST_ORACLE_URI", "SELECT LEVEL AS n FROM dual CONNECT BY LEVEL <= 250");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REDIS_URI"]
fn live_more_rows_redis(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_REDIS_URI") else {
        eprintln!("skipped: TABLEX_TEST_REDIS_URI is not set");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Redis, ("dbengine-redis", "abi-v2"), &uri);
    let (key, name) = (rig.key.clone(), format!("tablex:more:{}", std::process::id()));
    let items: Vec<String> = (0..250).map(|item| format!("item-{item}")).collect();
    assert!(redis_exec(&rig.session, &format!("RPUSH {name} {}", items.join(" "))));
    let tab = rig.app.update(rig.visual, |this, cx| {
        this.workspace.set_default_output_limit(100);
        this.open_redis_key_tab(&key, &REDIS_DB.to_string(), &crate::redis::encode_key(name.as_bytes()), &name, cx)
    });
    rig.tab = tab;
    rig.wait_rows(100);
    rig.wheel(100_000.0);
    rig.wait_rows(200);
    rig.wheel(100_000.0);
    rig.wait_rows(250);
    assert!(redis_exec(&rig.session, &format!("DEL {name}")));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MONGO_URI"]
fn live_more_rows_mongo(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_MONGO_URI") else {
        eprintln!("skipped: TABLEX_TEST_MONGO_URI is not set");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let (key, database) = (rig.key.clone(), format!("tablex_more_live_{}", std::process::id()));
    let _cleanup = DropDatabase { session: rig.session.clone(), database: database.clone() };
    for id in 0..250 {
        let mut document = serde_json::json!({ "_id": { "$numberInt": id.to_string() }, "n": { "$numberInt": id.to_string() } });
        if id >= 150 {
            document["late"] = "only below".into();
        }
        let operation = rig.session.begin_operation().expect("operation");
        rig.session
            .mutate(&operation, engine_driver_api::MutationRequest { operation_id: operation.id(), kind: "insert".into(), database: Some(database.clone()), object: Some("docs".into()), identity: serde_json::Value::Null, payload: document })
            .expect("seed a document");
    }
    let tab = rig.app.update(rig.visual, |this, cx| {
        this.workspace.set_default_output_limit(100);
        this.open_collection_target(&key, &database, "docs", cx);
        this.active_id()
    });
    rig.tab = tab;
    rig.scroll_through_250_rows();
    // Below the first page the documents are in other pages of the driver: a row's fields are its own.
    let tab_id = rig.tab;
    rig.app.update(rig.visual, |this, cx| this.set_output_limit(tab_id, 100, cx));
    rig.wait_rows(100);
    rig.wheel(100_000.0);
    rig.wait_rows(200);
    let columns = rig.app.read_with(rig.visual, |this, _| {
        let grid = &this.workspace.runtime(tab_id).unwrap().grid;
        (0..grid.column_count()).filter_map(|column| grid.column_name(column).map(str::to_owned)).collect::<Vec<_>>()
    });
    assert_eq!(columns, ["_id", "n", "late"], "a field only the later documents have goes last");
    rig.select_row_cell(170);
    let app = rig.app.clone();
    wait_until(rig.visual, "the row's fields", |visual| {
        app.update(visual, |this, cx| {
            this.sync_mongo_row_fields(tab_id, cx);
            this.mongo_row_fields(tab_id, 170).is_ok()
        })
    });
    let identity = rig.app.read_with(rig.visual, |this, _| format!("{:?}", this.mongo_row_fields(tab_id, 170).unwrap().mutation_identity));
    assert!(identity.contains("170"), "{identity}");
    rig.app.update(rig.visual, |this, _| this.release_driver_page(tab_id));
    let released = rig.app.read_with(rig.visual, |this, _| this.driver_runtime.released_pages.len());
    assert!(released >= 2, "both pages go back to the driver: {released}");
}
