// Live verification of the Firebird tools of 0.1.21 (see `live_verify_firebird.rs` for the servers it needs): Explain through the driver's
// plan, and Backup and Restore with the real `gbak` (set in TABLEX_TEST_FIREBIRD_GBAK; it must reach the server over the network).
// The Process List and the Server Dashboard have their live tests in `process_list.rs` and `dashboard.rs`.

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (a Firebird server of its own, SYSDBA)"]
fn live_verify_firebird_explains_a_statement_as_a_tree_and_a_diagram_and_says_why_it_cannot(cx: &mut TestAppContext) {
    use engine_plan::ExplainDialect;
    let Some(uri) = vc_uri("TABLEX_TEST_FIREBIRD_URI") else { return };
    let s = vc_name("cf_vf").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
    let _cleanup = FirebirdCleanup(rig.session.clone(), fb_drops(&s));
    fb_make(&mut rig, &s);
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| {
        this.workspace.activate_tab(tab);
        cx.notify();
    });
    settle(rig.visual);

    // A join and a filter on the key: the explained plan of the server, as a tree.
    rig.set_sql(&format!("SELECT c.NAME, o.TOTAL FROM {s}_CUSTOMERS c JOIN {s}_ORDERS o ON o.CUSTOMER_ID = c.ID WHERE o.ID = 5"));
    assert!(rig.rendered("explain-query"));
    rig.click("explain-query");
    rig.wait_not_running("the explain run");
    let nodes = rig.plan_nodes().unwrap_or_else(|| panic!("the run produced a plan; status {:?}, log {:?}", rig.status(), rig.log_text()));
    assert!(nodes >= 5, "{nodes}");
    assert_eq!(rig.presentation(), crate::columns_panel::Presentation::Plan);
    app.read_with(rig.visual, |this, _| {
        let view = this.workspace.runtime(tab).unwrap().plan.as_ref().unwrap();
        assert_eq!(view.dialect, ExplainDialect::Firebird);
        // Nothing was wrapped or run: the sql the plan is of is the statement.
        assert!(view.sql.starts_with("SELECT c.NAME, o.TOTAL FROM"), "{}", view.sql);
        eprintln!("--- plan ---\n{}", view.plan.raw);
        assert_eq!(view.plan.nodes[0].operation, "Select Expression");
        let tables: Vec<&str> = view.plan.nodes.iter().filter(|node| node.operation.starts_with("Table")).filter_map(|node| node.object.as_deref()).collect();
        assert!(tables.iter().any(|name| name.starts_with(&format!("{s}_ORDERS"))) && tables.iter().any(|name| name.starts_with(&format!("{s}_CUSTOMERS"))), "{tables:?}");
        // The key of ORDERS is read through its primary key index.
        assert!(view.plan.nodes.iter().any(|node| node.operation.starts_with("Index") && node.operation.contains("Scan")), "{:?}", view.plan.nodes);
        assert!(view.plan.nodes.iter().all(|node| node.parent.is_some() || node.depth == 0));
        assert!(view.plan.warnings.is_empty(), "{:?}", view.plan.warnings);
    });
    assert!(rig.rendered("plan-view") && rig.rendered("plan-row-0"));
    // The diagram of the same plan, and the raw text of the server.
    rig.click("plan-layout-diagram");
    assert!(rig.rendered("plan-diagram"), "the diagram is drawn");
    rig.click("plan-layout-tree");
    rig.click("plan-view-raw");
    assert!(rig.rendered("plan-raw-editor"));
    rig.click("plan-view-tree");

    // A write has a plan too, and preparing it ran nothing.
    let before = oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {s}_ORDERS"));
    rig.set_sql(&format!("DELETE FROM {s}_ORDERS WHERE ID > 0"));
    rig.click("explain-query");
    rig.wait_not_running("the explain run of a delete");
    assert!(rig.plan_nodes().is_some_and(|nodes| nodes >= 1), "a plan for a DELETE: {:?}", rig.status());
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT COUNT(*) FROM {s}_ORDERS")), before, "Explain executes nothing");

    // A statement the server does not understand fails the run with the server's own words, and no Analyze is offered.
    rig.set_sql("SELEKT 1 FROM RDB$DATABASE");
    rig.click("explain-query");
    rig.wait_not_running("the explain run of nonsense");
    assert!(matches!(rig.status(), crate::query::QueryStatus::Failed(_)), "{:?}", rig.status());
    let block = app.read_with(rig.visual, |this, cx| this.explain_analyze_block(tab, cx));
    assert!(block.is_some_and(|reason| reason.contains("no EXPLAIN ANALYZE")));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (a Firebird server of its own, SYSDBA)"]
