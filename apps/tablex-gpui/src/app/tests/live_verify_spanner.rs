// Live verification of the Spanner integration of the app, through the REAL driver and the real UI, against the Cloud Spanner
// emulator, once per database dialect. `#[ignore]`d: it needs an emulator of its own that may create and drop databases:
//
//   docker run -d -p 127.0.0.1:9010:9010 -p 127.0.0.1:9020:9020 gcr.io/cloud-spanner-emulator/emulator
//   TABLEX_TEST_SPANNER_ENDPOINT=http://localhost:9020 \
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_verify_spanner
//
// Every database the tests make is named `app-<dialect>-<random>` in `projects/tablex-test/instances/dev`, and is dropped again,
// pass or fail.

const SPANNER_DRIVER: (&str, &str) = ("dbengine-spanner", "");
const SPANNER_INSTANCE: &str = "projects/tablex-test/instances/dev";

/// One request of the emulator's REST API, to make and drop a test's database. `None`: it answered with an error.
fn spanner_api(endpoint: &str, method: &str, path: &str, body: Option<serde_json::Value>) -> Option<serde_json::Value> {
    use std::io::{Read as _, Write as _};
    let address = endpoint.strip_prefix("http://").expect("a plain local endpoint").trim_end_matches('/');
    assert!(address.starts_with("127.0.0.1:") || address.starts_with("localhost:"), "a local emulator only: {address}");
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    let mut stream = std::net::TcpStream::connect(address).expect("the emulator answers");
    // HTTP/1.0: the reply comes whole, not in chunks.
    write!(stream, "{method} /v1/{path} HTTP/1.0\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let (head, body) = reply.split_once("\r\n\r\n").expect("an HTTP reply");
    head.split_whitespace().nth(1).filter(|status| *status == "200")?;
    serde_json::from_str(body).ok()
}

/// A database of one test, dropped when it goes.
struct SpannerDb {
    endpoint: String,
    name: String,
}

impl SpannerDb {
    fn new(endpoint: &str, postgres: bool) -> Self {
        use serde_json::json;
        // Refused when the instance is already there.
        let instance = json!({"instanceId": "dev", "instance": {"config": "projects/tablex-test/instanceConfigs/emulator-config", "displayName": "dev", "nodeCount": 1}});
        spanner_api(endpoint, "POST", "projects/tablex-test/instances", Some(instance));
        let name = format!("app-{}-{}", if postgres { "pg" } else { "gsql" }, &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
        let create = match postgres {
            true => json!({"createStatement": format!("CREATE DATABASE \"{name}\""), "databaseDialect": "POSTGRESQL"}),
            false => json!({"createStatement": format!("CREATE DATABASE `{name}`")}),
        };
        spanner_api(endpoint, "POST", &format!("{SPANNER_INSTANCE}/databases"), Some(create)).unwrap_or_else(|| panic!("create {name}"));
        Self { endpoint: endpoint.to_owned(), name }
    }

    fn uri(&self) -> String {
        format!("spanner://tablex-test/dev/{}?endpoint={}", self.name, self.endpoint)
    }
}

impl Drop for SpannerDb {
    fn drop(&mut self) {
        let (endpoint, path) = (self.endpoint.clone(), format!("{SPANNER_INSTANCE}/databases/{}", self.name));
        let _ = std::panic::catch_unwind(move || spanner_api(&endpoint, "DELETE", &path, None));
    }
}

/// [`nav_rig`], with the dialect of this database as the app's connect records it.
fn spanner_rig<'a>(cx: &'a mut TestAppContext, uri: &str) -> SqlRig<'a> {
    let rig = nav_rig(cx, ConnectionKind::Spanner, SPANNER_DRIVER, uri);
    let dialect = rig.session.lock().unwrap().connection_dialect().cloned();
    let (key, handle) = (rig.key.clone(), rig.handle.clone());
    rig.app.update(rig.visual, |this, _| {
        let capabilities = crate::app::connection_ui::connection_capabilities(handle.capabilities(), dialect);
        this.driver_runtime.capabilities.insert(key.clone(), std::sync::Arc::new(capabilities));
    });
    rig
}

fn spanner_cells(rig: &SqlRig<'_>, columns: &[&str]) -> Vec<Vec<String>> {
    let columns: Vec<Vec<String>> = columns.iter().map(|column| search_cells(rig, column)).collect();
    (0..columns[0].len()).map(|row| columns.iter().map(|column| column[row].clone()).collect()).collect()
}

const SPANNER_COLUMNS: [&str; 7] = ["id", "name", "price", "data", "tags", "made", "score"];

