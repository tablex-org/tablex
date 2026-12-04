// Data Compare, the scopes after the first: many tables of a schema with their namesakes of another, and two query results. Driven with
// real clicks on the real tab over the scripted server of `data_compare.rs` (its rig): the scope switch, the list of pairs and its
// checkboxes, Compare, the click on a pair that shows its differences, the script of the ticked pairs, Cancel, the queries and their key
// chips, the export, and a task that saves each. How the names pair and how the tables are ordered is proved in `core::pairing`.

use crate::app::data_compare::core::pairing::PairStatus;
use crate::app::data_compare::Scope;

fn dcm_server() -> DcState {
    let mut server = DcServer { page: 2, ..DcServer::default() };
    let mut put = |schema: &str, table: &str, rows: &[(i64, Option<&str>)]| {
        server.tables.insert((schema.into(), table.into()), dc_rows(rows));
    };
    put("public", "orders", &[(1, Some("a")), (2, Some("b")), (3, Some("c")), (5, Some("e"))]);
    put("public", "customers", &[(1, Some("x")), (2, Some("y"))]);
    put("public", "items", &[(1, Some("p"))]);
    put("public", "only_src", &[(1, Some("s"))]);
    put("analytics", "orders", &[(1, Some("a")), (2, Some("B")), (4, Some("d")), (5, Some("e"))]);
    put("analytics", "customers", &[(1, Some("x")), (2, Some("y"))]);
    put("analytics", "items", &[(1, Some("P")), (2, Some("q"))]);
    put("analytics", "only_tgt", &[(1, Some("t"))]);
    // items refer to orders, orders to customers: customers first when inserting, last when deleting.
    server.parents.insert(("analytics".into(), "items".into()), vec!["orders".into()]);
    server.parents.insert(("analytics".into(), "orders".into()), vec!["public.customers".into()]);
    std::sync::Arc::new(std::sync::Mutex::new(server))
}

fn dcm_rig(cx: &mut TestAppContext) -> DcRig<'_> {
    let (app, visual, ran, _) = oa_pg(cx);
    let server = dcm_server();
    dc_wire(&app, visual, &server);
    DcRig { app, visual, server, ran }
}

/// A selector of a row of the list of pairs (the selectors are `&'static str`; a test leaks a few).
fn dcm_sel(kind: &str, at: usize) -> &'static str {
    Box::leak(format!("data-compare-pair-{kind}-{at}").into_boxed_str())
}

impl DcRig<'_> {
    /// The tab on the tables of `public`, its target `analytics`, switched to the scope of many tables, its list of pairs read.
    fn open_many(&mut self) {
        self.open();
        self.pick_analytics();
        self.click("data-compare-scope-1");
        self.wait("the pairs to be listed", |snapshot| snapshot.scope == Scope::Tables && !snapshot.pairs_loading && !snapshot.pairs.is_empty());
    }

    fn pair_at(&mut self, name: &str) -> usize {
        let pairs = self.snapshot().pairs;
        pairs.iter().position(|(source, target, _, _)| source.as_deref().or(target.as_deref()) == Some(name)).unwrap_or_else(|| panic!("{name} is listed in {pairs:?}"))
    }

    fn tick(&mut self, name: &str) {
        let at = self.pair_at(name);
        self.click(dcm_sel("tick", at));
    }

    fn status_of(&mut self, name: &str) -> PairStatus {
        let at = self.pair_at(name);
        self.snapshot().pairs[at].3.clone()
    }

    fn compare_many(&mut self) {
        self.click("data-compare-run");
        self.wait("the run to end", |snapshot| !snapshot.running);
    }
}

