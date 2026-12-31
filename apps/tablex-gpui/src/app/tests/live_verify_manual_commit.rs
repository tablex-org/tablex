// Manual commit on real servers: what a tab wrote is gone after Roll Back and there after Commit, for each kind whose server is
// given (`TABLEX_TEST_MSSQL_URI`, `TABLEX_TEST_ORACLE_URI`, `TABLEX_TEST_DB2_URI`, `TABLEX_TEST_FIREBIRD_URI`, a server of its own
// each). `#[ignore]`d:
//
//   cargo nextest run -p tablex-gpui --run-ignored only -E 'test(live_verify_manual_commit)'
//
// The table has a unique name and is dropped again, pass or fail.

struct ManualRig<'a> {
    rig: SqlRig<'a>,
    /// A tab in auto-commit: it reads what is committed.
    reader: u64,
    writer: u64,
    table: String,
    session: std::sync::Arc<engine_driver_host::SharedDriverSession>,
}

impl Drop for ManualRig<'_> {
    fn drop(&mut self) {
        // The tab's session goes first: what it still holds (a test that failed) would lock the table.
        let writer = self.writer;
        self.rig.app.update(self.rig.visual, |this, _| this.lose_tab_transaction(writer, "the test is over"));
        std::thread::sleep(std::time::Duration::from_millis(500));
        if let Err(error) = crate::app::transaction::exec_control(&self.session, &format!("DROP TABLE {}", self.table), "") {
            eprintln!("{} is left on the server: {error}", self.table);
        }
    }
}

impl<'a> ManualRig<'a> {
    fn new(cx: &'a mut TestAppContext, kind: ConnectionKind, driver: &'static str, uri: &str) -> Self {
        let mut rig = nav_rig(cx, kind, (driver, ""), uri);
        let table = vc_name("cf_manual");
        exec_confirmed(&rig.session, &format!("CREATE TABLE {table} (id int NOT NULL PRIMARY KEY, a int)"));
        let session = rig.session.clone();
        let reader = rig.tab;
        let writer = rig.second_tab();
        rig.click("tx-mode-manual");
        assert_eq!(rig.mode(writer), CommitMode::Manual, "{kind:?}");
        Self { rig, reader, writer, table, session }
    }

    fn write(&mut self, sql: &str) {
        let (writer, sql) = (self.writer, sql.replace("$t", &self.table));
        self.rig.tab = writer;
        self.rig.run_on(writer, &sql);
        assert!(!matches!(self.rig.status(), crate::query::QueryStatus::Failed(_)), "{sql}: {:?}", self.rig.status());
    }

    fn fail(&mut self, sql: &str) -> String {
        let (writer, sql) = (self.writer, sql.replace("$t", &self.table));
        self.rig.tab = writer;
        self.rig.run_on(writer, &sql);
        match self.rig.status() {
            crate::query::QueryStatus::Failed(error) => error.to_string(),
            other => panic!("{sql}: {other:?}"),
        }
    }

    fn end(&mut self, button: &'static str) {
        let writer = self.writer;
        self.rig.app.update(self.rig.visual, |this, cx| this.activate_tab_ui(writer, cx));
        settle(self.rig.visual);
        self.rig.click(button);
        self.rig.wait_tx("the end of the transaction", writer, |tx| !tx.is_open());
    }

    /// What is committed, read on the shared session.
    fn committed(&mut self) -> String {
        let (reader, sql) = (self.reader, format!("SELECT COUNT(*) FROM {}", self.table));
        self.rig.tab = reader;
        self.rig.run_on(reader, &sql);
        self.rig.tab_cell(reader)
    }

    fn held(&mut self, statements: u32) {
        let tx = self.rig.app.read_with(self.rig.visual, |this, _| this.tab_tx(self.writer).cloned());
        assert_eq!(tx.map_or(0, |tx| tx.statements), statements);
    }
}