fn live_verify_firebird_an_explain_that_lost_its_session_reconnects_and_asks_for_the_plan_again_once(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_FIREBIRD_URI") else { return };
    // The rig has a driver store of its own, so that the reconnect finds the driver.
    let mut rig = recovery_rig_of(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri, &["firebird"]);
    let (app, tab) = (rig.app.clone(), rig.tab);
    app.update(rig.visual, |this, cx| {
        this.workspace.activate_tab(tab);
        cx.notify();
    });
    settle(rig.visual);
    // The reconnect takes the password typed for this run (there is no keyring in a test): the connection does not save one.
    let (key, password) = (rig.key.clone(), url::Url::parse(&uri).expect("a URI").password().unwrap_or_default().to_owned());
    app.update(rig.visual, |this, _| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).expect("the saved connection").save_password = false;
        this.connection_ui.session_passwords.set(&key, &password);
    });
    // A first plan, which opens the driver's metadata attachment; then the server ends every attachment but the one that does it (a
    // restart of the server does as much): the plan is asked for on an attachment that is gone, after the run began.
    rig.set_sql("SELECT RDB$RELATION_NAME FROM RDB$RELATIONS WHERE RDB$RELATION_ID = 1");
    rig.click("explain-query");
    rig.wait_not_running("the first explain run");
    assert!(rig.plan_nodes().is_some_and(|nodes| nodes >= 2), "{:?}", rig.status());
    let old = rig.live_session().expect("a live session");
    let mut killer = fb_second(&rig, &uri);
    killer.run("DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID <> CURRENT_CONNECTION").expect("end the other attachments");
    rig.click("explain-query");
    rig.wait_not_running("the explain run after the loss");
    let nodes = rig.plan_nodes().unwrap_or_else(|| panic!("the plan came after the reconnect; status {:?}, log {:?}", rig.status(), rig.log_text()));
    assert!(nodes >= 2, "{nodes}");
    let new = rig.live_session().expect("a live session");
    assert!(!std::sync::Arc::ptr_eq(&old, &new), "a new session asked for the plan");
    assert_eq!(rig.retried_runs(), 1, "it was the one retry");
    assert!(rig.log().is_empty(), "no error was shown or logged: {:?}", rig.log());
}

/// A second connection to the server (the driver's own, as the test's other connections are).
fn fb_second(rig: &SqlRig<'_>, uri: &str) -> crate::app::accounts::DriverCatalog {
    rig.handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map(crate::app::accounts::DriverCatalog::of_session).unwrap_or_else(|error| panic!("a second connection: {error}"))
}

