//! Live tests against a BigQuery emulator (never a real project: the tests create and drop datasets). Ignored by default:
//!
//! ```text
//! docker run -d --name tablex-live-bigquery -p 127.0.0.1:9050:9050 ghcr.io/goccy/bigquery-emulator:latest \
//!   --project=tablex-test --dataset=demo
//! TABLEX_BIGQUERY_ENDPOINT=http://localhost:9050 cargo test -p dbengine-bigquery -- --ignored --nocapture --skip conformance
//! TABLEX_BIGQUERY_ENDPOINT=http://localhost:9050 cargo test -p dbengine-bigquery -- --ignored --nocapture conformance
//! ```
//!
//! `conformance` leaves out the scenarios whose slow query (a huge cross join) runs the emulator out of memory, after
//! which it answers nothing but errors until it is started again: do not send one to an emulator by hand either.
//!
//! The emulator is not BigQuery. What it lacks is said where it matters, and the driver is not bent to it:
//! * it runs a statement that `jobs.query` sends with `dryRun` and calls every statement a `SELECT` (the driver dry-runs
//!   through `jobs.insert`, which it does not run), with no byte count for most and no accuracy;
//! * it ignores `IF` in a script, so a change that matches no row, or two, is not refused there;
//! * it reports no `numDmlAffectedRows`, no child jobs, ignores `maxResults` and `maximumBytesBilled`;
//! * it has no `routines.list`, no `FOREIGN KEY`, its `CREATE SCHEMA` makes no dataset, and its `tables.get` keeps no
//!   primary key (so the driver updates and deletes no row there);
//! * it keeps a script's `DECLARE`d variables for the jobs after it, which then fail wherever that name is used;
//! * it cannot format a query with `CAST('NaN' AS FLOAT64)`, and sends a `TIMESTAMP` inside an `ARRAY` or `STRUCT` as
//!   text although microseconds were asked for.
//!
//! The SQL contract is covered by the conformance suite (`conformance`), which is reported and, on the emulator, not
//! expected to pass.

use engine_driver_api::sql::TableProperties;
use engine_driver_api::{MutationRequest, MutationResult, NavigatorPage};
use engine_driver_conformance::fixtures::BigQueryFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::{build_release_dylib, run_scenarios};
use engine_driver_host::LoaderError;
use serde_json::{json, Value};
use std::path::Path;

const PROJECT: &str = "tablex-test";

fn endpoint() -> String {
    std::env::var("TABLEX_BIGQUERY_ENDPOINT").expect("set TABLEX_BIGQUERY_ENDPOINT (see the top of this file)")
}