#[gpui::test]
fn the_tables_of_two_schemas_are_paired_by_name_and_the_unmatched_stay_listed(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.open_many();
    let snapshot = rig.snapshot();
    let names: Vec<(Option<&str>, Option<&str>)> = snapshot.pairs.iter().map(|(source, target, _, _)| (source.as_deref(), target.as_deref())).collect();
    assert_eq!(
        names,
        [(Some("customers"), Some("customers")), (Some("items"), Some("items")), (Some("only_src"), None), (None, Some("only_tgt")), (Some("orders"), Some("orders"))]
    );
    assert!(snapshot.pairs.iter().all(|(_, _, ticked, status)| !ticked && *status == PairStatus::Pending), "{:?}", snapshot.pairs);
    for selector in ["data-compare-pairs", "data-compare-pairs-summary", "data-compare-source-connection", "data-compare-source-namespace", "data-compare-pair-2", "data-compare-delete-extra"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(rig.visual.debug_bounds("data-compare-execute").is_none(), "many tables make a script, not an Execute");
    // A table that has no namesake cannot be ticked; one that has can, and un-ticked again.
    rig.tick("only_src");
    assert!(!rig.snapshot().pairs[2].2);
    rig.tick("orders");
    assert!(rig.snapshot().pairs[4].2);
    rig.tick("orders");
    assert!(!rig.snapshot().pairs[4].2);
    // Select all ticks the tables that can be compared; none clears them.
    rig.click("data-compare-all");
    assert_eq!(rig.snapshot().pairs.iter().map(|pair| pair.2).collect::<Vec<_>>(), [true, true, false, false, true]);
    rig.click("data-compare-none");
    assert!(rig.snapshot().pairs.iter().all(|pair| !pair.2));
    // The source side is picked in its own selects: its schema lists the tables of that schema.
    assert!(rig.snapshot().source_tables.contains(&"only_src".to_owned()));
}

#[gpui::test]
fn the_ticked_pairs_are_compared_one_after_another_keeping_only_their_counts(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.open_many();
    rig.tick("customers");
    rig.tick("items");
    rig.tick("orders");
    rig.compare_many();
    assert_eq!(rig.status_of("customers"), PairStatus::Identical);
    assert_eq!(rig.status_of("items"), PairStatus::Differs(2));
    assert_eq!(rig.status_of("orders"), PairStatus::Differs(3));
    assert_eq!(rig.status_of("only_src"), PairStatus::Pending, "a table that was not ticked is not read");
    let snapshot = rig.snapshot();
    // No rows are kept for any pair until one is picked.
    assert!(snapshot.rows.is_empty() && snapshot.tally.is_none(), "{snapshot:?}");
    {
        let state = rig.server.lock().unwrap();
        assert_eq!((state.feeds_opened, state.feeds_closed), (6, 6), "two sessions for each ticked pair, let go of after it");
        assert!(state.asked.iter().all(|sql| !sql.contains("only_src") && !sql.contains("only_tgt")), "{:?}", state.asked);
    }
    assert!(rig.visual.debug_bounds("data-compare-pairs-summary").is_some());
    // A click on a pair reads its differences again and shows them; another pair replaces them.
    let orders = rig.pair_at("orders");
    rig.click(dcm_sel("show", orders));
    rig.wait("the differences of orders", |snapshot| snapshot.tally.is_some() && !snapshot.running);
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.selected_pair, snapshot.rows.len()), (Some(orders), 3));
    assert_eq!(snapshot.rows.iter().map(|row| row.status).collect::<Vec<_>>(), [Status::Different, Status::OnlySource, Status::OnlyTarget]);
    let items = rig.pair_at("items");
    rig.click(dcm_sel("show", items));
    rig.wait("the differences of items", |snapshot| snapshot.selected_pair == Some(items) && snapshot.tally.is_some_and(|tally| tally.different == 1) && !snapshot.running);
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.rows.iter().map(|row| row.status).collect::<Vec<_>>(), [Status::Different, Status::OnlyTarget]);
    // The grid of many tables only shows (the checkboxes are the pairs'): its rows have no tick box.
    assert!(rig.visual.debug_bounds("data-compare-include-0").is_none() && rig.visual.debug_bounds("data-compare-cell-0-1").is_some());
    // The chips still filter what the grid shows.
    rig.click("data-compare-filter-2");
    assert_eq!(rig.snapshot().shown.len(), 1);
}