fn spanner_verify(cx: &mut TestAppContext, postgres: bool) {
    use crate::sql_filter::{SqlFilterColumnKind as Kind, SqlFilterConjunction as Join, SqlFilterMode as Mode, SqlFilterRule, TextCast};
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let db = database.name.clone();
    let mut rig = spanner_rig(cx, &database.uri());
    let (key, script_tab) = (rig.key.clone(), rig.tab);
    let dialect = rig.app.read_with(rig.visual, |this, _| this.sql_dialect_for_connection(&key)).expect("a dialect");
    assert_eq!((dialect.google, rig.app.read_with(rig.visual, |this, _| this.spanner_postgres(&key))), (!postgres, postgres));

    // 0. What Test Connection dials: the form's address connects; an emulator that is not there fails it.
    for (endpoint, connects) in [(endpoint.as_str(), true), ("http://127.0.0.1:9", false)] {
        let mut form = ConnectionFormState::new(ConnectionKind::Spanner);
        (form.host, form.spanner_instance, form.database, form.spanner_endpoint) = ("tablex-test".into(), "dev".into(), db.clone(), endpoint.to_owned());
        let dialled = runtime_uri_for_form(&form, None, &Default::default()).expect("the form spells an address");
        let reply = rig.handle.connect(&serde_json::json!({ "uri": dialled.expose_for_test() }).to_string());
        assert_eq!(reply.is_ok(), connects, "{endpoint}: {:?}", reply.err());
    }

    // 1. One script with schema and data statements, run from the editor. Row 1 holds a quote and a backslash.
    let script = if postgres {
        r#"CREATE TABLE items (id bigint PRIMARY KEY, name character varying, price numeric, data bytea, tags character varying[], made timestamptz, score double precision);
CREATE VIEW item_names SQL SECURITY INVOKER AS SELECT items.name FROM items;
INSERT INTO items (id, name, price, data, tags, made, score) VALUES
  (1, 'it''s a \ back', 1.50, '\x00ff'::bytea, ARRAY['a', 'a''b'], '2024-01-31T10:00:00Z', 1.5),
  (2, '%x_', 123456789012345678901234567.123456789, '\x'::bytea, '{}', '2024-02-01T00:00:00.5Z', 'NaN'),
  (3, NULL, NULL, NULL, NULL, NULL, NULL),
  (4, 'NULL', 0, NULL, ARRAY[NULL, 'b'], NULL, '-inf'),
  (5, '', -1, NULL, NULL, NULL, 0),
  (6, 'two
lines 🙂', 2, NULL, NULL, NULL, 2),
  (7, 'zed', 3, NULL, NULL, NULL, 3)"#
    } else {
        r#"CREATE TABLE items (id INT64 NOT NULL, name STRING(MAX), price NUMERIC, data BYTES(MAX), tags ARRAY<STRING(MAX)>, made TIMESTAMP, score FLOAT64) PRIMARY KEY (id);
CREATE VIEW item_names SQL SECURITY INVOKER AS SELECT items.name FROM items;
INSERT INTO items (id, name, price, data, tags, made, score) VALUES
  (1, 'it\'s a \\ back', NUMERIC '1.50', FROM_HEX('00ff'), ['a', 'a\'b'], '2024-01-31T10:00:00Z', 1.5),
  (2, '%x_', NUMERIC '123456789012345678901234567.123456789', FROM_HEX(''), [], '2024-02-01T00:00:00.5Z', CAST('NaN' AS FLOAT64)),
  (3, NULL, NULL, NULL, NULL, NULL, NULL),
  (4, 'NULL', 0, NULL, [NULL, 'b'], NULL, CAST('-inf' AS FLOAT64)),
  (5, "", -1, NULL, NULL, NULL, 0),
  (6, 'two\nlines 🙂', 2, NULL, NULL, NULL, 2),
  (7, 'zed', 3, NULL, NULL, NULL, 3)"#
    };
    run_confirmed(&mut rig, script);
    vl_ok(&mut rig, "the script");
    assert!(rig.log().is_empty(), "{:?}", rig.log_text());
    assert_eq!(dt_select(&rig.session, "SELECT count(*) FROM items"), "7", "{:?}", rig.log_text());

    // 2. The navigator. GoogleSQL's default schema has no name.
    let (schema_name, schema_label) = if postgres { ("public", "public") } else { ("", "(default)") };
    rig.expand(&connection_node(&key));
    assert_eq!(rig.tree_children(&connection_node(&key)), std::slice::from_ref(&db));
    rig.expand(&database_node(&key, &db));
    assert!(rig.tree_children(&database_node(&key, &db)).iter().any(|label| label == schema_label), "{:?}", rig.tree_children(&database_node(&key, &db)));
    let schema = schema_node(&key, &db, schema_name);
    rig.expand(&schema);
    let groups = rig.tree_children(&schema);
    assert!(groups.iter().any(|group| group == "Tables") && groups.iter().any(|group| group == "Views"), "{groups:?}");
    rig.expand(&group_node(&key, &db, schema_name, ObjectGroup::Tables));
    let node = object_node(&key, &db, schema_name, "items");
    rig.expand(&node);
    assert_eq!(rig.tree_children(&node), ["Columns", "Indexes", "Constraints", "Foreign Keys"]);

    // 3. A double click on the table opens its rows, under a statement in the database's dialect.
    let index = rig.node_index(&node).expect("the items row");
    let selector: &'static str = Box::leak(format!("sidebar-row-{index}").into_boxed_str());
    let center = rig.visual.debug_bounds(selector).expect("row bounds").center();
    double_click(rig.visual, center);
    let app = rig.app.clone();
    wait_until(rig.visual, "the table tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.collection == "items")));
    rig.tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().expect("a tab").id);
    let tab = rig.tab;
    ddb_wait(&mut rig, "the table rows");
    rig.wait_structure();
    let statement = rig.app.read_with(rig.visual, |this, _| this.sql_table_statement(this.workspace.tab(tab).unwrap())).unwrap();
    assert_eq!(statement, if postgres { "SELECT * FROM \"public\".\"items\"" } else { "SELECT * FROM `items`" });
    assert_eq!(rig.rows(), 7);
    let structure = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().structure_columns.clone());
    assert_eq!(structure.iter().filter(|column| column.primary_key).map(|column| column.name.as_str()).collect::<Vec<_>>(), ["id"]);
    // A query tab of its own for what is typed from here on.
    let sql_tab = rig.app.update(rig.visual, |this, _| this.workspace.open_query_tab_with_metadata("other", TabMetadata { connection_id: key.clone(), ..Default::default() }));
    assert!(sql_tab != tab && script_tab != 0);
    ddb_use(&mut rig, tab);
    rig.rerun_table("", "id");
    let loaded = spanner_cells(&rig, &SPANNER_COLUMNS);
    eprintln!("{loaded:?}");
    assert_eq!(loaded[0][1], "it's a \\ back");
    assert_eq!((loaded[0][2].as_str(), loaded[1][2].as_str()), (if postgres { "1.50" } else { "1.5" }, "123456789012345678901234567.123456789"));
    assert_eq!(loaded[5][1], "two\nlines 🙂");

    // What Spanner cannot do is not in the menus: a table is not duplicated, and a file goes into an existing table only.
    let (on_table, on_tables) = rig.app.read_with(rig.visual, |this, _| {
        (format!("{:?}", this.object_menu_items(&node)), format!("{:?}", this.object_menu_items(&group_node(&key, &db, schema_name, ObjectGroup::Tables))))
    });
    assert!(on_table.contains("ImportData") && !on_table.contains("DuplicateTable"), "{on_table}");
    assert!(on_tables.contains("NewTable") && !on_tables.contains("ImportData"), "{on_tables}");

    // "Copy SQL" of the tree's row is in the database's dialect, the default schema left out.
    let preview = rig.app.read_with(rig.visual, |this, _| this.preview_sql_of(&node));
    let from = if postgres { "\"public\".\"items\"" } else { "`items`" };
    assert_eq!(preview.as_deref(), Some(format!("SELECT *\nFROM {from}\nLIMIT 200;").as_str()));

    // 4. Pages, forward and back.
    rig.set_page_size(3);
    rig.rerun_table("", "id");
    assert_eq!((search_cells(&rig, "id"), rig.paging()), (vec!["1".to_owned(), "2".into(), "3".into()], (0, true)));
    ddb_page(&mut rig, true);
    assert_eq!(search_cells(&rig, "id"), ["4", "5", "6"]);
    ddb_page(&mut rig, true);
    assert_eq!((search_cells(&rig, "id"), rig.paging()), (vec!["7".to_owned()], (2, false)));
    ddb_page(&mut rig, false);
    assert_eq!(search_cells(&rig, "id"), ["4", "5", "6"]);
    rig.set_page_size(100);

    // 5. The filter builder's conditions.
    let rule = |column: &str, mode: Mode, value: &str| SqlFilterRule { column: column.into(), mode, value: value.into(), conjunction: Join::And, ..SqlFilterRule::default() };
    let kind_of = |column: &str| {
        let data_type = structure.iter().find(|candidate| candidate.name == column).map(|column| column.data_type.as_str());
        match crate::app::results::sql_filter::column_kind_of(data_type) {
            Kind::Temporal if column == "made" => Kind::Instant,
            kind => kind,
        }
    };
    let cases: [(SqlFilterRule, &[&str]); 16] = [
        (rule("name", Mode::Like, "'s a \\"), &["1"]),
        (rule("name", Mode::Equals, "it's a \\ back"), &["1"]),
        (rule("name", Mode::BeginsWith, "%x_"), &["2"]),
        (rule("name", Mode::Equals, "two\nlines 🙂"), &["6"]),
        (rule("name", Mode::IsNull, ""), &["3"]),
        (rule("name", Mode::Equals, "NULL"), &["4"]),
        (rule("price", Mode::Equals, "123456789012345678901234567.123456789"), &["2"]),
        (rule("price", Mode::Like, "4567"), &["2"]),
        (rule("score", Mode::Equals, "1.5"), &["1"]),
        (rule("made", Mode::Equals, "2024-01-31 10:00:00"), &["1"]),
        (rule("made", Mode::BeginsWith, "2024-02"), &["2"]),
        (rule("tags", Mode::Like, "a'b"), &["1"]),
        (rule("tags", Mode::Like, "b"), &["4"]),
        (rule("data", Mode::IsNotNull, ""), &["1", "2"]),
        (rule("id", Mode::In, "2, 3"), &["2", "3"]),
        (rule("id", Mode::NotBetween, ""), &["1", "7"]),
    ];
    for (mut condition_rule, expected) in cases {
        if condition_rule.mode == Mode::NotBetween {
            (condition_rule.value, condition_rule.end_value) = ("2".into(), "6".into());
        }
        let cast = TextCast::for_connection(ConnectionKind::Spanner, dialect);
        let condition = crate::sql_filter::build_where_with(dialect, cast, &[condition_rule], kind_of).unwrap();
        rig.rerun_table(&condition, "id");
        vl_ok(&mut rig, "the filter");
        assert_eq!(search_cells(&rig, "id"), expected, "{condition} {:?}", rig.log_text());
    }
    rig.rerun_table("", "name DESC, id");
    // GoogleSQL puts NULL below every value, the PostgreSQL dialect above.
    assert_eq!(search_cells(&rig, "id")[0], if postgres { "3" } else { "7" }, "sorted by the database");

    // 6. Find Data's statements find the same text, with quotes and backslashes in it.
    {
        use crate::app::find_data::sql::{plan, MatchMode, SearchOptions};
        let described = rig
            .session
            .lock()
            .unwrap()
            .describe_object(&serde_json::json!({ "database": db, "schema": schema_name, "object": "items" }))
            .expect("described");
        let columns = serde_json::from_value::<engine_driver_api::sql::TableProperties>(described).unwrap().columns;
        let searches: [(&str, MatchMode, bool, &[&str]); 8] = [
            ("IT'S A \\", MatchMode::Contains, false, &["1"]),
            ("it's a \\ back", MatchMode::StartsWith, true, &["1"]),
            ("%x_", MatchMode::Contains, true, &["2"]),
            ("back", MatchMode::WholeWord, false, &["1"]),
            ("^two\\s+lin", MatchMode::Regex, true, &["6"]),
            ("ZE", MatchMode::Contains, false, &["7"]),
            ("123456789012345678901234567.123456789", MatchMode::Contains, true, &["2"]),
            ("-1", MatchMode::Contains, true, &["5"]),
        ];
        ddb_use(&mut rig, sql_tab);
        for (text, mode, case_sensitive, expected) in searches {
            let options = SearchOptions { text: text.into(), mode, case_sensitive, spanner_postgres: postgres, ..SearchOptions::default() };
            let qualifier = Some(schema_name).filter(|schema| !schema.is_empty());
            let planned = plan(ConnectionKind::Spanner, qualifier, "items", &columns, &options).expect("a statement").expect("columns to search");
            run_confirmed(&mut rig, &planned.sql);
            vl_ok(&mut rig, "the search");
            let mut found = search_cells(&rig, "id");
            found.sort();
            assert_eq!(found, expected, "{}", planned.sql);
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
    raw_sql(&rig, "DELETE FROM items WHERE true");
    raw_sql(&rig, insert.trim_end().trim_end_matches(';'));
    rig.rerun_table("", "id");
    assert_eq!(spanner_cells(&rig, &SPANNER_COLUMNS), loaded, "{insert}");

    // 8. Staged edits, an insert and a delete go out as one change.
    let column = |name: &str, rig: &mut SqlRig<'_>| ca_column(rig, name);
    let (name, price, data, tags, stamp, score) = (column("name", &mut rig), column("price", &mut rig), column("data", &mut rig), column("tags", &mut rig), column("made", &mut rig), column("score", &mut rig));
    rig.edit_cell(0, name, "o'k \\ 🙂");
    rig.edit_cell(0, price, "99999999999999999999999999999.999999999");
    rig.edit_cell(0, data, "0x0102");
    rig.edit_cell(0, tags, "[\"z\",null,\"y'\\\\\"]");
    rig.edit_cell(0, stamp, "2024-03-01T12:30:00.123456789Z");
    rig.edit_cell(0, score, "NaN");
    rig.delete_row(1);
    rig.stage_insert(r#"{"id":100,"name":"new 'row' \\","price":"0.000000001"}"#);
    assert_eq!(rig.staged(), (6, 2), "{:?}", rig.detail_error());
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(rig.staged(), (0, 0), "{:?}", rig.log_text());
    rig.rerun_table("", "id");
    let changed = spanner_cells(&rig, &SPANNER_COLUMNS);
    assert_eq!(search_cells(&rig, "id"), ["1", "3", "4", "5", "6", "7", "100"]);
    assert_eq!(changed[0][1..3], ["o'k \\ 🙂", "99999999999999999999999999999.999999999"]);
    assert_eq!(dt_select(&rig.session, "SELECT count(*) FROM items WHERE id = 1 AND score != score"), if postgres { "0" } else { "1" });
    assert_eq!(changed[0][6], "NaN");
    assert!(changed[0][5].starts_with("2024-03-01") && changed[0][5].contains("12:30:00.123456"), "{}", changed[0][5]);
    assert_eq!(changed[0][3].to_ascii_lowercase().trim_start_matches("0x").trim_start_matches("\\x"), "0102");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&changed[0][4]).unwrap(), serde_json::json!(["z", null, "y'\\"]), "{}", changed[0][4]);
    assert_eq!(changed[6][1..3], ["new 'row' \\", "0.000000001"]);

    // Several rows cannot be copied at once, their keys being typed by hand; one row is, through the draft dialog.
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(900.0)));
    settle(rig.visual);
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 1);
    mr_right_click(rig.visual, 0, name);
    let (reason, update) = mr_clone_blocked(&app, rig.visual).expect("several rows need their keys typed");
    assert!(reason.contains("needs its own id") && !update, "{reason}");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    mr_select_rows(&app, rig.visual, 6, 6);
    mr_right_click(rig.visual, 6, name);
    mr_click(rig.visual, "grid-menu-clone");
    assert!(ddb_type_first(&mut rig, "\"id\": 200"), "{:?}", rig.detail_error());
    ddb_apply(&mut rig);
    assert_eq!(rig.detail_error(), None, "{:?}", rig.log_text());
    assert_eq!(dt_select(&rig.session, "SELECT name, price FROM items WHERE id = 200"), "new 'row' \\|0.000000001");
    raw_sql(&rig, "DELETE FROM items WHERE id = 200");
    rig.rerun_table("", "id");

    // 9. A row that is gone is not written over: the edit stays staged.
    raw_sql(&rig, "DELETE FROM items WHERE id = 3");
    rig.edit_cell(1, name, "gone");
    ddb_apply(&mut rig);
    let error = rig.detail_error().unwrap_or_default();
    assert!(error.contains("no row has this key"), "{error}; {:?}", rig.log_text());
    assert_eq!(rig.staged().0, 1, "still staged");
    assert_eq!(dt_select(&rig.session, "SELECT count(*) FROM items WHERE id = 3"), "0");
    ddb_discard(&mut rig);

    // 10. EXPLAIN: the emulator has no query plan, and its sentence is shown.
    rig.tab = sql_tab;
    rig.app.update(rig.visual, |this, cx| {
        this.activate_tab_ui(sql_tab, cx);
        this.workspace.tab_mut(sql_tab).unwrap().sql = "SELECT * FROM items".into();
        this.explain_tab_query(sql_tab, engine_plan::ExplainMode::Estimate, cx);
    });
    rig.wait_status("the explain run", |status| matches!(status, crate::query::QueryStatus::Failed(_)));
    assert!(matches!(rig.status(), crate::query::QueryStatus::Failed(ref message) if message.contains("no query plan")), "{:?}", rig.status());

    // 11. Each "New ..." template runs, its placeholders filled in.
    {
        use crate::app::object_actions::create_templates::{offered, template, Level};
        let dialect = rig.app.read_with(rig.visual, |this, _| this.sql_dialect_for_connection(&key)).unwrap();
        let logged = rig.log().len();
        for create in offered(ConnectionKind::Spanner, Level::Namespace).into_iter().chain(offered(ConnectionKind::Spanner, Level::Table)) {
            let text = template(ConnectionKind::Spanner, dialect, create, Some(schema_name), Some("items")).expect("a template").expect("plain names").text;
            let text = text.replace("table_name", "items").replace("column_name", "id").replace("referenced_table", "items").replace("referenced_column", "id").replace("parent_key", "id");
            run_confirmed(&mut rig, &text);
            vl_ok(&mut rig, "the template");
            assert_eq!(rig.log().len(), logged, "{text}: {:?}", rig.log_text());
        }
    }

    // The types a data transfer gives a new table are types this dialect has.
    {
        use crate::app::data_transfer::typemap::{render, spanner_type, Family};
        let families = [
            Family::Integer { bits: 64, unsigned: false },
            Family::Integer { bits: 64, unsigned: true },
            Family::Decimal { precision: None, scale: None },
            Family::Float { double: false },
            Family::Float { double: true },
            Family::Boolean,
            Family::Date,
            Family::Timestamp { zoned: true },
            Family::Text { length: Some(12), fixed: false },
            Family::Text { length: None, fixed: false },
            Family::Binary,
            Family::Json,
            Family::Uuid,
        ];
        let columns: Vec<String> = families
            .into_iter()
            .enumerate()
            .map(|(index, family)| {
                let data_type = render(family, ConnectionKind::Spanner);
                format!("c{index} {}", if postgres { spanner_type(&data_type, true).expect("a type of both dialects") } else { data_type })
            })
            .collect();
        let columns = columns.join(", ");
        let create = if postgres { format!("CREATE TABLE typed ({columns}, PRIMARY KEY (c0))") } else { format!("CREATE TABLE typed ({columns}) PRIMARY KEY (c0)") };
        run_confirmed(&mut rig, &create);
        vl_ok(&mut rig, "the typed table");
        assert_eq!(dt_select(&rig.session, "SELECT count(*) FROM typed"), "0", "{create}");
    }

    // 12. A read-only connection refuses a write before it is sent.
    let rows = dt_select(&rig.session, "SELECT count(*) FROM items");
    let app = rig.app.clone();
    publish_types(&app, rig.visual, false);
    rig.give_profile(typed("replica"));
    for write in ["DELETE FROM items WHERE id = 1", "SELECT 1; UPDATE items SET name = 'no' WHERE true", "DROP VIEW item_names"] {
        rig.run(write);
        settle(rig.visual);
        assert!(matches!(rig.status(), crate::query::QueryStatus::Failed(ref message) if message.contains("read-only")), "{write}: {:?}", rig.status());
    }
    assert_eq!(dt_select(&rig.session, "SELECT count(*) FROM items"), rows);

    // 13. A table tab run while disconnected connects first, and its statement is in the dialect that connect reports.
    let store_dir = spanner_install_and_disconnect(&mut rig);
    ddb_use(&mut rig, tab);
    rig.rerun_table("", "id");
    assert_eq!((rig.rows().to_string(), rig.app.read_with(rig.visual, |this, _| this.spanner_postgres(&key))), (rows, postgres), "{:?}", rig.log_text());
    let _ = std::fs::remove_dir_all(store_dir);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_googlesql(cx: &mut TestAppContext) {
    spanner_verify(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_postgresql(cx: &mut TestAppContext) {
    spanner_verify(cx, true);
}

/// A second Spanner connection beside the rig's, with its database's dialect recorded as the app's connect does.
fn spanner_add(rig: &mut SqlRig<'_>, uri: &str, name: &str) -> (String, std::sync::Arc<engine_driver_host::SharedDriverSession>) {
    let (key, session) = dt_add_connection(rig, ConnectionKind::Spanner, SPANNER_DRIVER, uri, name);
    let dialect = session.lock().unwrap().connection_dialect().cloned();
    let (handle, wanted) = (rig.handle.clone(), key.clone());
    rig.app.update(rig.visual, |this, _| {
        let capabilities = crate::app::connection_ui::connection_capabilities(handle.capabilities(), dialect);
        this.driver_runtime.capabilities.insert(wanted, std::sync::Arc::new(capabilities));
    });
    (key, session)
}

/// The wizard on the table `table` of the connection `key`.
fn spanner_transfer(rig: &mut SqlRig<'_>, key: &str, database: &str, schema: &str, table: &str) {
    let source = crate::app::structure_edit::apply::TableOrigin { connection: key.into(), database: database.into(), schema: schema.into(), object: table.into() };
    dt_live_open(rig, source, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_transfers_a_new_table_across_dialects_both_ways(cx: &mut TestAppContext) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let (google, pg) = (SpannerDb::new(&endpoint, false), SpannerDb::new(&endpoint, true));
    let mut rig = spanner_rig(cx, &google.uri());
    let (google_key, google_session) = (rig.key.clone(), rig.session.clone());
    let (pg_key, pg_session) = spanner_add(&mut rig, &pg.uri(), "the postgres one");
    raw_sql(&rig, "CREATE TABLE src (id INT64 NOT NULL, tk TOKENLIST AS (TOKENIZE_FULLTEXT(s)) HIDDEN, s STRING(MAX), s12 STRING(12), b BYTES(MAX), ok BOOL, f FLOAT64, f32 FLOAT32, n NUMERIC, d DATE, ts TIMESTAMP, j JSON, a ARRAY<STRING(MAX)>, ai ARRAY<INT64>, u UUID) PRIMARY KEY (id)");
    raw_sql(
        &rig,
        "INSERT INTO src (id, s, s12, b, ok, f, f32, n, d, ts, j, a, ai, u) VALUES \
         (1, 'it\\'s a \\\\ back\\nline 🙂', 'twelve chars', FROM_HEX('00ff10'), true, 1.5, 2.25, NUMERIC '12345678901234567890123456789.123456789', '2024-02-29', '2024-02-29T13:14:15.123456789Z', JSON '{\"k\":[1,2]}', ['a', NULL, ''], [9223372036854775807, NULL], CAST('123e4567-e89b-12d3-a456-426614174000' AS UUID)), \
         (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL), \
         (3, '', '', FROM_HEX(''), false, CAST('NaN' AS FLOAT64), 0, -0.000000001, '0001-01-01', '0001-01-01T00:00:00Z', JSON '[]', [], [], CAST('00000000-0000-0000-0000-000000000000' AS UUID))",
    );
    let original = dt_select(&google_session, "SELECT * FROM src ORDER BY id");

    for (key, database) in [(&google_key, &google.name), (&pg_key, &pg.name)] {
        rig.expand(&connection_node(key));
        rig.expand(&database_node(key, database));
    }
    rig.expand(&schema_node(&google_key, &google.name, ""));
    rig.expand(&schema_node(&pg_key, &pg.name, "public"));

    // GoogleSQL -> PostgreSQL. A TOKENLIST has no counterpart: said before anything is created.
    spanner_transfer(&mut rig, &google_key, &google.name, "", "src");
    dt_choose_target(&mut rig, 1, &format!("{}.public", pg.name));
    dt_next(&mut rig);
    dt_wait(&mut rig, "the columns", |s| s.jobs.len() == 1 && s.jobs[0].columns.is_some() && s.jobs[0].exists == Some(false));
    let job = &dt_snapshot(&rig.app, rig.visual).jobs[0];
    let types: Vec<(&str, &str)> = job.new_columns.iter().map(|(_, name, data_type, _)| (name.as_str(), data_type.as_str())).collect();
    assert_eq!(
        types,
        [("id", "bigint"), ("tk", ""), ("s", "character varying"), ("s12", "character varying(12)"), ("b", "bytea"), ("ok", "boolean"), ("f", "double precision"), ("f32", "real"), ("n", "numeric"), ("d", "date"), ("ts", "timestamptz"), ("j", "jsonb"), ("a", "character varying[]"), ("ai", "bigint[]"), ("u", "uuid")]
    );
    dt_next(&mut rig);
    rig.click("transfer-start");
    let message = dt_snapshot(&rig.app, rig.visual).message.unwrap_or_default();
    assert!(message.contains("tk") && message.contains("TOKENLIST") && message.contains("Nothing was created"), "{message}");
    assert!(rig.visual.debug_bounds("changes-subject").is_none(), "no review was opened");
    assert_eq!(dt_select(&pg_session, "SELECT count(*) FROM information_schema.tables WHERE table_name = 'src'"), "0");
    // The column is left out, on the mapping step.
    rig.click("transfer-back");
    rig.click("transfer-include-1");
    dt_next(&mut rig);
    let report = dt_run(&mut rig);
    assert_eq!((report.outcome.clone(), dt_rows(&report)), (DtTransfer::Completed, vec![(3, 3)]), "{:?}", rig.log_text());
    let copied = dt_select(&pg_session, "SELECT * FROM src ORDER BY id");
    assert_eq!(spanner_same_values(&copied), spanner_same_values(&original), "{copied}\n{original}");
    dt_close(&mut rig);

    // PostgreSQL -> GoogleSQL, into a table of another name.
    spanner_transfer(&mut rig, &pg_key, &pg.name, "public", "src");
    dt_next(&mut rig);
    di_choose(&mut rig, "transfer-target-connection", -1);
    dt_next(&mut rig);
    dt_wait(&mut rig, "the columns", |s| s.jobs.len() == 1 && s.jobs[0].columns.is_some());
    assert_eq!(dt_snapshot(&rig.app, rig.visual).target.connection, google_key);
    oa_type(rig.visual, "transfer-job-name", "back");
    rig.visual.simulate_keystrokes("enter");
    dt_wait(&mut rig, "the table to be looked for", |s| s.jobs[0].action == "create" && s.jobs[0].exists == Some(false));
    let job = &dt_snapshot(&rig.app, rig.visual).jobs[0];
    let types: Vec<(&str, &str)> = job.new_columns.iter().map(|(_, name, data_type, _)| (name.as_str(), data_type.as_str())).collect();
    assert_eq!(
        types,
        [("id", "INT64"), ("s", "STRING(MAX)"), ("s12", "STRING(12)"), ("b", "BYTES(MAX)"), ("ok", "BOOL"), ("f", "FLOAT64"), ("f32", "FLOAT32"), ("n", "NUMERIC"), ("d", "DATE"), ("ts", "TIMESTAMP"), ("j", "JSON"), ("a", "ARRAY<STRING(MAX)>"), ("ai", "ARRAY<INT64>"), ("u", "UUID")]
    );
    let report = {
        dt_next(&mut rig);
        dt_run(&mut rig)
    };
    assert_eq!((report.outcome.clone(), dt_rows(&report)), (DtTransfer::Completed, vec![(3, 3)]), "{:?}", rig.log_text());
    let back = dt_select(&google_session, "SELECT * FROM back ORDER BY id");
    assert_eq!(spanner_same_values(&back), spanner_same_values(&original), "{back}\n{original}");
    dt_close(&mut rig);
}

/// The rows of [`dt_select`] without the spaces the PostgreSQL dialect's `jsonb` puts in its text.
fn spanner_same_values(rows: &str) -> String {
    rows.replace("\": ", "\":").replace(", ", ",")
}

/// Opens the table tab of `table` and waits for its keys (the grid's cell menu and related rows ask for them).
fn spanner_open(rig: &mut SqlRig<'_>, database: &str, schema: &str, table: &str) {
    rig.open_table_in(database, Some(schema), table);
    let (app, tab) = (rig.app.clone(), rig.tab);
    wait_until(rig.visual, "the table's keys", |visual| app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().columns_panel.props.data.is_some()));
}

fn spanner_edits_beside_server_columns(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let mut rig = spanner_rig(cx, &database.uri());
    let schema = if postgres { "public" } else { "" };
    if postgres {
        raw_sql(&rig, "CREATE TABLE g (id bigint PRIMARY KEY, name text, doubled bigint GENERATED ALWAYS AS (id * 2) STORED, updated spanner.commit_timestamp, seq bigint GENERATED BY DEFAULT AS IDENTITY (BIT_REVERSED_POSITIVE), note text DEFAULT 'n')");
        raw_sql(&rig, "INSERT INTO g (id, name, updated) VALUES (1, 'a', SPANNER.PENDING_COMMIT_TIMESTAMP())");
        raw_sql(&rig, "INSERT INTO g (id, name, updated) VALUES (2, 'b', '2024-01-01T00:00:00Z')");
    } else {
        raw_sql(&rig, "CREATE TABLE g (id INT64 NOT NULL, name STRING(MAX), doubled INT64 AS (id * 2) STORED, updated TIMESTAMP OPTIONS (allow_commit_timestamp = true), seq INT64 GENERATED BY DEFAULT AS IDENTITY (BIT_REVERSED_POSITIVE), note STRING(MAX) DEFAULT ('n')) PRIMARY KEY (id)");
        raw_sql(&rig, "INSERT INTO g (id, name, updated) VALUES (1, 'a', PENDING_COMMIT_TIMESTAMP())");
        raw_sql(&rig, "INSERT INTO g (id, name, updated) VALUES (2, 'b', '2024-01-01T00:00:00Z')");
    }
    let db = database.name.clone();
    spanner_open(&mut rig, &db, schema, "g");
    rig.rerun_table("", "id");
    let columns = ["id", "name", "doubled", "updated"];
    let before = spanner_cells(&rig, &columns);
    assert_eq!((before[0][2].as_str(), before[1][2].as_str()), ("2", "4"));
    let (name, doubled, updated) = (ca_column(&mut rig, "name"), ca_column(&mut rig, "doubled"), ca_column(&mut rig, "updated"));

    // An edit of another column leaves what the server filled as it was.
    rig.edit_cell(0, name, "renamed");
    ddb_apply(&mut rig);
    assert_eq!((rig.detail_error(), rig.staged()), (None, (0, 0)), "{:?}", rig.log_text());
    rig.rerun_table("", "id");
    let after = spanner_cells(&rig, &columns);
    assert_eq!(after[0], ["1", "renamed", "2", before[0][3].as_str()]);

    // A commit-timestamp column takes a written time.
    rig.edit_cell(1, updated, "2024-05-05T06:07:08Z");
    ddb_apply(&mut rig);
    assert_eq!((rig.detail_error(), rig.staged()), (None, (0, 0)), "{:?}", rig.log_text());
    rig.rerun_table("", "id");
    assert!(spanner_cells(&rig, &columns)[1][3].starts_with("2024-05-05"), "{:?}", spanner_cells(&rig, &columns));

    // A new row leaves the generated column to the server.
    rig.stage_insert(r#"{"id":3,"name":"c"}"#);
    ddb_apply(&mut rig);
    assert_eq!((rig.detail_error(), rig.staged()), (None, (0, 0)), "{:?}", rig.log_text());
    rig.rerun_table("", "id");
    assert_eq!(spanner_cells(&rig, &columns)[2][2], "6");

    // A generated column is read-only in the grid; an identity column and one with a default are not.
    let (tab, seq, note) = (rig.tab, ca_column(&mut rig, "seq"), ca_column(&mut rig, "note"));
    let reasons = rig.app.read_with(rig.visual, |this, _| [doubled, seq, note, name].map(|column| this.sql_column_read_only_reason(tab, column)));
    assert_eq!(reasons, [Some(crate::app::results::editing::GENERATED_REASON), None, None, None]);
    assert_eq!(dt_select(&rig.session, "SELECT doubled FROM g WHERE id = 1"), "2");
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_edits_beside_server_columns_googlesql(cx: &mut TestAppContext) {
    spanner_edits_beside_server_columns(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_edits_beside_server_columns_postgresql(cx: &mut TestAppContext) {
    spanner_edits_beside_server_columns(cx, true);
}

/// Follows the one link of the cell at `row` of `column` in one direction: checks its label, opens it and returns the ids of
/// the rows it leads to.
fn spanner_follow(rig: &mut SqlRig<'_>, row: usize, column: &str, referencing: bool, label: &str) -> Vec<String> {
    let column = ca_column(rig, column);
    let tab = rig.tab;
    let (shown, jump) = rig.app.read_with(rig.visual, |this, _| {
        let menu = this.fk_menu(tab, CellPosition { row, column }).expect("a key on the column");
        let mut entries = if referencing { menu.referencing } else { menu.referenced };
        assert_eq!(entries.len(), 1);
        let entry = entries.remove(0);
        (entry.label, entry.jump.unwrap_or_else(|blocked| panic!("{blocked:?}")))
    });
    assert!(shown.contains(label) && !shown.contains(" .") && !shown.starts_with('.'), "{shown} does not name {label}");
    rig.app.update_in(rig.visual, |this, window, cx| this.open_found_row(&jump.namespace, &jump.table, &jump.filter, window, cx));
    settle(rig.visual);
    rig.tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().expect("a tab").id);
    let (app, tab, table) = (rig.app.clone(), rig.tab, jump.table.clone());
    wait_until(rig.visual, "the followed rows and their keys", |visual| {
        app.read_with(visual, |this, _| {
            let runtime = this.workspace.runtime(tab).unwrap();
            this.workspace.tab(tab).is_some_and(|tab| tab.collection == table) && matches!(runtime.query.status(), crate::query::QueryStatus::Ready { .. }) && runtime.columns_panel.props.data.is_some()
        })
    });
    settle(rig.visual);
    let mut ids = search_cells(rig, "id");
    ids.sort();
    ids
}

fn spanner_related_rows(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let mut rig = spanner_rig(cx, &database.uri());
    let (default, named) = if postgres { ("public.", "public.") } else { ("", "(default).") };
    let primary = |columns: &str| if postgres { format!("({columns}, PRIMARY KEY (id))") } else { format!("({columns}) PRIMARY KEY (id)") };
    let integer = if postgres { "bigint" } else { "INT64" };
    raw_sql(&rig, "CREATE SCHEMA app");
    raw_sql(&rig, &format!("CREATE TABLE p {}", primary(&format!("id {integer} NOT NULL"))));
    // A table of the same name beside the referencing one: the key does not point at it.
    raw_sql(&rig, &format!("CREATE TABLE app.p {}", primary(&format!("id {integer} NOT NULL"))));
    raw_sql(&rig, &format!("CREATE TABLE app.c {}", primary(&format!("id {integer} NOT NULL, p_id {integer}, CONSTRAINT fk_c_p FOREIGN KEY (p_id) REFERENCES {default}p (id)"))));
    raw_sql(&rig, &format!("CREATE TABLE d {}", primary(&format!("id {integer} NOT NULL, c_id {integer}, CONSTRAINT fk_d_c FOREIGN KEY (c_id) REFERENCES app.c (id)"))));
    raw_sql(&rig, "INSERT INTO p (id) VALUES (7), (8)");
    raw_sql(&rig, "INSERT INTO app.c (id, p_id) VALUES (1, 7), (2, 7), (3, 8)");
    raw_sql(&rig, "INSERT INTO d (id, c_id) VALUES (10, 1), (11, 1), (12, 3)");
    let db = database.name.clone();
    spanner_open(&mut rig, &db, "app", "c");
    rig.rerun_table("", "id");

    // From the named schema into the default one and back.
    let to_p = if postgres { "public.p" } else { "(default).p" };
    assert_eq!(spanner_follow(&mut rig, 0, "p_id", false, to_p), ["7"], "the row of the default schema's table");
    assert_eq!(spanner_follow(&mut rig, 0, "id", true, "app.c"), ["1", "2"], "the rows that reference it from the named schema");
    // Rows of the default schema that reference a row of the named one, and the way back.
    let to_d = if postgres { "public.d" } else { "(default).d" };
    let _ = named;
    assert_eq!(spanner_follow(&mut rig, 0, "id", true, to_d), ["10", "11"]);
    assert_eq!(spanner_follow(&mut rig, 0, "c_id", false, "app.c"), ["1"]);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_follows_keys_across_schemas_googlesql(cx: &mut TestAppContext) {
    spanner_related_rows(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_follows_keys_across_schemas_postgresql(cx: &mut TestAppContext) {
    spanner_related_rows(cx, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_cancels_a_running_query_in_both_dialects(cx: &mut TestAppContext) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let (google, pg) = (SpannerDb::new(&endpoint, false), SpannerDb::new(&endpoint, true));
    let mut rig = spanner_rig(cx, &google.uri());
    let (pg_key, pg_session) = spanner_add(&mut rig, &pg.uri(), "the postgres one");
    raw_sql(&rig, "CREATE TABLE n (id INT64 NOT NULL) PRIMARY KEY (id)");
    exec_confirmed(&pg_session, "CREATE TABLE n (id bigint PRIMARY KEY)");
    let values = (0..400).map(|n| format!("({n})")).collect::<Vec<_>>().join(",");
    raw_sql(&rig, &format!("INSERT INTO n (id) VALUES {values}"));
    exec_confirmed(&pg_session, &format!("INSERT INTO n (id) VALUES {values}"));
    let google_tab = rig.tab;
    let pg_tab = rig.app.update(rig.visual, |this, _| this.workspace.open_query_tab_with_metadata("pg", TabMetadata { connection_id: pg_key.clone(), ..Default::default() }));
    for tab in [google_tab, pg_tab] {
        ddb_use(&mut rig, tab);
        // Some 14 seconds on the emulator.
        rig.run("SELECT count(*) FROM n a CROSS JOIN n b CROSS JOIN n c");
        rig.wait_status("the query to run", |status| matches!(status, crate::query::QueryStatus::Running { .. }));
        let app = rig.app.clone();
        wait_until(rig.visual, "the driver to have the query", |visual| app.read_with(visual, |this, _| this.driver_runtime.query_operations.contains_key(&tab)));
        std::thread::sleep(std::time::Duration::from_millis(500));
        let started = std::time::Instant::now();
        rig.app.update(rig.visual, |this, cx| this.cancel_tab_query(tab, cx));
        rig.wait_status("the cancel", |status| !matches!(status, crate::query::QueryStatus::Running { .. }));
        assert_eq!(rig.status(), crate::query::QueryStatus::Cancelled, "{:?}", rig.log_text());
        rig.wait_driver_idle();
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "the driver let go after {:?}", started.elapsed());
        // The session goes on.
        rig.run("SELECT count(*) FROM n");
        rig.wait_status("the next query", |status| matches!(status, crate::query::QueryStatus::Ready { .. } | crate::query::QueryStatus::Failed(_)));
        assert_eq!(search_cells_first(&rig), "400", "{:?}", rig.log_text());
    }
}

fn search_cells_first(rig: &SqlRig<'_>) -> String {
    rig.grid_rows()[0][0].clone()
}

/// 2,000 rows of 51 columns are 102,000 mutations: over what one commit may change, so the load cuts its batches.
#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_transfer_keeps_each_commit_under_the_mutation_limit(cx: &mut TestAppContext) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let (source, target) = (SpannerDb::new(&endpoint, false), SpannerDb::new(&endpoint, false));
    let mut rig = spanner_rig(cx, &source.uri());
    let (target_key, target_session) = spanner_add(&mut rig, &target.uri(), "the target");
    let names: Vec<String> = (0..49).map(|n| format!("c{n}")).collect();
    let columns = names.iter().map(|name| format!("{name} INT64")).collect::<Vec<_>>().join(", ");
    raw_sql(&rig, &format!("CREATE TABLE wide (id INT64 NOT NULL, {columns}) PRIMARY KEY (id)"));
    raw_sql(&rig, &format!("INSERT INTO wide (id, {}) SELECT i, {} FROM UNNEST(GENERATE_ARRAY(1, 2000)) AS i", names.join(", "), vec!["i"; 49].join(", ")));
    // The target stamps each row with its commit's time, which tells the batches apart.
    exec_confirmed(&target_session, &format!("CREATE TABLE wide (id INT64 NOT NULL, {columns}, stamped TIMESTAMP DEFAULT (PENDING_COMMIT_TIMESTAMP()) OPTIONS (allow_commit_timestamp = true)) PRIMARY KEY (id)"));
    exec_confirmed(&target_session, "CREATE INDEX wide_c0 ON wide (c0)");

    let (source_key, source_db) = (rig.key.clone(), source.name.clone());
    for (key, database) in [(&source_key, &source.name), (&target_key, &target.name)] {
        rig.expand(&connection_node(key));
        rig.expand(&database_node(key, database));
        rig.expand(&schema_node(key, database, ""));
    }
    spanner_transfer(&mut rig, &source_key, &source_db, "", "wide");
    dt_choose_target(&mut rig, 1, &target.name);
    dt_next(&mut rig);
    dt_wait(&mut rig, "the target table", |s| s.jobs.len() == 1 && s.jobs[0].target_ready);
    dt_next(&mut rig);
    rig.wait_rendered("transfer-start");
    rig.click("transfer-start");
    // 100,000 values take the emulator longer than one of the rig's waits.
    let begun = std::time::Instant::now();
    while dt_snapshot(&rig.app, rig.visual).report.is_none() && begun.elapsed() < std::time::Duration::from_secs(150) {
        settle(rig.visual);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let snapshot = dt_snapshot(&rig.app, rig.visual);
    eprintln!("the transfer: {:?}, {:?} rows read, {:?} inserted", begun.elapsed(), snapshot.progress_rows, snapshot.progress_inserted);
    let report = snapshot.report.unwrap_or_else(|| panic!("still running: {:?}", rig.log_text()));
    assert_eq!((report.outcome.clone(), dt_rows(&report)), (DtTransfer::Completed, vec![(2000, 2000)]), "{:?}", rig.log_text());
    let batches: Vec<u64> = dt_select(&target_session, "SELECT count(*) FROM wide GROUP BY stamped").lines().map(|line| line.parse().unwrap()).collect();
    assert_eq!(batches.iter().sum::<u64>(), 2000);
    // 51 columns and one index: at most 392 rows a commit, where the wizard's batch size is 2,000.
    assert!(batches.len() >= 6 && batches.iter().all(|rows| *rows <= 392), "{batches:?}");
    dt_close(&mut rig);
}

/// A table keyed by two columns, more rows than a transfer's first page: the second page is read after the first one's last key.
fn spanner_composite_key(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let mut rig = spanner_rig(cx, &database.uri());
    let (key, db, schema) = (rig.key.clone(), database.name.clone(), if postgres { "public" } else { "" });
    if postgres {
        raw_sql(&rig, "CREATE TABLE pairs (a bigint NOT NULL, b text NOT NULL, c bigint, PRIMARY KEY (a, b))");
    } else {
        raw_sql(&rig, "CREATE TABLE pairs (a INT64 NOT NULL, b STRING(MAX) NOT NULL, c INT64) PRIMARY KEY (a, b)");
    }
    // Keys with a quote in them: they are written back as literals in the next page's statement.
    let quote = if postgres { "''" } else { "\\'" };
    let values: Vec<String> = (0..2500).map(|n| format!("({}, 'k{quote}{n:05}', {n})", n / 900)).collect();
    for chunk in values.chunks(500) {
        raw_sql(&rig, &format!("INSERT INTO pairs (a, b, c) VALUES {}", chunk.join(",")));
    }
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, &db));
    rig.expand(&schema_node(&key, &db, schema));

    // Into a new table of the same database.
    spanner_transfer(&mut rig, &key, &db, schema, "pairs");
    dt_next(&mut rig);
    dt_next(&mut rig);
    dt_wait(&mut rig, "the columns", |s| s.jobs.len() == 1 && s.jobs[0].columns.is_some());
    oa_type(rig.visual, "transfer-job-name", "pairs_copy");
    rig.visual.simulate_keystrokes("enter");
    dt_wait(&mut rig, "the table to be looked for", |s| s.jobs[0].action == "create" && s.jobs[0].exists == Some(false));
    dt_next(&mut rig);
    let report = dt_run(&mut rig);
    assert_eq!((report.outcome.clone(), dt_rows(&report)), (DtTransfer::Completed, vec![(2500, 2500)]), "{:?}", rig.log_text());
    assert_eq!(dt_select(&rig.session, "SELECT count(*), sum(c) FROM pairs_copy"), "2500|3123750");
    dt_close(&mut rig);

    // Into a file.
    let folder = tempfile::tempdir().unwrap();
    let source = crate::app::structure_edit::apply::TableOrigin { connection: key.clone(), database: db.clone(), schema: schema.into(), object: "pairs".into() };
    dt_live_open(&mut rig, source, true);
    dt_next(&mut rig);
    oa_type(rig.visual, "transfer-folder", &folder.path().display().to_string());
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    dt_wait(&mut rig, "the columns", |s| s.step == "mapping" && s.jobs.len() == 1 && s.jobs[0].columns.is_some());
    dt_next(&mut rig);
    let report = dt_run(&mut rig);
    assert_eq!((report.outcome.clone(), dt_rows(&report)), (DtTransfer::Completed, vec![(2500, 2500)]), "{:?}", rig.log_text());
    let written = std::fs::read_to_string(folder.path().join("pairs.csv")).expect("the file");
    assert_eq!(written.lines().count(), 2501);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_reads_a_composite_key_past_one_page_googlesql(cx: &mut TestAppContext) {
    spanner_composite_key(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_reads_a_composite_key_past_one_page_postgresql(cx: &mut TestAppContext) {
    spanner_composite_key(cx, true);
}

/// Puts the driver among the installed ones (the app's own connect takes it from there) and closes the connection. The
/// store's folder, to remove at the end.
fn spanner_install_and_disconnect(rig: &mut SqlRig<'_>) -> std::path::PathBuf {
    let store_dir = std::env::temp_dir().join(format!("tablex-spanner-store-{}", uuid::Uuid::new_v4()));
    let store = engine_driver_host::InstalledDriverStore::new(&store_dir);
    let dylib = built_driver(SPANNER_DRIVER.0, SPANNER_DRIVER.1);
    let record = engine_driver_host::InstalledDriverRecord {
        id: "spanner".into(),
        version: "0.0.0-test".into(),
        sha256: driver_sha256(&dylib),
        path: dylib,
        team_id: "TEST".into(),
        installed_at: "2026-12-25T00:00:00Z".into(),
        app_abi_version: 2,
        uri_schemes: vec!["spanner".into()],
        license: "Apache-2.0".into(),
        ..Default::default()
    };
    store.save(record).unwrap();
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| {
        this.driver_ui.store = std::sync::Arc::new(store.clone());
        this.driver_ui.installed = crate::app::drivers::DriverManagerUi::installed_ids(&store);
        this.disconnect_connection(&key, cx);
    });
    settle(rig.visual);
    store_dir
}

/// Runs `sql` from the editor of a disconnected connection, gives its one parameter `value` in the prompt and waits for the
/// statement to have run.
fn spanner_run_with_parameter(rig: &mut SqlRig<'_>, sql: &str, value: &str) {
    rig.run(sql);
    wait_until(rig.visual, "the parameter prompt", |visual| visual.debug_bounds("param-input-name").is_some());
    oa_type(rig.visual, "param-input-name", value);
    rig.click("param-run");
    rig.wait_status("the statement", |status| matches!(status, crate::query::QueryStatus::Ready { .. } | crate::query::QueryStatus::Failed(_)));
}

fn spanner_values_wait_for_the_dialect(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let mut rig = spanner_rig(cx, &database.uri());
    let (key, db, schema) = (rig.key.clone(), database.name.clone(), if postgres { "public" } else { "" });
    if postgres {
        raw_sql(&rig, "CREATE TABLE t (id bigint PRIMARY KEY, name text)");
    } else {
        raw_sql(&rig, "CREATE TABLE t (id INT64 NOT NULL, name STRING(MAX)) PRIMARY KEY (id)");
    }
    raw_sql(&rig, "INSERT INTO t (id, name) VALUES (1, 'a'), (2, 'b'), (3, 'c')");
    // A table tab whose rows stay on screen after the disconnect.
    let sql_tab = rig.tab;
    let table_tab = rig.app.update(rig.visual, |this, _| this.workspace.open_query_tab_with_metadata("t", TabMetadata { connection_id: key.clone(), ..Default::default() }));
    ddb_use(&mut rig, table_tab);
    spanner_open(&mut rig, &db, schema, "t");
    ddb_use(&mut rig, sql_tab);
    let store_dir = spanner_install_and_disconnect(&mut rig);
    assert!(rig.app.read_with(rig.visual, |this, _| this.dialect_unknown(&key)));

    // What is written from the rows on screen waits for the dialect too: no literal is copied, no filter written.
    let (copied, refused) = rig.app.update_in(rig.visual, |this, window, cx| {
        let range = crate::grid::CellRange { start: CellPosition { row: 0, column: 0 }, end: CellPosition { row: 0, column: 1 } };
        let copied = this.collect_copy_context_rows(table_tab, range, usize::MAX, false).and_then(|data| data.format(crate::app::results::copy::CopyFormat::SqlInsert));
        this.apply_sql_filter(table_tab, window, cx);
        (copied, this.workspace.runtime(table_tab).unwrap().sql_table.filter_error.clone())
    });
    assert!(copied.as_ref().is_err_and(|reason| reason.contains("dialect")), "{copied:?}");
    assert!(refused.as_ref().is_some_and(|reason| reason.contains("dialect")), "{refused:?}");
    // The Apply opened the connection: close it again for the run below.
    let app = rig.app.clone();
    wait_until(rig.visual, "the connection", |visual| app.read_with(visual, |this, _| !this.dialect_unknown(&key)));
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);

    // A value that would end a GoogleSQL-escaped string in the PostgreSQL dialect and leave `OR id > 0` behind it.
    spanner_run_with_parameter(&mut rig, "DELETE FROM t WHERE name = :name", "a' OR id > 0 --");
    vl_ok(&mut rig, "the delete");
    rig.run("SELECT count(*) FROM t");
    rig.wait_status("the count", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
    assert_eq!(rig.grid_rows()[0][0], "3", "no row has that name: nothing is deleted");

    // A backslash is stored once, in both dialects.
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    spanner_run_with_parameter(&mut rig, "INSERT INTO t (id, name) VALUES (4, :name)", r"C:\x");
    vl_ok(&mut rig, "the insert");
    rig.run("SELECT name FROM t WHERE id = 4");
    rig.wait_status("the name", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
    assert_eq!(rig.grid_rows()[0][0], r"C:\x");
    let _ = std::fs::remove_dir_all(store_dir);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_writes_no_value_before_the_dialect_is_known_googlesql(cx: &mut TestAppContext) {
    spanner_values_wait_for_the_dialect(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_writes_no_value_before_the_dialect_is_known_postgresql(cx: &mut TestAppContext) {
    spanner_values_wait_for_the_dialect(cx, true);
}

/// A rig on a database with rows 1, 2 and 3 in `t`, whose editor tab holds `script`, with the connection closed: the next run
/// has to open it first. The tab, its editor and the folder to remove at the end.
fn spanner_closed_editor<'a>(cx: &'a mut TestAppContext, database: &SpannerDb, postgres: bool, script: &str) -> (SqlRig<'a>, gpui::Entity<EditorState>, std::path::PathBuf) {
    let mut rig = spanner_rig(cx, &database.uri());
    raw_sql(&rig, if postgres { "CREATE TABLE t (id bigint PRIMARY KEY)" } else { "CREATE TABLE t (id INT64 NOT NULL) PRIMARY KEY (id)" });
    raw_sql(&rig, "INSERT INTO t (id) VALUES (1), (2), (3)");
    let tab = rig.tab;
    let app = rig.app.clone();
    let editor = rig.visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            this.workspace.tab_mut(tab).unwrap().sql = script.into();
            let editor = this.editor_for_tab(tab, window, cx);
            editor.update(cx, |state, cx| state.set_value(script, window, cx));
            editor
        })
    });
    settle(rig.visual);
    let store_dir = spanner_install_and_disconnect(&mut rig);
    (rig, editor, store_dir)
}

fn spanner_cursor_on_line(rig: &mut SqlRig<'_>, editor: &gpui::Entity<EditorState>, line: u32) {
    rig.visual.update(|window, cx| editor.update(cx, |state, cx| state.set_cursor_position(gpui_component::input::Position::new(line, 3), window, cx)));
}

/// Waits for the run that had to open the connection first to end.
fn spanner_wait_run(rig: &mut SqlRig<'_>) {
    rig.wait_status("the run", |status| matches!(status, crate::query::QueryStatus::Ready { .. } | crate::query::QueryStatus::Failed(_) | crate::query::QueryStatus::Cancelled));
}

fn spanner_ids_left(rig: &SqlRig<'_>, key: &str) -> String {
    let session = rig.app.read_with(rig.visual, |this, _| this.driver_runtime.sessions.get(key).cloned()).expect("a session");
    dt_select(&session, "SELECT id FROM t ORDER BY id").replace('\n', ",")
}

fn spanner_runs_what_was_asked(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let script = "DELETE FROM t WHERE id = 1;\nDELETE FROM t WHERE id = 2;";
    let (mut rig, editor, store_dir) = spanner_closed_editor(cx, &database, postgres, script);
    let (key, tab) = (rig.key.clone(), rig.tab);
    rig.app.update(rig.visual, |this, _| {
        let mut settings = (**this.settings).clone();
        settings.editor.run_scope = crate::settings::RunScope::Current;
        *this.settings = std::sync::Arc::new(settings);
    });

    // Run on the first line; the cursor moves to the second while the connection opens.
    spanner_cursor_on_line(&mut rig, &editor, 0);
    rig.app.update(rig.visual, |this, cx| this.run_active_tab_query(cx));
    spanner_cursor_on_line(&mut rig, &editor, 1);
    spanner_wait_run(&mut rig);
    vl_ok(&mut rig, "the delete");
    assert_eq!(spanner_ids_left(&rig, &key), "2,3", "the statement the cursor was on when Run was pressed");

    // Explain is cut the same way.
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    spanner_cursor_on_line(&mut rig, &editor, 1);
    rig.app.update(rig.visual, |this, cx| this.explain_tab_query(tab, engine_plan::ExplainMode::Estimate, cx));
    spanner_cursor_on_line(&mut rig, &editor, 0);
    spanner_wait_run(&mut rig);
    let explained = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().query.failed_run().map(|run| run.sql.clone())).expect("the emulator has no plan");
    assert!(explained.contains("id = 2"), "{explained}");

    // A second press while the first still waits takes its place; the tab's text changed meanwhile is not what was asked.
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    spanner_cursor_on_line(&mut rig, &editor, 0);
    rig.app.update(rig.visual, |this, cx| this.run_active_tab_query(cx));
    spanner_cursor_on_line(&mut rig, &editor, 1);
    rig.app.update(rig.visual, |this, cx| this.run_active_tab_query(cx));
    rig.app.update(rig.visual, |this, _| this.workspace.tab_mut(tab).unwrap().sql = "DELETE FROM t WHERE id = 3".into());
    spanner_wait_run(&mut rig);
    vl_ok(&mut rig, "the second delete");
    assert_eq!(spanner_ids_left(&rig, &key), "3", "the newer press, as it was");

    // An agent's query is not run once its tab was edited: it would be sent as the user's own, not read-only.
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    spanner_cursor_on_line(&mut rig, &editor, 0);
    rig.app.update(rig.visual, |this, cx| {
        let asked = this.workspace.tab(tab).unwrap().sql.clone();
        this.workspace.runtime_mut(tab).unwrap().agent_read_only_text = Some(asked);
        this.run_active_tab_query(cx);
        this.workspace.tab_mut(tab).unwrap().sql = "SELECT 1".into();
    });
    spanner_wait_run(&mut rig);
    assert_eq!(rig.status(), crate::query::QueryStatus::Failed(rust_i18n::t!("app_dialogs.tab_changed_while_connecting").into_owned()));
    assert_eq!(spanner_ids_left(&rig, &key), "3");
    let _ = std::fs::remove_dir_all(store_dir);
}

fn spanner_keeps_the_prompted_statement(cx: &mut TestAppContext, postgres: bool) {
    use crate::app::workspace::RunSpan;
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    // The value is bound as text, which each dialect has to be told to read as a number.
    let script = format!("DELETE FROM t WHERE id > 0;\nSELECT id FROM t WHERE id = CAST(:wanted AS {})", if postgres { "bigint" } else { "INT64" });
    let (mut rig, editor, store_dir) = spanner_closed_editor(cx, &database, postgres, &script);
    let (key, tab) = (rig.key.clone(), rig.tab);
    // Run Selection on the SELECT alone, with "Run executes" set to the whole script.
    let second = script.find("SELECT").unwrap()..script.len();
    rig.visual.update(|_, cx| editor.update(cx, |state, cx| state.set_selected_range(second.clone(), cx)));
    rig.app.update(rig.visual, |this, cx| this.run_tab_span(tab, RunSpan::Selection, cx));
    wait_until(rig.visual, "the parameter prompt", |visual| visual.debug_bounds("param-input-wanted").is_some());
    // The connection closes while the value is typed.
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    oa_type(rig.visual, "param-input-wanted", "2");
    rig.click("param-run");
    // Should the values be asked for again, they are answered again, as a user would: what runs then is checked below.
    std::thread::sleep(std::time::Duration::from_secs(1));
    settle(rig.visual);
    if rig.visual.debug_bounds("param-run").is_some() {
        rig.click("param-run");
    }
    spanner_wait_run(&mut rig);
    vl_ok(&mut rig, "the select");
    assert_eq!(spanner_ids_left(&rig, &key), "1,2,3", "the DELETE was not selected");
    assert_eq!(rig.grid_rows(), [["2".to_owned()]], "the value typed is the value bound");
    let _ = std::fs::remove_dir_all(store_dir);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_runs_what_was_asked_while_connecting_googlesql(cx: &mut TestAppContext) {
    spanner_runs_what_was_asked(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_runs_what_was_asked_while_connecting_postgresql(cx: &mut TestAppContext) {
    spanner_runs_what_was_asked(cx, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_keeps_the_prompted_statement_through_a_reconnect_googlesql(cx: &mut TestAppContext) {
    spanner_keeps_the_prompted_statement(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_keeps_the_prompted_statement_through_a_reconnect_postgresql(cx: &mut TestAppContext) {
    spanner_keeps_the_prompted_statement(cx, true);
}

/// A production connection asks before it runs. The connection closes while the question is open: what was agreed to still runs
/// as one statement, though the `;` inside its string would end it in the other dialect.
#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_runs_the_confirmed_statement_after_a_reconnect_postgresql(cx: &mut TestAppContext) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, true);
    let script = "SELECT $$;DELETE FROM t WHERE id = 1;$$ AS said";
    let (mut rig, _editor, store_dir) = spanner_closed_editor(cx, &database, true, script);
    let (key, tab) = (rig.key.clone(), rig.tab);
    rig.app.update(rig.visual, |this, cx| this.run_active_tab_query(cx));
    spanner_wait_run(&mut rig);
    vl_ok(&mut rig, "the first run, which connects");
    rig.give_profile(typed(PRODUCTION));

    rig.app.update(rig.visual, |this, cx| this.run_active_tab_query(cx));
    rig.wait_rendered("execute-confirm-run");
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    rig.click("execute-confirm-run");
    wait_until(rig.visual, "the confirmed run to end", {
        let app = rig.app.clone();
        move |visual| app.read_with(visual, |this, _| !this.query_tasks.pending_runs.contains_key(&tab) && this.workspace.runtime(tab).unwrap().query.can_run())
    });
    vl_ok(&mut rig, "the confirmed statement");
    assert_eq!(rig.grid_rows(), [[";DELETE FROM t WHERE id = 1;".to_owned()]]);
    assert_eq!(spanner_ids_left(&rig, &key), "1,2,3");
    let _ = std::fs::remove_dir_all(store_dir);
}

/// "Run SQL File" with DDL, DML, a statement the server refuses and Continue on error: every other statement applies, each once,
/// and a `;` inside a string does not cut. A named schema cannot be the session's, so a file is not run "in" one.
fn spanner_runs_a_sql_file(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let mut rig = spanner_rig(cx, &database.uri());
    let schema = if postgres { "public" } else { "" };
    let create = if postgres { "CREATE TABLE f (id bigint PRIMARY KEY, name text)" } else { "CREATE TABLE f (id INT64 NOT NULL, name STRING(MAX)) PRIMARY KEY (id)" };
    let text = format!(
        "{create};\nINSERT INTO f (id, name) VALUES (1, 'a;b');\nINSERT INTO f (id, name) VALUES (1, 'twice');\nCREATE INDEX f_name ON f (name);\n\
         INSERT INTO f (id, name) VALUES (2, 'c'), (3, 'd');\nUPDATE f SET name = 'e' WHERE id = 3;\nDELETE FROM f WHERE id = 2;\nSELECT id FROM f;\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = fr_write(&dir, "spanner.sql", &text);
    let db = database.name.clone();
    fr_open_path(&mut rig, &db, schema, &path);
    fr_settings(&mut rig, 0, None, 1);
    let report = fr_run(&mut rig);
    assert_eq!(report.outcome, crate::app::file_run::run::Outcome::Completed, "{report:?}");
    assert_eq!((report.ok, report.failed, report.result_sets), (7, 1, 1), "{report:?}");
    assert!(!report.uncertain && !report.unconfirmed);
    let key = rig.key.clone();
    let session = rig.app.read_with(rig.visual, |this, _| this.driver_runtime.sessions.get(&key).cloned()).expect("a session");
    let rows = dt_select(&session, "SELECT id, name FROM f ORDER BY id");
    assert_eq!(rows, "1|a;b\n3|e");
    let _ = std::fs::remove_dir_all(dir.path());
}

fn spanner_refuses_a_sql_file_in_a_named_schema(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let mut rig = spanner_rig(cx, &database.uri());
    raw_sql(&rig, "CREATE SCHEMA app");
    let dir = tempfile::tempdir().unwrap();
    let path = fr_write(&dir, "named.sql", "CREATE TABLE stray (id INT64 NOT NULL) PRIMARY KEY (id);\n");
    let db = database.name.clone();
    fr_open_path(&mut rig, &db, "app", &path);
    fr_to_run(&mut rig);
    let report = fr_run(&mut rig);
    let crate::app::file_run::run::Outcome::Failed(message) = &report.outcome else { panic!("{report:?}") };
    assert!(message.contains("app") && message.contains("default schema"), "{message}");
    assert_eq!(report.ok, 0);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_runs_a_sql_file_googlesql(cx: &mut TestAppContext) {
    spanner_runs_a_sql_file(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_runs_a_sql_file_postgresql(cx: &mut TestAppContext) {
    spanner_runs_a_sql_file(cx, true);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_refuses_a_sql_file_in_a_named_schema(cx: &mut TestAppContext) {
    spanner_refuses_a_sql_file_in_a_named_schema(cx, false);
    spanner_refuses_a_sql_file_in_a_named_schema(cx, true);
}

/// New Table, Import Data and Rename on a connection that is closed say that it has to open first, not that the connection has
/// no such thing (or nothing at all).
#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_structure_actions_on_a_closed_connection_say_why(cx: &mut TestAppContext) {
    use crate::app::object_actions::{ObjectKind, ObjectMenuItem};
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, true);
    let (rig, _editor, store_dir) = spanner_closed_editor(cx, &database, true, "SELECT 1");
    let (key, app) = (rig.key.clone(), rig.app.clone());
    let table = object_node(&key, &database.name, "public", "t");
    for item in [ObjectMenuItem::NewTable, ObjectMenuItem::ImportData, ObjectMenuItem::Rename(ObjectKind::Table)] {
        rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
        settle(rig.visual);
        rig.visual.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.sidebar.notice = None;
                this.run_object_menu_item(item, &table, window, cx);
            })
        });
        let said = rig.app.read_with(rig.visual, |this, _| this.sidebar.notice.clone());
        assert_eq!(said.as_deref(), Some(&*rust_i18n::t!("app_dialogs.dialect_not_known_yet")), "{item:?}");
        wait_until(rig.visual, "the connection to open", {
            let (app, key) = (app.clone(), key.clone());
            move |visual| app.read_with(visual, |this, _| this.driver_runtime.sessions.contains_key(&key))
        });
    }
    let _ = std::fs::remove_dir_all(store_dir);
}

/// Nothing reads a table's filter before the database has said its dialect: `name = 'a\'` is a whole string in PostgreSQL and an
/// unfinished one in GoogleSQL.
#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_runs_a_filter_typed_on_a_closed_postgresql_connection(cx: &mut TestAppContext) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, true);
    let mut rig = spanner_rig(cx, &database.uri());
    raw_sql(&rig, "CREATE TABLE t (id bigint PRIMARY KEY, name text)");
    raw_sql(&rig, r"INSERT INTO t (id, name) VALUES (1, 'a\'), (2, 'b')");
    let name = database.name.clone();
    spanner_open(&mut rig, &name, "public", "t");
    let store_dir = spanner_install_and_disconnect(&mut rig);
    let tab = rig.tab;
    let (blocked, preview) = rig.app.update(rig.visual, |this, _| {
        this.workspace.tab_mut(tab).unwrap().table_where = r"name = 'a\'".into();
        let tab = this.workspace.tab(tab).unwrap().clone();
        (this.sql_run_block(&tab).map(|block| block.message), this.sql_table_draft_statement(&tab))
    });
    assert_eq!(blocked, None, "Execute stays offered");
    assert_eq!(preview, Err(rust_i18n::t!("app_dialogs.dialect_not_known_yet").into_owned()));
    rig.app.update(rig.visual, |this, cx| this.submit_sql_table_query(tab, cx));
    spanner_wait_run(&mut rig);
    vl_ok(&mut rig, "the filtered table");
    let refused = rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().sql_table.error.clone());
    assert_eq!(refused, None);
    assert_eq!(rig.grid_rows(), [["1".to_owned(), r"a\".to_owned()]]);
    let _ = std::fs::remove_dir_all(store_dir);
}

/// What else reads the editor's text does not on a connection whose dialect is unknown: it says so, and opens it.
#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_reads_no_editor_text_before_the_dialect_is_known(cx: &mut TestAppContext) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, true);
    let script = r"SELECT 'a\' AS s;DELETE FROM t WHERE id = 1";
    let (rig, editor, store_dir) = spanner_closed_editor(cx, &database, true, script);
    let (key, tab, app) = (rig.key.clone(), rig.tab, rig.app.clone());
    let analyze = rig.app.read_with(rig.visual, |this, cx| this.explain_analyze_block(tab, cx));
    assert_eq!(analyze, None);
    for action in ["format", "export", "multi-run"] {
        rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
        settle(rig.visual);
        rig.visual.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.sidebar.notice = None;
                this.activate_tab_ui(tab, cx);
                match action {
                    "format" => this.format_sql(window, cx),
                    "export" => this.open_transfer_from_tab(tab, window, cx),
                    _ => this.run_on_databases_from_tab(Some(tab), window, cx),
                }
            })
        });
        let said = rig.app.read_with(rig.visual, |this, _| this.sidebar.notice.clone());
        assert_eq!(said.as_deref(), Some(&*rust_i18n::t!("app_dialogs.dialect_not_known_yet")), "{action}");
        assert!(rig.app.read_with(rig.visual, |this, _| this.multi_runs.is_empty()), "{action}");
        assert_eq!(editor.read_with(rig.visual, |editor, _| editor.value().to_string()), script, "{action}");
        wait_until(rig.visual, "the connection to open", {
            let (app, key) = (app.clone(), key.clone());
            move |visual| app.read_with(visual, |this, _| this.driver_runtime.sessions.contains_key(&key))
        });
    }
    let _ = std::fs::remove_dir_all(store_dir);
}

/// A press whose connection could not be opened is what Refresh runs (the tab has shown no result yet); a press with nothing in
/// the editor leaves the run that waits for the connection as it is.
fn spanner_keeps_the_waiting_press(cx: &mut TestAppContext, postgres: bool) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, postgres);
    let (mut rig, editor, store_dir) = spanner_closed_editor(cx, &database, postgres, "DELETE FROM t WHERE id = 1");
    let (key, tab) = (rig.key.clone(), rig.tab);
    let set_uri = |rig: &mut SqlRig<'_>, uri: &str| {
        let (key, uri) = (rig.key.clone(), uri.to_owned());
        rig.app.update(rig.visual, |this, _| this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().uri = uri);
    };
    spanner_cursor_on_line(&mut rig, &editor, 0);

    // The server cannot be reached, then it can: Refresh runs what was pressed, though the tab's text has changed since.
    set_uri(&mut rig, &database.uri().replace(&endpoint, "http://127.0.0.1:1"));
    rig.app.update(rig.visual, |this, cx| this.run_active_tab_query(cx));
    spanner_wait_run(&mut rig);
    assert!(matches!(rig.status(), crate::query::QueryStatus::Failed(_)), "{:?}", rig.status());
    set_uri(&mut rig, &database.uri());
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tab_mut(tab).unwrap().sql = "DELETE FROM t WHERE id = 3".into();
        this.rerun_shown_result(tab, false, cx);
    });
    spanner_wait_run(&mut rig);
    vl_ok(&mut rig, "the refreshed delete");
    assert_eq!(spanner_ids_left(&rig, &key), "2,3");

    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    settle(rig.visual);
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.tab_mut(tab).unwrap().sql = "DELETE FROM t WHERE id = 2".into();
        this.run_active_tab_query(cx);
        this.workspace.tab_mut(tab).unwrap().sql = String::new();
        this.run_active_tab_query(cx);
    });
    spanner_wait_run(&mut rig);
    vl_ok(&mut rig, "the delete");
    assert_eq!(spanner_ids_left(&rig, &key), "3", "the waiting run still ran");
    let _ = std::fs::remove_dir_all(store_dir);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_keeps_the_waiting_press_googlesql(cx: &mut TestAppContext) {
    spanner_keeps_the_waiting_press(cx, false);
}

#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_keeps_the_waiting_press_postgresql(cx: &mut TestAppContext) {
    spanner_keeps_the_waiting_press(cx, true);
}