/// The API itself, past the driver, to set a test up.
fn api(method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let url = format!("{}/bigquery/v2/projects/{PROJECT}/{path}", endpoint());
    let request = ureq::http::Request::builder().method(method).uri(&url);
    let mut reply = match body {
        Some(body) => agent.run(request.body(body.to_string()).unwrap()),
        None => agent.run(request.body(()).unwrap()),
    }
    .map_err(|error| error.to_string())?;
    let status = reply.status().as_u16();
    let text = reply.body_mut().read_to_string().map_err(|error| error.to_string())?;
    if status >= 300 {
        return Err(text);
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn setup(sql: &str) {
    api("POST", "queries", Some(json!({"query": sql, "useLegacySql": false}))).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// A table of one test in the `demo` dataset, dropped when it goes.
struct Table(String);

impl Table {
    fn new(tag: &str, columns: &str) -> Self {
        let name = format!("tx_{tag}_{}", std::process::id() % 100_000);
        let _ = api("DELETE", &format!("datasets/demo/tables/{name}"), None);
        setup(&format!("CREATE TABLE demo.{name} ({columns})"));
        Self(name)
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        let _ = api("DELETE", &format!("datasets/demo/tables/{}", self.0), None);
    }
}

fn dylib() -> std::path::PathBuf {
    build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_bigquery", &[]).expect("build the driver")
}

fn uri() -> String {
    format!("bigquery://{PROJECT}/demo?endpoint={}", endpoint())
}

fn ok<T>(result: Result<T, Failure>) -> T {
    match result {
        Ok(value) => value,
        Err(Failure::Fail(message) | Failure::Skip(message)) => panic!("{message}"),
    }
}

/// `(code, retryable, message)` of a rejected call.
fn rejected<T: std::fmt::Debug>(result: Result<T, LoaderError>) -> (String, bool, String) {
    match result {
        Err(LoaderError::DriverRejected { code, message, retryable }) => (code, retryable, message),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[derive(Debug)]
struct Rows {
    names: Vec<String>,
    types: Vec<String>,
    /// `None`: SQL NULL.
    cells: Vec<Vec<Option<String>>>,
    truncated: bool,
}

fn read_page(conn: &mut Conn<'_>, sql: &str, offset: u64, limit: u64, extra: Value) -> Rows {
    let page = conn.open_page_with(sql, offset, limit, extra).unwrap_or_else(|error| panic!("`{sql}`: {error}"));
    let names = page.columns.iter().map(|column| column.name.clone()).collect::<Vec<_>>();
    let types = page.columns.iter().map(|column| column.data_type.clone()).collect();
    let mut cells = vec![vec![None; names.len()]; page.row_count as usize];
    for (row, cells) in cells.iter_mut().enumerate() {
        let fields = conn.session.inspect_row(page.page_id, row as u64).expect("row").fields;
        for (cell, field) in cells.iter_mut().zip(fields) {
            *cell = (!field.value.is_null()).then_some(field.display_text);
        }
    }
    Rows { names, types, cells, truncated: page.flags.truncated }
}

fn read(conn: &mut Conn<'_>, sql: &str) -> Rows {
    read_page(conn, sql, 0, 1000, json!({}))
}

fn mutate(conn: &mut Conn<'_>, table: &str, kind: &str, payload: Value) -> Result<MutationResult, LoaderError> {
    let operation = conn.session.begin_operation().expect("operation");
    conn.session.mutate(&MutationRequest {
        operation_id: operation.id(),
        kind: kind.into(),
        database: None,
        object: Some(table.into()),
        identity: json!({ "schema": "demo" }),
        payload,
    })
}

fn nav(conn: &mut Conn<'_>, payload: Value) -> NavigatorPage {
    conn.nav(&json!({"parent": null, "database": payload.get("database"), "payload": payload, "cursor": null, "limit": 0}))
        .unwrap_or_else(|error| panic!("navigator: {error}"))
}

fn some(text: &str) -> Option<String> {
    Some(text.to_owned())
}

fn fixture() -> BigQueryFixture {
    BigQueryFixture { project: PROJECT.into(), emulator: true }
}

#[test]
#[ignore = "needs TABLEX_BIGQUERY_ENDPOINT (the emulator)"]
fn conformance() {
    let fixture = fixture();
    let ctx = Ctx::load_bare(&dylib(), &uri(), &fixture).expect("load the driver");
    // The emulator's `CREATE SCHEMA` makes no dataset: the suite's scratch datasets (`cf_<pid>_<n>`) are made through the
    // API before it runs.
    let scratch: Vec<String> = (0..24).map(|n| format!("cf_{}_{n}", std::process::id())).collect();
    for name in &scratch {
        api("POST", "datasets", Some(json!({"datasetReference": {"projectId": PROJECT, "datasetId": name}}))).expect("dataset");
    }
    let report = run_scenarios(&ctx, &[]);
    for name in &scratch {
        let _ = api("DELETE", &format!("datasets/{name}?deleteContents=true"), None);
    }
    // Printed, not asserted: the emulator fails scenarios for reasons of its own (see the top of this file).
    eprintln!("{}", report.summary());
}

#[test]
#[ignore = "needs TABLEX_BIGQUERY_ENDPOINT (the emulator)"]
fn types_are_shown_as_their_values() {
    let fixture = fixture();
    let ctx = Ctx::load_bare(&dylib(), &uri(), &fixture).expect("load the driver");
    let mut conn = ok(ctx.connect());
    let rows = read(
        &mut conn,
        "SELECT 9223372036854775807 AS i, 1.5e300 AS f, NUMERIC '99999999999999999999999999999.999999999' AS n, \
         BIGNUMERIC '2.000000000000000000000000000001' AS bn, true AS b, 'é' AS s, b'ab' AS y, DATE '2024-01-02' AS d, \
         DATETIME '2024-01-02 03:04:05.123456' AS dt, TIME '03:04:05.5' AS t, TIMESTAMP '2024-01-02 03:04:05.123456+00' AS ts, \
         INTERVAL 1 DAY AS iv, ST_GEOGPOINT(1, 2) AS g, JSON '{\"a\":1}' AS j, [1, 2] AS a, \
         STRUCT(1 AS x, [STRUCT('a' AS y)] AS z) AS o, CAST(NULL AS STRING) AS z",
    );
    eprintln!("{:?}\n{:?}\n{:?}", rows.names, rows.types, rows.cells);
    let cells: Vec<Option<&str>> = rows.cells[0].iter().map(Option::as_deref).collect();
    assert_eq!(cells[0], Some("9223372036854775807"));
    assert_eq!(cells[2], Some("99999999999999999999999999999.999999999"));
    assert_eq!(cells[3], Some("2.000000000000000000000000000001"));
    assert_eq!((cells[4], cells[5], cells[6], cells[7]), (Some("true"), Some("é"), Some("X'6162'"), Some("2024-01-02")));
    assert_eq!(cells[10], Some("2024-01-02T03:04:05.123456Z"));
    assert_eq!((cells[14], cells[15], cells[16]), (Some("[1,2]"), Some("{\"x\":1,\"z\":[{\"y\":\"a\"}]}"), None));
    assert_eq!(rows.types[14..16], ["ARRAY<INT64>", "STRUCT<x INT64, z ARRAY<STRUCT<y STRING>>> (read-only)"]);
}

#[test]
#[ignore = "needs TABLEX_BIGQUERY_ENDPOINT (the emulator)"]
fn a_read_pages_and_a_bad_one_says_why() {
    let table = Table::new("page", "n INT64");
    setup(&format!("INSERT INTO demo.{} (n) VALUES (1), (2), (3), (4), (5)", table.0));
    let fixture = fixture();
    let ctx = Ctx::load_bare(&dylib(), &uri(), &fixture).expect("load the driver");
    let mut conn = ok(ctx.connect());
    let sql = format!("SELECT n FROM demo.{} ORDER BY n", table.0);
    let page = read_page(&mut conn, &sql, 2, 2, json!({}));
    assert_eq!(page.cells, [[some("3")], [some("4")]]);
    assert!(page.truncated);
    // From the same result, by `startIndex`.
    let last = read_page(&mut conn, &sql, 4, 2, json!({}));
    assert_eq!(last.cells, [[some("5")]]);
    assert!(!last.truncated);
    let (code, _, message) = rejected(conn.open_page("SELECT n FROM demo.tx_none", 0, 10, false));
    assert_eq!(code, "query.failed", "{message}");
    let estimate = {
        let operation = conn.session.begin_operation().expect("operation");
        let request = json!({"kind": "sql_estimate", "operation_id": operation.id(), "database": null, "object": null,
            "offset": 0, "limit": 0, "payload": {"sql": sql}});
        conn.session.open_query(&request.to_string()).expect("estimate")
    };
    let names: Vec<&str> = estimate.columns.iter().map(|column| column.name.as_str()).collect();
    assert_eq!((names, estimate.row_count), (vec!["bytes", "accuracy", "statement_type"], 1));
    let read_only = read_page(&mut conn, &sql, 0, 10, json!({"read_only": true}));
    assert_eq!(read_only.cells.len(), 5);
}

#[test]
#[ignore = "needs TABLEX_BIGQUERY_ENDPOINT (the emulator)"]
fn rows_are_written_by_their_key_and_described() {
    let table = Table::new("rows", "id INT64 NOT NULL, name STRING, score FLOAT64, made TIMESTAMP, doc JSON, PRIMARY KEY (id) NOT ENFORCED");
    let fixture = fixture();
    let ctx = Ctx::load_bare(&dylib(), &uri(), &fixture).expect("load the driver");
    let mut conn = ok(ctx.connect());
    // The emulator keeps no key in `tables.get`: rows can be named there only where it does.
    let described = conn.describe(&json!({"database": PROJECT, "schema": "demo", "object": table.0})).expect("described");
    let properties: TableProperties = serde_json::from_value(described.clone()).expect("properties");
    eprintln!("{}", properties.ddl.as_deref().unwrap_or("no ddl"));
    assert_eq!(properties.columns.len(), 5);
    assert_eq!(described["insert_rows"], true);
    let key_kept = properties.columns[0].primary_key;
    let values = json!({"id": 1, "name": "a", "score": "1.5", "made": "2024-01-02T03:04:05.123456Z", "doc": "{\"a\":1}"});
    let inserted = mutate(&mut conn, &table.0, "insert", json!({"op": "insert", "values": values}));
    // A table without a key takes inserts, so this runs whatever the emulator keeps.
    assert_eq!(inserted.expect("insert").affected_rows, 1);
    let rows = read(&mut conn, &format!("SELECT id, name, score, made FROM demo.{}", table.0));
    assert_eq!(rows.cells, [[some("1"), some("a"), some("1.5"), some("2024-01-02T03:04:05.123456Z")]]);
    if !key_kept {
        let (code, _, message) = rejected(mutate(&mut conn, &table.0, "delete", json!({"op": "delete", "key": {"id": 1}})));
        assert_eq!(code, "mutation.unsupported", "{message}");
        eprintln!("the emulator reports no primary key in tables.get: updates and deletes could not be checked against it");
        return;
    }
    mutate(&mut conn, &table.0, "update", json!({"op": "update", "key": {"id": 1}, "values": {"name": "b"}})).expect("update");
    let rows = read(&mut conn, &format!("SELECT id, name, score, made FROM demo.{}", table.0));
    assert_eq!(rows.cells, [[some("1"), some("b"), some("1.5"), some("2024-01-02T03:04:05.123456Z")]]);
    mutate(&mut conn, &table.0, "delete", json!({"op": "delete", "key": {"id": 1}})).expect("delete");
    assert!(read(&mut conn, &format!("SELECT id FROM demo.{}", table.0)).cells.is_empty());
}

#[test]
#[ignore = "needs TABLEX_BIGQUERY_ENDPOINT (the emulator)"]
fn the_navigator_lists_the_project() {
    let table = Table::new("nav", "n INT64");
    let fixture = fixture();
    let ctx = Ctx::load_bare(&dylib(), &uri(), &fixture).expect("load the driver");
    let mut conn = ok(ctx.connect());
    let labels = |page: NavigatorPage| page.nodes.into_iter().map(|node| node.label).collect::<Vec<_>>();
    assert_eq!(labels(nav(&mut conn, json!({}))), [PROJECT]);
    assert!(labels(nav(&mut conn, json!({"database": PROJECT}))).contains(&"demo".to_owned()));
    assert!(labels(nav(&mut conn, json!({"database": PROJECT, "schema": "demo"}))).contains(&table.0));
    assert_eq!(labels(nav(&mut conn, json!({"database": PROJECT, "schema": "demo", "object": table.0}))), ["n"]);
}