/// The same server and credentials, another database file of it.
fn fb_uri_of(uri: &str, database: &str) -> String {
    let (scheme, rest) = uri.split_once("://").expect("a URI");
    format!("{scheme}://{}/{database}", rest.split('/').next().unwrap_or_default())
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI and TABLEX_TEST_FIREBIRD_GBAK (a gbak that reaches the server)"]
fn live_verify_firebird_gbak_backs_up_and_restores_into_a_new_database_and_refuses_what_exists(cx: &mut TestAppContext) {
    use crate::backup::command::{FirebirdBackupOptions, FirebirdRestoreOptions};
    use crate::backup::job::{run_backup, run_restore, BackupJob, DumpOptions, Outcome, RestoreJob, RestoreOptions, ToolConnection};
    use crate::backup::process::{CancelToken, RunState};
    use crate::backup::secrets::PrivateDirs;
    use crate::backup::tools::{Locator, ToolPaths};
    let (Some(uri), Ok(gbak)) = (vc_uri("TABLEX_TEST_FIREBIRD_URI"), std::env::var("TABLEX_TEST_FIREBIRD_GBAK")) else { return };
    let s = vc_name("cf_vf").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
    let _cleanup = FirebirdCleanup(rig.session.clone(), fb_drops(&s));
    fb_make(&mut rig, &s);
    let saved = rig.app.read_with(rig.visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(&rig.key)).cloned().expect("the connection"));
    let connection = || ToolConnection { saved: saved.clone(), live_uri: Some(engine_connect::records::RuntimeUri::new(uri.clone())), tunnel: None };
    let paths = || ToolPaths { gbak: gbak.clone(), ..ToolPaths::default() };
    let out = tempfile::tempdir().unwrap();
    let backup_file = out.path().join("ledger.fbk");
    let (state, cancel) = (RunState::new(), std::sync::Arc::new(CancelToken::default()));

    // The backup is a file on this computer, written by gbak under a name of its own and moved into place when it is complete.
    let report = run_backup(
        BackupJob { connection: connection(), database: fb_label(&uri), options: DumpOptions::Firebird(FirebirdBackupOptions::default()), output: backup_file.clone(), paths: paths(), server_major: None, dirs: PrivateDirs::default() },
        &Locator::system(),
        &state,
        &cancel,
        &|| {},
    );
    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    assert!(report.bytes > 0 && backup_file.is_file(), "{report:?}");
    assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 1, "no half file beside the backup");
    let shown = format!("{report:?} {:?}", state.range(0..400));
    let password = uri.split_once("://").and_then(|(_, rest)| rest.split_once('@')).and_then(|(credentials, _)| credentials.split_once(':')).map(|(_, password)| password.to_owned()).unwrap();
    assert!(!shown.contains(&password), "the password is in no report or log");
    assert!(state.range(0..400).iter().any(|line| line.text.contains("writing")), "gbak's verbose lines are the log");
    // The tool is found as detected, and the file is what the app calls a gbak backup.
    assert_eq!(crate::backup::toc::detect_archive(&backup_file).unwrap(), crate::backup::toc::ArchiveKind::Firebird);

    // A restore makes a new database where it is told, which is then readable with the same rows.
    let target = format!("/var/lib/firebird/data/{}.fdb", s.to_lowercase());
    let restore = |options: FirebirdRestoreOptions| {
        let (state, cancel) = (RunState::new(), std::sync::Arc::new(CancelToken::default()));
        let report = run_restore(
            RestoreJob { connection: connection(), database: fb_label(&uri), archive: backup_file.clone(), options: RestoreOptions::Firebird(options), selection: None, paths: paths(), server_major: None, dirs: PrivateDirs::default() },
            &Locator::system(),
            &state,
            &cancel,
            &|| {},
        );
        (report, state)
    };
    let (report, _) = restore(FirebirdRestoreOptions { replace: false, into: Some(target.clone()) });
    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    let mut copy = fb_second(&rig, &fb_uri_of(&uri, &target));
    let count = |copy: &mut crate::app::accounts::DriverCatalog, table: &str| -> String {
        use crate::sql_account::catalog::CatalogSession as _;
        copy.rows(&format!("SELECT COUNT(*) FROM {table}")).unwrap_or_else(|error| panic!("{table}: {error}")).first().and_then(|row| row.first().cloned().flatten()).unwrap_or_default()
    };
    assert_eq!((count(&mut copy, &format!("{s}_ORDERS")).as_str(), count(&mut copy, &format!("{s}_CUSTOMERS")).as_str()), ("250", "3"));

    // Making it again is refused with gbak's own words; the replace option does it.
    let (again, _) = restore(FirebirdRestoreOptions { replace: false, into: Some(target.clone()) });
    let Outcome::Failed(message) = &again.outcome else { panic!("{again:?}") };
    assert!(message.contains("already exists") && message.contains("-REP"), "{message}");
    drop(copy);
    let (replaced, _) = restore(FirebirdRestoreOptions { replace: true, into: Some(target.clone()) });
    assert_eq!(replaced.outcome, Outcome::Completed, "{replaced:?}");

    // Structure only: a backup without rows restores into a database with the tables and none of the rows.
    let metadata_file = out.path().join("ledger-structure.fbk");
    let report = run_backup(
        BackupJob { connection: connection(), database: fb_label(&uri), options: DumpOptions::Firebird(FirebirdBackupOptions { metadata_only: true }), output: metadata_file.clone(), paths: paths(), server_major: None, dirs: PrivateDirs::default() },
        &Locator::system(),
        &state,
        &cancel,
        &|| {},
    );
    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    let structure = format!("/var/lib/firebird/data/{}_s.fdb", s.to_lowercase());
    let report = run_restore(
        RestoreJob { connection: connection(), database: fb_label(&uri), archive: metadata_file, options: RestoreOptions::Firebird(FirebirdRestoreOptions { replace: false, into: Some(structure.clone()) }), selection: None, paths: paths(), server_major: None, dirs: PrivateDirs::default() },
        &Locator::system(),
        &RunState::new(),
        &std::sync::Arc::new(CancelToken::default()),
        &|| {},
    );
    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    let mut copy = fb_second(&rig, &fb_uri_of(&uri, &structure));
    assert_eq!(count(&mut copy, &format!("{s}_ORDERS")), "0");
    // A wrong password is gbak's own refusal, and it never reaches the log.
    let bad = uri.replace(&password, "not-the-password");
    let report = run_backup(
        BackupJob {
            connection: ToolConnection { saved: saved.clone(), live_uri: Some(engine_connect::records::RuntimeUri::new(bad)), tunnel: None },
            database: String::new(),
            options: DumpOptions::Firebird(FirebirdBackupOptions::default()),
            output: out.path().join("bad.fbk"),
            paths: paths(),
            server_major: None,
            dirs: PrivateDirs::default(),
        },
        &Locator::system(),
        &RunState::new(),
        &std::sync::Arc::new(CancelToken::default()),
        &|| {},
    );
    assert!(matches!(&report.outcome, Outcome::Failed(message) if message.contains("user name and password")), "{report:?}");
    assert!(!out.path().join("bad.fbk").exists());
}
