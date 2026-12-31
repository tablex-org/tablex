// Live verification of the BigQuery integration of the app, through the REAL driver and the real UI, against the BigQuery
// emulator. `#[ignore]`d: it needs an emulator with the project `tablex-test` and the dataset `demo`:
//
//   TABLEX_BIGQUERY_ENDPOINT=http://127.0.0.1:29050 \
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_bigquery
//
// Every table the test makes is named `app_<random>` in `demo`, and is dropped again, pass or fail. The emulator keeps no
// primary key, so rows are added here and never changed or deleted through the grid.

const BIGQUERY_DRIVER: (&str, &str) = ("dbengine-bigquery", "");
const BIGQUERY_PROJECT: &str = "tablex-test";
const BIGQUERY_DATASET: &str = "demo";

/// A table of one test in the emulator's dataset, dropped when it goes.
struct BigQueryTable {
    endpoint: String,
    name: String,
}

impl Drop for BigQueryTable {
    fn drop(&mut self) {
        use std::io::{Read as _, Write as _};
        let address = self.endpoint.strip_prefix("http://").expect("a plain local endpoint").trim_end_matches('/').to_owned();
        assert!(address.starts_with("127.0.0.1:") || address.starts_with("localhost:"), "a local emulator only: {address}");
        let path = format!("/bigquery/v2/projects/{BIGQUERY_PROJECT}/datasets/{BIGQUERY_DATASET}/tables/{}", self.name);
        let _ = std::panic::catch_unwind(move || {
            let mut stream = std::net::TcpStream::connect(&address).expect("the emulator answers");
            write!(stream, "DELETE {path} HTTP/1.0\r\nHost: {address}\r\n\r\n").unwrap();
            let _ = stream.read_to_end(&mut Vec::new());
        });
    }
}

/// [`nav_rig`], with the dialect of the connection as the app's connect records it.
fn bigquery_rig<'a>(cx: &'a mut TestAppContext, uri: &str) -> SqlRig<'a> {
    let rig = nav_rig(cx, ConnectionKind::Bigquery, BIGQUERY_DRIVER, uri);
    let dialect = rig.session.lock().unwrap().connection_dialect().cloned();
    let (key, handle) = (rig.key.clone(), rig.handle.clone());
    rig.app.update(rig.visual, |this, _| {
        let capabilities = crate::app::connection_ui::connection_capabilities(handle.capabilities(), dialect);
        this.driver_runtime.capabilities.insert(key.clone(), std::sync::Arc::new(capabilities));
    });
    rig
}

const BIGQUERY_COLUMNS: [&str; 7] = ["id", "name", "price", "data", "tags", "made", "score"];

fn bigquery_cells(rig: &SqlRig<'_>) -> Vec<Vec<String>> {
    let columns: Vec<Vec<String>> = BIGQUERY_COLUMNS.iter().map(|column| search_cells(rig, column)).collect();
    (0..columns[0].len()).map(|row| columns.iter().map(|column| column[row].clone()).collect()).collect()
}