/// The same for every kind.
fn manual_commit_flow(live: &mut ManualRig<'_>) {
    live.write("INSERT INTO $t VALUES (1, 1)");
    live.write("INSERT INTO $t VALUES (2, 1)");
    live.held(2);
    live.end("tx-rollback");
    assert_eq!(live.committed(), "0", "Roll Back undoes every statement");
    live.write("INSERT INTO $t VALUES (3, 1)");
    // A statement that fails takes nothing else with it.
    live.fail("INSERT INTO $t VALUES (3, 1)");
    live.write("INSERT INTO $t VALUES (4, 1)");
    live.end("tx-commit");
    assert_eq!(live.committed(), "2", "Commit saves what is left");
    // Typed ends, and a savepoint-free second round.
    live.write("INSERT INTO $t VALUES (5, 1)");
    live.write("ROLLBACK");
    live.held(0);
    assert_eq!(live.committed(), "2");
    live.write("INSERT INTO $t VALUES (6, 1)");
    live.write("COMMIT");
    live.held(0);
    assert_eq!(live.committed(), "3");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI"]
fn live_verify_manual_commit_on_sql_server(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_MSSQL_URI") else { return };
    let mut live = ManualRig::new(cx, ConnectionKind::Mssql, "dbengine-mssql", &uri);
    manual_commit_flow(&mut live);

    // A `BEGIN TRANSACTION` typed inside the tab's transaction: the typed COMMIT saves it all.
    live.write("INSERT INTO $t VALUES (10, 1)");
    live.write("BEGIN TRANSACTION");
    live.write("INSERT INTO $t VALUES (11, 1)");
    live.write("COMMIT TRANSACTION");
    live.held(0);
    assert_eq!(live.committed(), "5");
    // A block is not a transaction, and a rollback to a savepoint keeps what came before it.
    live.write("BEGIN TRY INSERT INTO $t VALUES (12, 1) END TRY BEGIN CATCH END CATCH");
    live.write("SAVE TRANSACTION sp1");
    live.write("INSERT INTO $t VALUES (13, 1)");
    live.write("ROLLBACK TRANSACTION sp1");
    live.end("tx-commit");
    assert_eq!(live.committed(), "6");
    // XACT_ABORT: the server ends the transaction at an error, and the next statement says so instead of starting a new one.
    live.write("SET XACT_ABORT ON");
    live.write("INSERT INTO $t VALUES (14, 1)");
    live.fail("INSERT INTO $t VALUES (14, 1)");
    let error = live.fail("INSERT INTO $t VALUES (15, 1)");
    assert!(error.contains("has ended on the server"), "{error}");
    live.held(0);
    live.write("INSERT INTO $t VALUES (15, 1)");
    live.end("tx-commit");
    assert_eq!(live.committed(), "7", "14 is gone, 15 is saved");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn live_verify_manual_commit_on_oracle(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_ORACLE_URI") else { return };
    let mut live = ManualRig::new(cx, ConnectionKind::Oracle, "dbengine-oracle", &uri);
    manual_commit_flow(&mut live);

    // A PL/SQL block is part of the transaction.
    live.write("BEGIN INSERT INTO $t VALUES (20, 1); END;");
    live.end("tx-rollback");
    assert_eq!(live.committed(), "3");
    // A DDL statement commits what came before it, and the tab does not claim otherwise.
    live.write("INSERT INTO $t VALUES (21, 1)");
    live.write("COMMENT ON TABLE $t IS 'x'");
    live.held(0);
    live.write("INSERT INTO $t VALUES (22, 1)");
    live.end("tx-rollback");
    assert_eq!(live.committed(), "4");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn live_verify_manual_commit_on_db2(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_DB2_URI") else { return };
    manual_commit_flow(&mut ManualRig::new(cx, ConnectionKind::Db2, "dbengine-db2", &uri));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn live_verify_manual_commit_on_firebird(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_FIREBIRD_URI") else { return };
    manual_commit_flow(&mut ManualRig::new(cx, ConnectionKind::Firebird, "dbengine-firebird", &uri));
}