/// A run on several connections judges a target's statements in its database's dialect: in PostgreSQL this UPDATE has no WHERE (in
/// GoogleSQL the `\'` would carry the string on and leave one). A target whose dialect is unknown is not run on.
#[gpui::test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_verify_spanner_judges_a_multi_connection_run_in_the_target_dialect(cx: &mut TestAppContext) {
    use crate::app::multi_run::runner::Settings;
    use crate::app::multi_run::RunRequest;
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, true);
    let rig = spanner_rig(cx, &database.uri());
    let key = rig.key.clone();
    let request = RunRequest {
        tab_id: 0,
        source_tab: None,
        targets: vec![FrNamespace { connection: key.clone(), database: database.name.clone(), schema: "public".into() }],
        statements: vec![r"UPDATE t SET name = 'a\', note = ' WHERE true --'".to_owned()],
        write: Some("UPDATE".into()),
        settings: Settings::default(),
    };
    let asked = rig.app.read_with(rig.visual, |this, _| this.multi_run_gate(&request)).expect("not refused").expect("it asks");
    assert_eq!(asked.dangers.len(), 1, "{:?}", asked.dangers);
    rig.app.update(rig.visual, |this, cx| this.disconnect_connection(&key, cx));
    assert!(rig.app.read_with(rig.visual, |this, _| this.multi_run_gate(&request)).is_err());
}