#[gpui::test]
#[ignore = "needs TABLEX_BIGQUERY_ENDPOINT (a BigQuery emulator with the project tablex-test and the dataset demo)"]
fn live_verify_bigquery(cx: &mut TestAppContext) {
    use crate::sql_filter::{SqlFilterConjunction as Join, SqlFilterMode as Mode, SqlFilterRule, TextCast};
    let Some(endpoint) = vc_uri("TABLEX_BIGQUERY_ENDPOINT") else { return };
    let table = BigQueryTable { endpoint: endpoint.clone(), name: format!("app_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]) };
    let name = table.name.clone();
    let uri = format!("bigquery://{BIGQUERY_PROJECT}/{BIGQUERY_DATASET}?endpoint={endpoint}");
    let mut rig = bigquery_rig(cx, &uri);
    let (key, script_tab) = (rig.key.clone(), rig.tab);
    let dialect = rig.app.read_with(rig.visual, |this, _| this.sql_dialect_for_connection(&key)).expect("a dialect");
    assert_eq!(dialect, crate::sql_table::SqlDialect::BIGQUERY);

    // 0. What Test Connection dials: the form's address connects; an emulator that is not there fails it.
    for (endpoint, connects) in [(endpoint.as_str(), true), ("http://127.0.0.1:9", false)] {
        let mut form = ConnectionFormState::new(ConnectionKind::Bigquery);
        (form.host, form.database, form.google_endpoint) = (BIGQUERY_PROJECT.into(), BIGQUERY_DATASET.into(), endpoint.to_owned());
        let dialled = runtime_uri_for_form(&form, None, &Default::default()).expect("the form spells an address");
        let reply = rig.handle.connect(&serde_json::json!({ "uri": dialled.expose_for_test() }).to_string());
        assert_eq!(reply.is_ok(), connects, "{endpoint}: {:?}", reply.err());
    }

    // 1. One script with schema and data statements, run from the editor as one job. Row 1 holds a quote and a backslash.
    let script = format!(
        r#"CREATE TABLE demo.{name} (id INT64 NOT NULL, name STRING, price NUMERIC, data BYTES, tags ARRAY<STRING>, made TIMESTAMP, score FLOAT64);
INSERT INTO demo.{name} (id, name, price, data, tags, made, score) VALUES
  (1, 'it\'s a \\ back', NUMERIC '1.50', FROM_HEX('00ff'), ['a', 'a\'b'], '2024-01-31T10:00:00Z', 1.5),
  (2, '%x_', NUMERIC '123456789012345678901234567.123456789', FROM_HEX(''), [], '2024-02-01T00:00:00.5Z', 2.5),
  (3, NULL, NULL, NULL, [], NULL, NULL),
  (4, 'two\nlines 🙂', 2, NULL, [], NULL, 4)"#
    );
    run_confirmed(&mut rig, &script);
    vl_ok(&mut rig, "the script");
    assert_eq!(dt_select(&rig.session, &format!("SELECT count(*) FROM demo.{name}")), "4", "{:?}", rig.log_text());

    // 2. The navigator: the project, its datasets, and what a dataset holds.
    rig.expand(&connection_node(&key));
    assert_eq!(rig.tree_children(&connection_node(&key)), [BIGQUERY_PROJECT]);
    rig.expand(&database_node(&key, BIGQUERY_PROJECT));
    assert!(rig.tree_children(&database_node(&key, BIGQUERY_PROJECT)).iter().any(|label| label == BIGQUERY_DATASET), "{:?}", rig.tree_children(&database_node(&key, BIGQUERY_PROJECT)));
    let schema = schema_node(&key, BIGQUERY_PROJECT, BIGQUERY_DATASET);
    rig.expand(&schema);
    let groups = rig.tree_children(&schema);
    assert_eq!(groups, ["Tables", "Views", "Materialized Views", "Functions", "Procedures"]);
    rig.expand(&group_node(&key, BIGQUERY_PROJECT, BIGQUERY_DATASET, ObjectGroup::Tables));
    let node = object_node(&key, BIGQUERY_PROJECT, BIGQUERY_DATASET, &name);
    rig.expand(&node);
    assert_eq!(rig.tree_children(&node), ["Columns", "Constraints", "Foreign Keys"]);
    let preview = rig.app.read_with(rig.visual, |this, _| this.preview_sql_of(&node));
    assert_eq!(preview.as_deref(), Some(format!("SELECT *\nFROM `demo`.`{name}`\nLIMIT 200;").as_str()));

    // 3. A double click on the table opens its rows.
    let index = rig.node_index(&node).expect("the table's row");
    let selector: &'static str = Box::leak(format!("sidebar-row-{index}").into_boxed_str());
    let center = rig.visual.debug_bounds(selector).expect("row bounds").center();
    double_click(rig.visual, center);
    let app = rig.app.clone();
    let opened = name.clone();
    wait_until(rig.visual, "the table tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == opened)));
    rig.tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().expect("a tab").id);
    let tab = rig.tab;
    ddb_wait(&mut rig, "the table rows");
    rig.wait_structure();
    let statement = rig.app.read_with(rig.visual, |this, _| this.sql_table_statement(this.workspace.tab(tab).unwrap())).unwrap();
    assert_eq!(statement, format!("SELECT * FROM `demo`.`{name}`"));
    assert_eq!(rig.rows(), 4);
    // A query tab of its own for what is typed from here on.
    let sql_tab = rig.app.update(rig.visual, |this, _| this.workspace.open_query_tab_with_metadata("other", TabMetadata { connection_id: key.clone(), ..Default::default() }));
    assert!(sql_tab != tab && script_tab != 0);
    assert!(!rig.app.read_with(rig.visual, |this, _| this.explain_available(sql_tab)), "BigQuery has no EXPLAIN");
    ddb_use(&mut rig, tab);
    rig.rerun_table("", "id");
    let loaded = bigquery_cells(&rig);
    eprintln!("{loaded:?}");
    assert_eq!(loaded[0][1], "it's a \\ back");
    assert_eq!(loaded[1][2], "123456789012345678901234567.123456789");
    assert_eq!(loaded[3][1], "two\nlines 🙂");

    // 4. Pages, forward and back: later pages are read from the first run's result.
    rig.set_page_size(3);
    rig.rerun_table("", "id");
    assert_eq!((search_cells(&rig, "id"), rig.paging()), (vec!["1".to_owned(), "2".into(), "3".into()], (0, true)));
    ddb_page(&mut rig, true);
    assert_eq!((search_cells(&rig, "id"), rig.paging()), (vec!["4".to_owned()], (1, false)));
    ddb_page(&mut rig, false);
    assert_eq!(search_cells(&rig, "id"), ["1", "2", "3"]);
    rig.set_page_size(100);

    // 5. The filter builder's conditions.
    let rule = |column: &str, mode: Mode, value: &str| SqlFilterRule { column: column.into(), mode, value: value.into(), conjunction: Join::And, ..SqlFilterRule::default() };
    let structure = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().structure_columns.clone());
    let kind_of = |column: &str| crate::app::results::sql_filter::column_kind_of(structure.iter().find(|candidate| candidate.name == column).map(|column| column.data_type.as_str()));
    // Not tried, as the emulator fails on `JSON_VALUE` of a time's JSON: a time that begins with a text.
    let cases: [(SqlFilterRule, &[&str]); 6] = [
        // Without a backslash: the emulator does not read an escape in a LIKE pattern, which BigQuery documents.
        (rule("name", Mode::Like, "'s a "), &["1"]),
        (rule("name", Mode::Equals, "two\nlines 🙂"), &["4"]),
        (rule("name", Mode::IsNull, ""), &["3"]),
        (rule("price", Mode::Equals, "123456789012345678901234567.123456789"), &["2"]),
        (rule("tags", Mode::Like, "a'b"), &["1"]),
        (rule("id", Mode::In, "2, 3"), &["2", "3"]),
    ];
    for (condition_rule, expected) in cases {
        let cast = TextCast::for_connection(ConnectionKind::Bigquery, dialect);
        let condition = crate::sql_filter::build_where_with(dialect, cast, &[condition_rule], kind_of).unwrap();
        rig.rerun_table(&condition, "id");
        vl_ok(&mut rig, "the filter");
        assert_eq!(search_cells(&rig, "id"), expected, "{condition} {:?}", rig.log_text());
    }

    // 6. Find Data's statements find the same text.
    {
        use crate::app::find_data::sql::{plan, MatchMode, SearchOptions};
        let described = rig
            .session
            .lock()
            .unwrap()
            .describe_object(&serde_json::json!({ "database": BIGQUERY_PROJECT, "schema": BIGQUERY_DATASET, "object": name }))
            .expect("described");
        let columns = serde_json::from_value::<engine_driver_api::sql::TableProperties>(described).unwrap().columns;
        ddb_use(&mut rig, sql_tab);
        for (text, mode, expected) in [("IT'S A", MatchMode::Contains, "it's a \\ back"), ("^two\\s+lin", MatchMode::Regex, "two\nlines 🙂")] {
            let options = SearchOptions { text: text.into(), mode, case_sensitive: mode == MatchMode::Regex, ..SearchOptions::default() };
            let planned = plan(ConnectionKind::Bigquery, Some(BIGQUERY_DATASET), &name, &columns, &options).expect("a statement").expect("columns to search");
            run_confirmed(&mut rig, &planned.sql);
            vl_ok(&mut rig, "the search");
            assert_eq!(search_cells(&rig, "name"), [expected], "{}", planned.sql);
        }

        // What the text would read is asked by a session of its own once the editor rests; a text that is refused has no number.
        let editor = rig.app.read_with(rig.visual, |this, _| this.query_editors.by_tab.get(&sql_tab).cloned()).expect("an editor");
        for (text, answered) in [(format!("SELECT name FROM demo.{name}"), true), ("SELECT nope FROM demo.not_there".to_owned(), false)] {
            let typed = text.clone();
            rig.visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value(typed, window, cx)));
            settle(rig.visual);
            rig.visual.executor().advance_clock(Duration::from_millis(700));
            wait_until(rig.visual, "the estimate", |visual| app.read_with(visual, |this, _| this.sql_estimate_asked(sql_tab).as_deref() == Some(text.as_str())));
            let label = rig.app.read_with(rig.visual, |this, _| this.sql_estimate_label(sql_tab));
            eprintln!("{text}: {label:?}");
            assert_eq!(label.is_some(), answered, "{text}: {label:?}");
        }
        ddb_use(&mut rig, tab);
    }

    // 7. Every row copied as INSERT and run again is the same row.
    rig.rerun_table("", "id");
    let insert = rig.app.read_with(rig.visual, |this, _| {
        let grid = this.grid(tab);
        let range = crate::grid::CellRange {
            start: CellPosition { row: 0, column: 0 },
            end: CellPosition { row: grid.row_count() - 1, column: grid.column_count() - 1 },
        };
        this.collect_copy_context_rows(tab, range, usize::MAX, false).and_then(|data| data.format(crate::app::results::copy::CopyFormat::SqlInsert))
    });
    let insert = insert.expect("an INSERT of the page");
    raw_sql(&rig, &format!("DELETE FROM demo.{name} WHERE true"));
    raw_sql(&rig, insert.trim_end().trim_end_matches(';'));
    rig.rerun_table("", "id");
    assert_eq!(bigquery_cells(&rig), loaded, "{insert}");

    // 8. A table with no primary key takes a new row, and refuses a change of one.
    // (No NUMERIC: the emulator reads a parameter of that type as a STRING.)
    rig.stage_insert(r#"{"id":100,"name":"new 'row' \\","score":0.25}"#);
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(dt_select(&rig.session, &format!("SELECT name FROM demo.{name} WHERE id = 100")), "new 'row' \\");
    rig.rerun_table("", "id");
    let column = ca_column(&mut rig, "name");
    rig.app.update_in(rig.visual, |this, window, cx| this.begin_inline_edit(tab, 0, column, window, cx));
    settle(rig.visual);
    assert_eq!(rig.editing(), None, "no key names the row");
    let why = rig.detail_error();
    eprintln!("a table without a key: {why:?}");
    assert!(why.as_deref().is_some_and(|why| why.contains("primary key")), "{why:?}");
}

