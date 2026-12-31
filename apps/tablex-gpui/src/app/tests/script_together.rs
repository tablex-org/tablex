// Run Queries at Once (`script_together.rs`): the menu item, the results in order, what it refuses. SQLite here on every run; the servers
// whose address is given (`TABLEX_TEST_PG_URI`, `TABLEX_TEST_MSSQL_URI`, `TABLEX_TEST_ORACLE_URI`) `#[ignore]`d: `-E 'test(live_at_once)'`.

impl SqlRig<'_> {
    /// `sql` in the editor, run with Run Queries at Once from the Run menu.
    fn run_at_once(&mut self, sql: &str) {
        self.put_sql(sql);
        let tab = self.tab;
        self.app.update(self.visual, |this, cx| this.run_tab_span(tab, super::workspace::RunSpan::Together, cx));
        settle(self.visual);
    }

    fn put_sql(&mut self, sql: &str) {
        let (tab, text) = (self.tab, sql.to_owned());
        if let Some(editor) = self.app.read_with(self.visual, |this, _| this.query_editors.by_tab.get(&tab).cloned()) {
            self.visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value(text.clone(), window, cx)));
        }
        self.app.update(self.visual, |this, _| this.workspace.tab_mut(tab).unwrap().sql = text);
        settle(self.visual);
    }

    fn failure_text(&self) -> String {
        let tab = self.tab;
        self.app.read_with(self.visual, |this, _| match this.workspace.runtime(tab).unwrap().query.status() {
            crate::query::QueryStatus::Failed(message) => message.to_string(),
            status => panic!("not refused: {status:?}"),
        })
    }

    /// Five queries: a result each, in the order of the text, and the first can be paged.
    fn five_queries_at_once(&mut self, queries: [&str; 5], firsts: [&str; 5]) {
        self.run_at_once(&queries.join(";\n"));
        self.wait_script_done();
        assert_eq!(self.statements().iter().map(|(status, _)| status.as_str()).collect::<Vec<_>>(), ["ok"; 5], "{:?}", self.statements());
        assert_eq!(self.result_tabs(), 5);
        let tab = self.tab;
        for (index, first) in firsts.iter().enumerate() {
            self.app.update(self.visual, |this, cx| this.show_script_tab(tab, ScriptTab::Result(index), cx));
            settle(self.visual);
            assert_eq!(self.column_cells(0)[0], *first, "result {}", index + 1);
        }
    }
}

#[gpui::test]
fn queries_run_at_once_with_a_result_each_in_the_order_of_the_text(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SCRIPT_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.five_queries_at_once(
        ["SELECT name FROM items ORDER BY id", "SELECT count(*) FROM items", "SELECT max(id) FROM items", "SELECT 'x'", "SELECT name FROM items WHERE id = 3"],
        ["a", "5", "5", "x", "c"],
    );
    // The next Run is an ordinary one: in order, on the tab's session.
    rig.run_script("CREATE TEMP TABLE mine(a); SELECT count(*) FROM mine");
    rig.wait_script_done();
    assert_eq!(rig.statements()[1], ("ok".into(), "1".into()));
}

#[gpui::test]
fn the_run_menu_offers_it_in_a_sql_editor(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SCRIPT_SEED);
    let rig = SqlRig::sqlite(cx, &db);
    let tab = rig.tab;
    assert!(rig.app.read_with(rig.visual, |this, _| this.runs_queries_at_once(tab)));
    rig.app.update(rig.visual, |this, _| this.workspace.tab_mut(tab).unwrap().query_mode = Some(crate::query_mode::QueryMode::RedisCommand));
    assert!(!rig.app.read_with(rig.visual, |this, _| this.runs_queries_at_once(tab)));
}

#[gpui::test]
fn a_statement_that_writes_is_named_and_nothing_runs(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SCRIPT_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.run_at_once("SELECT 1; DELETE FROM items; SELECT 2");
    let message = rig.failure_text();
    assert!(message.contains("statement 2 is not one: DELETE FROM items"), "{message}");
    assert_eq!(db.sql("SELECT count(*) FROM items"), "5");
}

#[gpui::test]
fn a_query_that_fails_shows_its_error_beside_the_results_of_the_others(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SCRIPT_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.set_settings(|settings| settings.editor.on_script_error = crate::settings::OnScriptError::Continue);
    rig.run_at_once("SELECT 1; SELECT * FROM missing; SELECT 2");
    rig.wait_script_done();
    assert_eq!(rig.statements().into_iter().map(|(status, _)| status).collect::<Vec<_>>(), ["ok", "error", "ok"]);
    assert_eq!((rig.result_tabs(), rig.script_shown()), (2, Some(ScriptTab::Statistics)));
}

#[gpui::test]
fn cancel_ends_the_queries_on_their_way(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SCRIPT_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    let endless = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n";
    rig.run_at_once(&format!("SELECT 1; {endless}; {endless}"));
    let tab = rig.tab;
    let app = rig.app.clone();
    wait_until(rig.visual, "the first query to end", |visual| app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().script_run.as_ref().is_some_and(|script| script.done() == 1)));
    rig.app.update(rig.visual, |this, cx| this.cancel_tab_query(tab, cx));
    rig.wait_script_done();
    assert_eq!(rig.statements().into_iter().map(|(status, _)| status).collect::<Vec<_>>(), ["ok", "cancelled", "cancelled"]);
}

/// The same on a server: each kind opens the sessions its driver needs.
fn live_at_once(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), variable: &str, from: &str, slow: Option<&str>) {
    let Ok(uri) = std::env::var(variable) else {
        eprintln!("skipped: {variable} is not set");
        return;
    };
    let mut rig = SqlRig::new(cx, kind, driver, &uri);
    let queries = [1, 2, 3, 4, 5].map(|n| format!("SELECT {n} AS n{from}"));
    rig.five_queries_at_once(queries.each_ref().map(String::as_str), ["1", "2", "3", "4", "5"]);
    // Four queries of a second each take about one.
    if let Some(slow) = slow {
        rig.run_at_once(&[slow; 4].join(";\n"));
        rig.wait_script_done();
        assert_eq!(rig.statements().into_iter().map(|(status, _)| status).collect::<Vec<_>>(), ["ok"; 4], "{:?}", rig.statements());
        let tab = rig.tab;
        let took = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().script.as_ref().unwrap().took);
        assert!(took < std::time::Duration::from_millis(3000), "{took:?}");
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI"]
fn live_at_once_postgres(cx: &mut TestAppContext) {
    live_at_once(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI", "", Some("SELECT 1 FROM (SELECT pg_sleep(1)) s"));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI"]
fn live_at_once_sql_server(cx: &mut TestAppContext) {
    live_at_once(cx, ConnectionKind::Mssql, ("dbengine-mssql", ""), "TABLEX_TEST_MSSQL_URI", "", None);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn live_at_once_oracle(cx: &mut TestAppContext) {
    live_at_once(cx, ConnectionKind::Oracle, ("dbengine-oracle", ""), "TABLEX_TEST_ORACLE_URI", " FROM dual", None);
}
