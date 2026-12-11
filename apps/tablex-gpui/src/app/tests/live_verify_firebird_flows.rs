// More live verification of the Firebird integration (see `live_verify_firebird.rs` for the servers it needs): the editor's completion,
// an export to CSV, and the transfers of a table to another Firebird database and to SQLite.

/// The labels of the completion menu of the active editor, once `wanted` is among them (the provider reads the loaded tree, and asks the
/// driver for the columns of a table it has not read yet).
fn fb_menu_with(rig: &mut SqlRig<'_>, what: &str, wanted: &str) -> Vec<String> {
    let app = rig.app.clone();
    let (_, editor) = query_editor(&app, rig.visual);
    let mut labels = Vec::new();
    for _ in 0..600 {
        settle(rig.visual);
        let (open, found, _) = menu_state(&editor, rig.visual);
        if open && found.iter().any(|label| label == wanted) {
            return found;
        }
        labels = found;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("{what}: {wanted} never came in the menu: {labels:?}");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (a Firebird server of its own, SYSDBA)"]
fn live_verify_firebird_completes_its_vocabulary_its_tables_and_their_columns(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_FIREBIRD_URI") else { return };
    let database = fb_label(&uri);
    let s = vc_name("cf_vf").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
    let key = rig.key.clone();
    let _cleanup = FirebirdCleanup(rig.session.clone(), fb_drops(&s));
    fb_make(&mut rig, &s);
    // The tables must be in the tree for the editor to offer them.
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, ""));
    rig.expand(&group_node(&key, &database, "", ObjectGroup::Tables));
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tab_mut(tab).unwrap().database = database.clone();
        cx.notify();
    });
    rig.activate(tab);
    // The vocabulary is Firebird's: ROWS and FIRST, its functions; not PostgreSQL's or MySQL's.
    type_in_editor(rig.visual, "select * from RDB$DATABASE order by 1 row");
    let labels = fb_menu_with(&mut rig, "the clause", "ROWS");
    assert!(!labels.iter().any(|label| label == "LIMIT" || label == "ILIKE"), "{labels:?}");
    rig.visual.simulate_keystrokes("escape");
    type_in_editor(rig.visual, "select gen_");
    fb_menu_with(&mut rig, "a generator function", "GEN_ID");
    rig.visual.simulate_keystrokes("escape");
    // A table of the tree, named alone (no schema), and the columns of the table behind an alias.
    type_in_editor(rig.visual, &format!("select * from {s}_CUST"));
    fb_menu_with(&mut rig, "the table", &format!("{s}_CUSTOMERS"));
    rig.visual.simulate_keystrokes("escape");
    type_in_editor(rig.visual, &format!("select * from {s}_CUSTOMERS c where c.NA"));
    fb_menu_with(&mut rig, "a column of the alias", "NAME");
    rig.visual.simulate_keystrokes("escape");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI (a Firebird server of its own, SYSDBA)"]
fn live_verify_firebird_exports_a_table_to_csv(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_FIREBIRD_URI") else { return };
    let database = fb_label(&uri);
    let s = vc_name("cf_vf").to_uppercase();
    let mut rig = nav_rig(cx, ConnectionKind::Firebird, FIREBIRD_DRIVER, &uri);
    let key = rig.key.clone();
    let _cleanup = FirebirdCleanup(rig.session.clone(), fb_drops(&s));
    fb_make(&mut rig, &s);
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, ""));
    rig.expand(&group_node(&key, &database, "", ObjectGroup::Tables));
    let folder = tempfile::tempdir().unwrap();
    let customers = object_node(&key, &database, "", &format!("{s}_CUSTOMERS"));
    dt_open(&mut rig, &customers, "object-menu-export");
    dt_next(&mut rig);
    assert_eq!(dt_snapshot(&rig.app, rig.visual).step, "target");
    oa_type(rig.visual, "transfer-folder", &folder.path().display().to_string());
    let name = format!("{s}_CUSTOMERS.csv");
    let shown = rig.app.read_with(rig.visual, |this, cx| this.transfers.values().next().unwrap().read(cx).file_name_for_test(cx));
    assert_eq!(shown, name, "the file is named after the table");
    dt_next(&mut rig);
    // Mapping leaves only when its columns are read: a click before that changes nothing.
    dt_wait(&mut rig, "the columns", |s| s.step == "mapping" && s.jobs.len() == 1 && s.jobs[0].columns.is_some());
    dt_next(&mut rig);
    let report = dt_run(&mut rig);
    assert_eq!(report.outcome, DtTransfer::Completed, "{:?}", report.jobs);
    assert_eq!(dt_rows(&report), [(3, 3)]);
    let csv = std::fs::read_to_string(folder.path().join(&name)).unwrap();
    eprintln!("--- {name} ---\n{csv}");
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some("ID,NAME,EMAIL,ACTIVE,NOTES,AVATAR"));
    assert_eq!(lines.next(), Some("1,Ann,ann@example.com,true,first note,"));
    assert_eq!(lines.next(), Some("2,Bob,bob@example.com,true,,"));
    assert_eq!(lines.next(), Some("3,Zoë Ünï,,true,unicode name,"));
    assert_eq!(lines.next(), None);
}