#[gpui::test]
fn the_script_of_the_ticked_pairs_goes_by_the_foreign_keys_parents_first_for_inserts_and_children_first_for_deletes(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.open_many();
    rig.click("data-compare-all");
    rig.click("data-compare-delete-extra");
    rig.click("data-compare-preview");
    rig.wait("the script to be built", |snapshot| snapshot.script.is_some());
    let script = rig.snapshot().script.unwrap();
    let text = script.join("\n");
    assert!(script[0].starts_with("-- tablex data compare (3 tables)"), "{text}");
    let statements: Vec<&str> = script.iter().map(String::as_str).filter(|line| !line.starts_with("--")).collect();
    // Deletes: items (a child of orders) before orders. Updates and inserts: orders before items; customers has none.
    let at = |needle: &str| statements.iter().position(|line| line.contains(needle)).unwrap_or_else(|| panic!("{needle} in {text}"));
    assert!(at("DELETE FROM \"analytics\".\"items\" WHERE \"id\" = 2") < at("DELETE FROM \"analytics\".\"orders\" WHERE \"id\" = 4"), "{text}");
    assert!(at("DELETE FROM \"analytics\".\"orders\"") < at("UPDATE \"analytics\".\"orders\" SET \"name\" = 'b'"), "deletes, then updates: {text}");
    assert!(at("UPDATE \"analytics\".\"orders\"") < at("UPDATE \"analytics\".\"items\" SET \"name\" = 'p'"), "{text}");
    assert!(at("UPDATE \"analytics\".\"items\"") < at("INSERT INTO \"analytics\".\"orders\""), "{text}");
    // Without the option, rows only in the target are left alone.
    rig.click("data-compare-delete-extra");
    rig.visual.executor().advance_clock(std::time::Duration::from_millis(300));
    rig.wait("the script without deletes", |snapshot| snapshot.script.as_ref().is_some_and(|lines| !lines.iter().any(|line| line.starts_with("DELETE"))));
    // Copy hands the whole script over; an identical pair adds nothing.
    rig.click("data-compare-copy");
    rig.wait("the copy", |snapshot| snapshot.notice.as_ref().is_some_and(|(text, _)| text.contains("opied")));
    let copied = rig.visual.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
    assert!(copied.starts_with("-- tablex data compare (3 tables)") && copied.contains("INSERT INTO \"analytics\".\"orders\" (\"id\", \"name\") VALUES\n  (3, 'c');") && !copied.contains("customers\" SET"), "{copied}");
    assert!(rig.ran.lock().unwrap().is_empty(), "the script is text: nothing ran: {:?}", rig.ran.lock().unwrap());
}

#[gpui::test]
fn a_connection_name_with_a_line_break_cannot_start_a_statement_in_the_script(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.app.update(rig.visual, |this, _| {
        for saved in this.saved_connections.iter_mut() {
            saved.name = "prod\nDELETE FROM orders;--".into();
        }
    });
    rig.open_many();
    rig.click("data-compare-all");
    rig.click("data-compare-preview");
    rig.wait("the script to be built", |snapshot| snapshot.script.is_some());
    let script = rig.snapshot().script.unwrap();
    assert!(script[0].starts_with("-- tablex data compare (3 tables)"), "{script:?}");
    assert!(script.iter().any(|line| line.starts_with("-- source: prod DELETE FROM orders;--")), "{script:?}");
    assert!(script.iter().filter(|line| !line.starts_with("--")).all(|line| !line.contains("DELETE FROM orders;")), "{script:?}");
}

#[gpui::test]
fn cancel_ends_a_run_of_many_tables_and_the_pairs_not_reached_stay_to_do(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        state.page = 1;
        state.delay_ms = 60;
    }
    rig.open_many();
    rig.click("data-compare-all");
    rig.click("data-compare-run");
    rig.wait("the run to start", |snapshot| snapshot.running);
    rig.click("data-compare-cancel");
    let snapshot = rig.snapshot();
    assert!(!snapshot.running && snapshot.notice.as_ref().is_some_and(|(text, failed)| text.contains("Cancelled") && !failed), "{snapshot:?}");
    assert!(snapshot.pairs.iter().all(|pair| pair.3 != PairStatus::Running), "{:?}", snapshot.pairs);
    let server = rig.server.clone();
    wait_until(rig.visual, "the sessions to be let go", |_| {
        let state = server.lock().unwrap();
        state.feeds_closed == state.feeds_opened
    });
    // Run again to the end.
    server.lock().unwrap().delay_ms = 0;
    rig.compare_many();
    assert_eq!(rig.status_of("orders"), PairStatus::Differs(3));
}

#[gpui::test]
fn a_table_that_cannot_be_compared_is_an_error_in_its_row_and_the_run_goes_on(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.open_many();
    rig.tick("customers");
    rig.tick("orders");
    // `customers` vanishes from the target between the listing and the run.
    rig.server.lock().unwrap().tables.remove(&("analytics".to_owned(), "customers".to_owned()));
    rig.compare_many();
    assert!(matches!(rig.status_of("customers"), PairStatus::Error(_)), "{:?}", rig.status_of("customers"));
    assert_eq!(rig.status_of("orders"), PairStatus::Differs(3), "the next pair was still compared");
}