/// BigQuery itself, signed in with this computer's gcloud (`gcloud auth application-default login`). Only public data is read,
/// so a project without billing is enough:
///
///   TABLEX_BIGQUERY_PROJECT=<project> cargo test -p tablex-gpui live_verify_bigquery_itself -- --ignored --nocapture
#[gpui::test]
#[ignore = "needs TABLEX_BIGQUERY_PROJECT and this computer's gcloud sign-in"]
fn live_verify_bigquery_itself(cx: &mut TestAppContext) {
    use crate::sql_filter::{SqlFilterConjunction as Join, SqlFilterMode as Mode, SqlFilterRule, TextCast};
    const PUBLIC: &str = "bigquery-public-data";
    let Some(project) = vc_uri("TABLEX_BIGQUERY_PROJECT") else { return };
    let mut rig = bigquery_rig(cx, &format!("bigquery://{project}?projects={PUBLIC}"));
    let key = rig.key.clone();
    let dialect = crate::sql_table::SqlDialect::BIGQUERY;

    // 1. The tree, down to the columns of a public table.
    rig.expand(&connection_node(&key));
    assert_eq!(rig.tree_children(&connection_node(&key)), [project.as_str(), PUBLIC]);
    rig.expand(&database_node(&key, PUBLIC));
    let datasets = rig.tree_children(&database_node(&key, PUBLIC));
    assert!(datasets.len() > 200 && datasets.iter().any(|label| label == "samples"), "{} datasets", datasets.len());
    let node = object_node(&key, PUBLIC, "samples", "shakespeare");
    // Hundreds of datasets are above it: each row is brought into view before it is clicked.
    for id in [schema_node(&key, PUBLIC, "samples"), group_node(&key, PUBLIC, "samples", ObjectGroup::Tables), node.clone()] {
        let index = rig.node_index(&id).expect("a listed row");
        rig.app.update(rig.visual, |this, cx| {
            this.sidebar.scroll.scroll_to_item(index, gpui::ScrollStrategy::Top);
            this.notify_chrome(cx);
        });
        settle(rig.visual);
        rig.expand(&id);
    }
    assert_eq!(rig.tree_children(&node), ["Columns", "Constraints", "Foreign Keys"]);

    // 2. Its rows, by pages, sorted and filtered.
    rig.app.update(rig.visual, |this, cx| this.open_sql_object_tab("shakespeare", &key, PUBLIC, "samples", "shakespeare", cx));
    let app = rig.app.clone();
    wait_until(rig.visual, "the table tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == "shakespeare")));
    rig.tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().expect("a tab").id);
    let tab = rig.tab;
    ddb_wait(&mut rig, "the table rows");
    rig.wait_structure();
    let statement = rig.app.read_with(rig.visual, |this, _| this.sql_table_statement(this.workspace.tab(tab).unwrap())).unwrap();
    eprintln!("{statement}: {} rows", rig.rows());
    // The project goes beside the statement, not in it.
    assert_eq!((statement.as_str(), rig.rows()), ("SELECT * FROM `samples`.`shakespeare`", 200));
    rig.set_page_size(3);
    rig.rerun_table("", "word_count DESC, word");
    let first = search_cells(&rig, "word_count");
    ddb_page(&mut rig, true);
    let second = search_cells(&rig, "word_count");
    eprintln!("{first:?} then {second:?}");
    assert!(first.len() == 3 && second.len() == 3 && first != second);
    rig.set_page_size(100);
    let structure = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().structure_columns.clone());
    let kind_of = |column: &str| crate::app::results::sql_filter::column_kind_of(structure.iter().find(|candidate| candidate.name == column).map(|column| column.data_type.as_str()));
    for (column, mode, value) in [("word", Mode::Equals, "Hamlet"), ("word", Mode::Like, "o'er"), ("word", Mode::Like, "_"), ("word", Mode::BeginsWith, "Ham"), ("word_count", Mode::In, "900, 995"), ("word_count", Mode::Like, "99")] {
        let rule = SqlFilterRule { column: column.into(), mode, value: value.into(), conjunction: Join::And, ..SqlFilterRule::default() };
        let condition = crate::sql_filter::build_where_with(dialect, TextCast::for_connection(ConnectionKind::Bigquery, dialect), &[rule], kind_of).unwrap();
        rig.rerun_table(&condition, "word");
        vl_ok(&mut rig, "the filter");
        let cells = search_cells(&rig, column);
        eprintln!("{condition}: {} rows, {:?}", cells.len(), cells.iter().take(3).collect::<Vec<_>>());
        // No word of the plays has an underscore: were the escape not read, every word would be found.
        assert_eq!(cells.is_empty(), value == "_", "{condition}");
    }

    // 3. Nothing of the other project is edited.
    rig.rerun_table("", "word");
    let column = ca_column(&mut rig, "word");
    rig.app.update_in(rig.visual, |this, window, cx| this.begin_inline_edit(tab, 0, column, window, cx));
    settle(rig.visual);
    assert_eq!(rig.editing(), None);
    eprintln!("an edit there: {:?}", rig.detail_error());

    // 4. A query tab: a result, a mistake, and what the text would read.
    let sql_tab = rig.app.update(rig.visual, |this, _| this.workspace.open_query_tab_with_metadata("other", TabMetadata { connection_id: key.clone(), ..Default::default() }));
    ddb_use(&mut rig, sql_tab);
    let text = format!("SELECT corpus, SUM(word_count) AS words FROM `{PUBLIC}`.samples.shakespeare GROUP BY corpus ORDER BY words DESC");
    run_confirmed(&mut rig, &text);
    vl_ok(&mut rig, "the query");
    assert_eq!(search_cells(&rig, "corpus")[0], "hamlet");
    rig.set_page_size(100);
    rig.run("SELECT n FROM UNNEST(GENERATE_ARRAY(1, 250)) AS n ORDER BY n");
    rig.scroll_through_250_rows();
    let editor = rig.app.read_with(rig.visual, |this, _| this.query_editors.by_tab.get(&sql_tab).cloned()).expect("an editor");
    let typed = format!("SELECT word FROM `{PUBLIC}`.samples.shakespeare");
    let asked = typed.clone();
    rig.visual.update(|window, cx| editor.update(cx, |state, cx| state.set_value(asked, window, cx)));
    settle(rig.visual);
    rig.visual.executor().advance_clock(Duration::from_millis(700));
    wait_until(rig.visual, "the estimate", |visual| app.read_with(visual, |this, _| this.sql_estimate_asked(sql_tab).as_deref() == Some(typed.as_str())));
    let label = rig.app.read_with(rig.visual, |this, _| this.sql_estimate_label(sql_tab));
    eprintln!("the estimate: {label:?}");
    assert!(label.is_some());
}