/// The table every Firebird transfer moves: numbers of each width, a decimal, floats, a flag, a date, a timestamp, text with quotes /
/// unicode / a line break / the empty string, a text blob, bytes, and a row of NULLs.
fn dt_firebird_seed(kind: ConnectionKind, table: &str) -> Vec<String> {
    assert_eq!(kind, ConnectionKind::Firebird);
    vec![
        format!(
            "CREATE TABLE {table} (ID BIGINT NOT NULL PRIMARY KEY, I2 SMALLINT, I4 INTEGER, I8 BIGINT, AMT NUMERIC(12,2), FLT DOUBLE PRECISION, RL FLOAT, FLAG BOOLEAN, \
             D DATE, TS TIMESTAMP, TXT BLOB SUB_TYPE TEXT, VC VARCHAR(20), BIN BLOB SUB_TYPE BINARY)"
        ),
        format!(
            "INSERT INTO {table} VALUES (1, 1, 2, 3, 1234.50, 1.5, 2.25, TRUE, '2024-02-29', '2024-02-29 13:14:15.1234', \
             'Zoë 😀 \"q\" ''s' || ASCII_CHAR(10) || 'line2', 'abc', x'00ff10')"
        ),
        format!("INSERT INTO {table} VALUES (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"),
        format!(
            "INSERT INTO {table} VALUES (3, -32768, -2147483648, -9223372036854775808, -0.05, -1e10, 0, FALSE, '1999-12-31', '1999-12-31 23:59:59', '', '', x'')"
        ),
    ]
}

const DT_FIREBIRD: (ConnectionKind, (&str, &str), &str) = (ConnectionKind::Firebird, ("dbengine-firebird", ""), "TABLEX_TEST_FIREBIRD_URI");
const DT_FIREBIRD2: (ConnectionKind, (&str, &str), &str) = (ConnectionKind::Firebird, ("dbengine-firebird", ""), "TABLEX_TEST_FIREBIRD_URI2");
const DT_SQLITE_FILE: (ConnectionKind, (&str, &str), &str) = (ConnectionKind::Sqlite, ("dbengine-sqlite", ""), "TABLEX_TEST_SQLITE_URI");

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI and TABLEX_TEST_FIREBIRD_URI2 (two databases of a Firebird server of its own)"]
fn live_verify_firebird_to_another_firebird_database_keeps_every_typed_value(cx: &mut TestAppContext) {
    let plan = DtLivePlan { seed: dt_firebird_seed, ..DtLivePlan::typed() };
    let columns = "ID, I2, I4, I8, AMT, FLT, RL, FLAG, D, TS, TXT, VC, BIN";
    let Some((target, source)) = dt_live_run(cx, DT_FIREBIRD, DT_FIREBIRD2, &plan, |run| {
        assert_eq!(dt_rows(&run.report), [(3, 3)]);
        (
            dt_select(&run.target, &format!("SELECT {columns} FROM {} ORDER BY ID", run.target_table)),
            dt_select(&run.source, &format!("SELECT {columns} FROM {} ORDER BY ID", run.source_table)),
        )
    }) else {
        return;
    };
    eprintln!("--- source ---\n{source}\n--- target ---\n{target}");
    assert_eq!(target, source, "what the target holds is what the source holds");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI and TABLEX_TEST_SQLITE_URI (sqlite://<a new file>)"]
fn live_verify_firebird_to_sqlite_keeps_every_typed_value(cx: &mut TestAppContext) {
    let plan = DtLivePlan { seed: dt_firebird_seed, ..DtLivePlan::typed() };
    let Some(target) = dt_live_run(cx, DT_FIREBIRD, DT_SQLITE_FILE, &plan, |run| {
        assert_eq!(dt_rows(&run.report), [(3, 3)]);
        dt_select(&run.target, &format!("SELECT * FROM {} ORDER BY ID", run.target_table))
    }) else {
        return;
    };
    eprintln!("--- sqlite ---\n{target}");
    // The first row holds a text with a line break: a row is found by its start, not by its line.
    let row = |start: &str| target.lines().find(|line| line.starts_with(start)).unwrap_or_else(|| panic!("no row {start}: {target}"));
    let first = row("1|1|2|3|");
    assert!(first.contains("1234.5") && first.contains("2024-02-29") && first.contains("Zoë 😀"), "{first}");
    row("2|~|~|~|");
    row("3|-32768|-2147483648|-9223372036854775808|");
}