#[gpui::test]
fn a_production_side_asks_before_many_tables_are_read(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.app.update(rig.visual, |this, _| {
        this.connection_policy.set_profile(OA_PG, engine_connect::profile::ConnectionProfile { type_id: engine_connect::profile::PRODUCTION.into(), ..Default::default() });
    });
    rig.open_many();
    rig.tick("orders");
    rig.click("data-compare-run");
    assert!(rig.visual.debug_bounds("data-compare-confirm-subject").is_some());
    assert_eq!(rig.server.lock().unwrap().feeds_opened, 0);
    rig.click("data-compare-confirm-run");
    rig.wait("the run to end", |snapshot| !snapshot.running && snapshot.pairs.iter().any(|pair| matches!(pair.3, PairStatus::Differs(_))));
    assert_eq!(rig.server.lock().unwrap().feeds_opened, 2);
}

// ---- two queries -------------------------------------------------------------------------------------------------------------

/// Types `text` into the box drawn at `selector`.
fn dcm_type(visual: &mut gpui::VisualTestContext, selector: &'static str, text: &str) {
    let bounds = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is rendered"));
    visual.simulate_click(bounds.center(), Default::default());
    visual.simulate_input(text);
    settle(visual);
}

impl DcRig<'_> {
    /// The scope of two queries, both typed.
    fn open_queries(&mut self) {
        self.open();
        self.pick_analytics();
        self.click("data-compare-scope-2");
        self.wait("the scope", |snapshot| snapshot.scope == Scope::Queries);
        dcm_type(self.visual, "data-compare-query-source", "SELECT id, name FROM orders WHERE id < 100; ");
        dcm_type(self.visual, "data-compare-query-target", "SELECT id, name FROM orders");
    }
}

#[gpui::test]
fn two_queries_are_read_for_their_columns_the_key_is_chosen_among_them_and_the_results_compared(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.open_queries();
    // Nothing can be compared before the columns are known.
    assert!(rig.visual.debug_bounds("data-compare-query-key").is_none() && rig.snapshot().query_columns.is_none());
    rig.click("data-compare-read-columns");
    rig.wait("the columns to be read", |snapshot| snapshot.query_columns.is_some());
    // The key defaults to the column called id; the other is chosen with a click, and un-chosen again.
    assert_eq!(rig.snapshot().query_columns, Some(vec![("id".to_owned(), true), ("name".to_owned(), false)]));
    rig.click("data-compare-query-key-1");
    assert_eq!(rig.snapshot().query_columns, Some(vec![("id".to_owned(), true), ("name".to_owned(), true)]));
    rig.click("data-compare-query-key-1");
    rig.compare();
    let snapshot = rig.snapshot();
    assert!(snapshot.ready, "{:?}", snapshot.failed);
    let tally = snapshot.tally.unwrap();
    assert_eq!((tally.same, tally.different, tally.only_source, tally.only_target), (2, 1, 1, 1));
    assert_eq!(snapshot.rows.iter().map(|row| row.status).collect::<Vec<_>>(), [Status::Different, Status::OnlySource, Status::OnlyTarget]);
    // Each side read its query as a derived table, in the order of the key.
    let asked = rig.server.lock().unwrap().asked.clone();
    assert!(asked.iter().any(|sql| sql.starts_with("SELECT \"id\", \"name\" FROM (\nSELECT id, name FROM orders WHERE id < 100\n) tablex_compare ORDER BY \"id\"")), "{asked:?}");
    // A result is only read: no script, no Execute, no check boxes; the diff can be exported.
    for selector in ["data-compare-preview", "data-compare-execute", "data-compare-copy", "data-compare-save"] {
        assert!(rig.visual.debug_bounds(selector).is_none(), "{selector} is not offered for query results");
    }
    assert!(rig.visual.debug_bounds("data-compare-export").is_some());
    // Editing a query makes what was read stale: the key chips go until the columns are read again.
    dcm_type(rig.visual, "data-compare-query-source", " ");
    assert!(rig.snapshot().query_columns.is_none() && rig.snapshot().tally.is_none());
}

#[gpui::test]
fn an_empty_query_is_refused_with_a_reason_and_reads_nothing(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.open();
    rig.pick_analytics();
    rig.click("data-compare-scope-2");
    rig.wait("the scope", |snapshot| snapshot.scope == Scope::Queries);
    rig.click("data-compare-read-columns");
    rig.wait("the answer", |snapshot| snapshot.notice.is_some());
    assert!(rig.snapshot().notice.unwrap().0.contains("empty"));
}

#[gpui::test]
fn the_diff_is_exported_as_csv_through_the_exporter_of_the_results_grid(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    rig.open_queries();
    rig.click("data-compare-read-columns");
    rig.wait("the columns to be read", |snapshot| snapshot.query_columns.is_some());
    rig.compare();
    assert!(rig.snapshot().ready);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("diff.csv");
    rig.click("data-compare-export");
    rig.visual.simulate_new_path_selection(|_| Some(path.clone()));
    wait_until(rig.visual, "the file to be written", |_| path.exists() && std::fs::read_to_string(&path).is_ok_and(|text| text.lines().count() == 4));
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "status,id,name");
    assert_eq!(&lines[1..], ["different,2,B \u{2192} b", "only_source,3,c", "only_target,4,d"]);
}

// ---- saved as tasks -----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn many_tables_and_two_queries_are_saved_as_tasks_that_rerun_the_compare_and_record_the_counts(cx: &mut TestAppContext) {
    let rig = dcm_rig(cx);
    let folder = tempfile::tempdir().unwrap();
    let ns = |schema: &str| NsJson { connection: OA_PG.into(), database: "warehouse".into(), schema: schema.into() };
    let pairs = ["customers", "items", "orders"].map(|name| crate::app::tasks::spec::TablePair { source: name.into(), target: name.into() }).to_vec();
    let many = crate::app::tasks::spec::CompareBody { source: ns("public"), target: ns("analytics"), scope: "tables".into(), pairs, folder: folder.path().display().to_string(), ..Default::default() };
    let queries = crate::app::tasks::spec::CompareBody {
        source: ns("public"),
        target: ns("analytics"),
        scope: "queries".into(),
        source_query: "SELECT id, name FROM orders".into(),
        target_query: "SELECT id, name FROM orders".into(),
        key: vec!["id".into()],
        folder: folder.path().display().to_string(),
        ..Default::default()
    };
    for (name, body) in [("Schema drift", many), ("Orders query drift", queries)] {
        let draft = crate::app::tasks::TaskDraft {
            kind: TaskKind::CompareData,
            connection_id: OA_PG.into(),
            name: name.into(),
            body: serde_json::to_value(&body).unwrap(),
            writes: None,
            existing: None,
            asks_folder: true,
            asks_script: false,
        };
        let id = rig.app.update(rig.visual, |this, cx| this.save_task(draft, form(name, Schedule::Daily { hour: 1, minute: 0 }), cx)).unwrap();
        rig.app.update(rig.visual, |this, cx| this.start_task(&id, "manual", cx)).unwrap();
    }
    wait_for_task_runs(rig.visual, "Schema drift", 1);
    wait_for_task_runs(rig.visual, "Orders query drift", 1);
    let run = runs_of("Schema drift").remove(0);
    assert_eq!(run.outcome, "ok", "{run:?}");
    assert!(run.message.contains("3 tables: 1 identical, 2 differ, 0 failed; 5 differing rows"), "{}", run.message);
    let report = std::fs::read_to_string(&run.output_path).unwrap();
    assert!(report.contains("## orders -> orders") && report.contains("only in the source: 3\n") && report.contains("## items -> items") && report.contains("only in the target: 2\n"), "{report}");
    let run = runs_of("Orders query drift").remove(0);
    assert_eq!(run.outcome, "ok", "{run:?}");
    assert!(run.message.contains("2 alike") && run.message.contains("1 different"), "{}", run.message);
    let report = std::fs::read_to_string(&run.output_path).unwrap();
    assert!(report.contains("different: 2\n") && report.contains("# Compared: the result of a query on each side"), "{report}");
    assert!(rig.ran.lock().unwrap().is_empty(), "a compare task writes nothing: {:?}", rig.ran.lock().unwrap());
}

#[gpui::test]
fn a_task_saved_before_the_scopes_existed_still_reads_as_one_table_and_an_unknown_scope_is_not_one(cx: &mut TestAppContext) {
    let _ = cx;
    // What a build without the scope keys wrote.
    let old = r#"{"v":1,"source":{"connection":"c","database":"d","schema":"public"},"target":{"connection":"c","database":"d","schema":"x"},"source_table":"orders","target_table":"orders","key":["id"],"ignore":[],"tolerance":0.5,"folder":"/out"}"#;
    let body: crate::app::tasks::spec::CompareBody = serde_json::from_str(old).unwrap();
    assert_eq!((body.scope.as_str(), body.pairs.len(), body.source_query.as_str(), body.source_table.as_str()), ("", 0, "", "orders"));
    // A newer build's keys stay when this build writes the task back over them.
    let newer = r#"{"v":1,"scope":"cross_server","source_table":"t","from_the_future":[1]}"#;
    let body: crate::app::tasks::spec::CompareBody = serde_json::from_str(newer).unwrap();
    let written: serde_json::Value = serde_json::from_str(&crate::app::tasks::spec::settings_json(Some(newer), &body, false)).unwrap();
    assert_eq!(written["from_the_future"][0], 1);
}

/// Saves a compare task with `body` and returns its id.
fn dcm_save_task(rig: &mut DcRig<'_>, name: &str, body: &crate::app::tasks::spec::CompareBody) -> String {
    let draft = crate::app::tasks::TaskDraft { kind: TaskKind::CompareData, connection_id: OA_PG.into(), name: name.into(), body: serde_json::to_value(body).unwrap(), writes: None, existing: None, asks_folder: true, asks_script: false };
    rig.app.update(rig.visual, |this, cx| this.save_task(draft, form(name, Schedule::Daily { hour: 1, minute: 0 }), cx)).unwrap()
}

#[gpui::test]
fn editing_a_task_of_many_tables_reopens_the_tab_in_that_scope_with_its_pairs_ticked(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    let ns = |schema: &str| NsJson { connection: OA_PG.into(), database: "warehouse".into(), schema: schema.into() };
    let body = crate::app::tasks::spec::CompareBody {
        source: ns("public"),
        target: ns("analytics"),
        scope: "tables".into(),
        pairs: ["customers", "orders"].map(|name| crate::app::tasks::spec::TablePair { source: name.into(), target: name.into() }).to_vec(),
        ..Default::default()
    };
    let id = dcm_save_task(&mut rig, "Many", &body);
    rig.app.update_in(rig.visual, |this, window, cx| this.edit_task(&id, window, cx));
    rig.wait("the pairs to be listed", |snapshot| snapshot.scope == Scope::Tables && !snapshot.pairs_loading && !snapshot.pairs.is_empty());
    let snapshot = rig.snapshot();
    let ticked: Vec<&str> = snapshot.pairs.iter().filter(|pair| pair.2).filter_map(|pair| pair.0.as_deref()).collect();
    assert_eq!(ticked, ["customers", "orders"], "{:?}", snapshot.pairs);
    assert_eq!(snapshot.target.map(|target| target.schema), Some("analytics".to_owned()));
}

#[gpui::test]
fn editing_a_task_of_queries_types_them_in_and_keeps_the_key_it_was_saved_with(cx: &mut TestAppContext) {
    let mut rig = dcm_rig(cx);
    let ns = |schema: &str| NsJson { connection: OA_PG.into(), database: "warehouse".into(), schema: schema.into() };
    let body = crate::app::tasks::spec::CompareBody {
        source: ns("public"),
        target: ns("analytics"),
        scope: "queries".into(),
        source_query: "SELECT id, name FROM orders".into(),
        target_query: "SELECT id, name FROM orders WHERE id > 0".into(),
        key: vec!["name".into()],
        ..Default::default()
    };
    let id = dcm_save_task(&mut rig, "Queries", &body);
    rig.app.update_in(rig.visual, |this, window, cx| this.edit_task(&id, window, cx));
    rig.wait("the scope of queries", |snapshot| snapshot.scope == Scope::Queries && !snapshot.tables_loading);
    assert_eq!(rig.snapshot().query_texts, ("SELECT id, name FROM orders".to_owned(), "SELECT id, name FROM orders WHERE id > 0".to_owned()));
    rig.click("data-compare-read-columns");
    rig.wait("the columns to be read", |snapshot| snapshot.query_columns.is_some());
    assert_eq!(rig.snapshot().query_columns, Some(vec![("id".to_owned(), false), ("name".to_owned(), true)]));
}
