//! Live tests against the Spanner emulator (never a real project: the tests create and drop databases).
//! Ignored by default:
//!
//! ```text
//! docker run -d --name tablex-live-spanner -p 127.0.0.1:9010:9010 -p 127.0.0.1:9020:9020 \
//!   gcr.io/cloud-spanner-emulator/emulator
//! TABLEX_SPANNER_ENDPOINT=http://localhost:9020 cargo test -p dbengine-spanner -- --ignored --nocapture
//! ```
//!
//! Each test makes a database of its own (the emulator runs one read-write transaction at a time per
//! database, and refuses a schema change while one is open). The SQL contract is covered by the
//! conformance suite (`conformance_*`); the other tests cover what is Spanner's own.

use engine_driver_api::sql::{ConstraintKind, TableProperties};
use engine_driver_api::{MutationRequest, MutationResult, NavigatorPage};
use engine_driver_conformance::fixtures::SpannerFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::{build_release_dylib, run_scenarios};
use engine_driver_host::LoaderError;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const INSTANCE: &str = "projects/tablex-test/instances/dev";

fn endpoint() -> String {
    std::env::var("TABLEX_SPANNER_ENDPOINT").expect("set TABLEX_SPANNER_ENDPOINT (see the top of this file)")
}

/// The API itself, past the driver, to set a test up.
fn api(method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).proxy(None).build().into();
    let url = format!("{}/v1/{path}", endpoint());
    let request = ureq::http::Request::builder().method(method).uri(&url);
    let mut reply = match body {
        Some(body) => agent.run(request.body(body.to_string()).unwrap()),
        None => agent.run(request.body(()).unwrap()),
    }
    .map_err(|error| error.to_string())?;
    let status = reply.status().as_u16();
    let text = reply.body_mut().read_to_string().map_err(|error| error.to_string())?;
    if status != 200 {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|error| error.to_string())
}

fn instance() {
    static MADE: OnceLock<()> = OnceLock::new();
    MADE.get_or_init(|| {
        if api("GET", INSTANCE, None).is_err() {
            // Another test process may have made it meanwhile.
            let _ = api(
                "POST",
                "projects/tablex-test/instances",
                Some(json!({"instanceId": "dev", "instance": {"config": "projects/tablex-test/instanceConfigs/emulator-config", "displayName": "dev", "nodeCount": 1}})),
            );
        }
    });
}

/// A database of one test, dropped when it goes.
struct Database {
    name: String,
    postgres: bool,
}

impl Database {
    fn new(tag: &str, postgres: bool, ddl: &[&str]) -> Self {
        instance();
        let name = format!("tx-{}{tag}-{}", if postgres { "p" } else { "g" }, std::process::id() % 100_000);
        let database = Self { name: name.clone(), postgres };
        let _ = api("DELETE", &database.path(), None);
        let create = match postgres {
            true => json!({"createStatement": format!("CREATE DATABASE \"{name}\""), "databaseDialect": "POSTGRESQL"}),
            false => json!({"createStatement": format!("CREATE DATABASE `{name}`")}),
        };
        api("POST", &format!("{INSTANCE}/databases"), Some(create)).unwrap_or_else(|error| panic!("create {name}: {error}"));
        if !ddl.is_empty() {
            let operation = api("PATCH", &format!("{}/ddl", database.path()), Some(json!({ "statements": ddl })))
                .unwrap_or_else(|error| panic!("schema of {name}: {error}"));
            database.wait(operation);
        }
        database
    }

    fn wait(&self, mut operation: Value) {
        while operation["done"] != true {
            std::thread::sleep(Duration::from_millis(100));
            operation = api("GET", operation["name"].as_str().unwrap(), None).unwrap();
        }
        assert!(operation.get("error").is_none(), "{operation}");
    }

    fn path(&self) -> String {
        format!("{INSTANCE}/databases/{}", self.name)
    }

    fn uri(&self) -> String {
        format!("spanner://tablex-test/dev/{}?endpoint={}", self.name, endpoint())
    }

    fn fixture(&self) -> SpannerFixture {
        SpannerFixture { postgres: self.postgres, database: self.name.clone() }
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = api("DELETE", &self.path(), None);
    }
}

fn dylib() -> std::path::PathBuf {
    build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_spanner", &[]).expect("build the driver")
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

fn run(conn: &mut Conn<'_>, sql: &str) {
    ok(conn.exec(sql));
}

fn mutate(conn: &mut Conn<'_>, schema: Option<&str>, table: &str, kind: &str, payload: Value) -> Result<MutationResult, LoaderError> {
    let operation = conn.session.begin_operation().expect("operation");
    conn.session.mutate(&MutationRequest {
        operation_id: operation.id(),
        kind: kind.into(),
        database: None,
        object: Some(table.into()),
        identity: json!({ "schema": schema }),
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

fn conformance(postgres: bool) {
    let database = Database::new("conf", postgres, &[]);
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load the driver");
    let report = run_scenarios(&ctx, &[]);
    eprintln!("{}", report.summary());
    assert!(report.is_ok(), "{}", report.summary());
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn conformance_googlesql() {
    conformance(false);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn conformance_postgresql() {
    conformance(true);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn the_connect_reply_carries_the_database_dialect() {
    let google = Database::new("dial", false, &[]);
    let postgres = Database::new("dial", true, &[]);
    for (database, quote, backslash, double_quote) in [(&google, "`", true, false), (&postgres, "\"", false, true)] {
        let fixture = database.fixture();
        let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
        let conn = ok(ctx.connect());
        let dialect = conn.session.connection_dialect().expect("dialect").clone();
        assert_eq!(dialect.identifier_quote, quote);
        assert_eq!((dialect.string_backslash_escapes, dialect.double_quote_identifiers), (backslash, double_quote));
        assert!(dialect.supports_schemas);

        let missing = database.uri().replace(&database.name, "no-such-database");
        let Err(Failure::Fail(message)) = ctx.connect_to(&missing) else { panic!("connected to nothing") };
        assert!(message.contains("connect.failed") && message.contains("no such database"), "{message}");
        let Err(Failure::Fail(message)) = ctx.connect_to("spanner://tablex-test/dev/db?endpoint=http://127.0.0.1:9") else {
            panic!("nothing listens there")
        };
        assert!(message.contains("cannot reach"), "{message}");
    }
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn googlesql_types_are_shown_and_written_back_exactly() {
    let database = Database::new(
        "types",
        false,
        &["CREATE TABLE t (id INT64 NOT NULL, b BOOL, f FLOAT64, g FLOAT32, n NUMERIC, s STRING(MAX), y BYTES(MAX), d DATE, \
           ts TIMESTAMP, j JSON, u UUID, a ARRAY<INT64>, an ARRAY<NUMERIC>, ay ARRAY<BYTES(MAX)>, aj ARRAY<JSON>, \
           ct TIMESTAMP OPTIONS (allow_commit_timestamp=true), up STRING(MAX) AS (UPPER(s)) STORED) PRIMARY KEY (id)"],
    );
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
    let mut conn = ok(ctx.connect());
    let values = json!({
        "id": 9007199254740993_i64, "b": true, "f": "NaN", "g": "-inf", "n": "99999999999999999999999999999.999999999",
        "s": "NULL", "y": "0x00ff10", "d": "0001-01-01", "ts": "9999-12-31T23:59:59.999999999Z", "j": "{\"a\":[1,null]}",
        "u": "123e4567-e89b-12d3-a456-426614174000", "a": "[9223372036854775807,null,-9223372036854775808]",
        "an": "[1.000000001,null]", "ay": "[\"0x00ff\",null,\"0x\"]", "aj": "[\"{\\\"k\\\":1}\",null,\"null\"]",
        "ct": "2020-01-02T03:04:05.000000001Z",
    });
    let inserted = mutate(&mut conn, None, "t", "insert", json!({"op": "insert", "values": values})).expect("insert");
    assert_eq!(inserted.affected_rows, 1);
    let rows = read(&mut conn, "SELECT id, b, f, g, n, s, y, d, ts, j, u, a, an, ay, aj, up FROM t");
    assert_eq!(
        rows.types,
        ["INT64", "BOOL", "FLOAT64", "FLOAT32", "NUMERIC", "STRING", "BYTES", "DATE", "TIMESTAMP", "JSON", "UUID",
         "ARRAY<INT64>", "ARRAY<NUMERIC>", "ARRAY<BYTES>", "ARRAY<JSON>", "STRING"]
    );
    assert_eq!(
        rows.cells[0],
        [
            some("9007199254740993"), some("true"), some("NaN"), some("-inf"), some("99999999999999999999999999999.999999999"),
            some("NULL"), some("X'00FF10'"), some("0001-01-01"), some("9999-12-31T23:59:59.999999999Z"),
            some("{\"a\":[1,null]}"), some("123e4567-e89b-12d3-a456-426614174000"),
            some("[9223372036854775807,null,-9223372036854775808]"), some("[1.000000001,null]"), some("[\"0x00ff\",null,\"0x\"]"),
            some("[\"{\\\"k\\\":1}\",null,\"null\"]"), some("NULL"),
        ]
    );
    let stamped = read(&mut conn, "SELECT ct FROM t");
    assert_eq!(stamped.cells[0], [some("2020-01-02T03:04:05.000000001Z")]);

    // Each value written back by the key, then NULL everywhere.
    let key = json!({"id": 9007199254740993_i64});
    let again = json!({"op": "update", "key": key, "values": {"n": "-0.5", "f": 1.5, "g": 0.25, "a": "[]", "s": "x'y\\z\n\"q\""}});
    mutate(&mut conn, None, "t", "update", again).expect("update");
    let rows = read(&mut conn, "SELECT n, f, g, a, s, up FROM t");
    assert_eq!(rows.cells[0], [some("-0.5"), some("1.5"), some("0.25"), some("[]"), some("x'y\\z\n\"q\""), some("X'Y\\Z\n\"Q\"")]);
    let nulls = json!({"op": "update", "key": key, "values": {"b": null, "f": null, "n": null, "s": null, "y": null, "j": null, "a": null}});
    mutate(&mut conn, None, "t", "update", nulls).expect("nulls");
    let rows = read(&mut conn, "SELECT b, f, n, s, y, j, a FROM t");
    assert_eq!(rows.cells[0], vec![None; 7]);

    // What cannot be written is refused, and nothing changes.
    let refuse = |conn: &mut Conn<'_>, values: Value| rejected(mutate(conn, None, "t", "update", json!({"op": "update", "key": key, "values": values}))).0;
    assert_eq!(refuse(&mut conn, json!({"up": "x"})), "mutation.value_not_editable");
    assert_eq!(refuse(&mut conn, json!({"d": "2024-02-30"})), "mutation.failed");
    // The commit-timestamp placeholder is not a value: the database says so.
    assert_eq!(refuse(&mut conn, json!({"ct": "spanner.commit_timestamp()"})), "mutation.failed");
    assert_eq!(refuse(&mut conn, json!({"j": "{nope"})), "mutation.failed");
    assert_eq!(refuse(&mut conn, json!({"y": "abc"})), "mutation.invalid_value");

    // Values far larger than one part of the stream, cut inside characters and inside lists.
    run(&mut conn, "UPDATE t SET s = REPEAT('é😀x', 100000) WHERE id > 0");
    let long = "é😀x".repeat(100_000);
    let rows = read(&mut conn, "SELECT s, [s, 'end', s] AS a, s AS again, ARRAY(SELECT AS STRUCT 1 AS n, s AS t FROM t) AS st FROM t");
    assert_eq!(rows.cells[0][0].as_deref(), Some(long.as_str()));
    assert_eq!(rows.cells[0][1].as_deref(), Some(format!("[\"{long}\",\"end\",\"{long}\"]").as_str()));
    assert_eq!(rows.cells[0][2].as_deref(), Some(long.as_str()));
    assert_eq!(rows.cells[0][3].as_deref(), Some(format!("[{{\"n\":1,\"t\":\"{long}\"}}]").as_str()));
    assert_eq!(rows.types[3], "ARRAY<STRUCT<n INT64, t STRING>> (read-only)");
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn postgresql_types_are_shown_and_written_back_exactly() {
    let database = Database::new(
        "types",
        true,
        &["CREATE TABLE t (id bigint PRIMARY KEY, b boolean, f double precision, g real, n numeric, s text, y bytea, d date, \
           ts timestamptz, j jsonb, a bigint[], an numeric[], up text GENERATED ALWAYS AS (upper(s)) STORED)"],
    );
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
    let mut conn = ok(ctx.connect());
    let digits = "123456789012345678901234567890.123456789012345678901234567890";
    let values = json!({
        "id": "1", "b": "f", "f": "-Infinity", "g": "NaN", "n": digits, "s": "it's \\ \"here\"", "y": "0xdeadbeef",
        "d": "2024-02-29", "ts": "2024-01-01T03:00:00.000000123Z", "j": "{\"b\": 2, \"a\": 1}", "a": "[1,null]",
        "an": format!("[{digits},\"NaN\"]"),
    });
    mutate(&mut conn, None, "t", "insert", json!({"op": "insert", "values": values})).expect("insert");
    let rows = read(&mut conn, "SELECT * FROM t");
    assert_eq!(
        rows.types,
        ["bigint", "boolean", "double precision", "real", "numeric", "character varying", "bytea", "date",
         "timestamp with time zone", "jsonb", "bigint[]", "numeric[]", "character varying"]
    );
    let cell = |name: &str| rows.cells[0][rows.names.iter().position(|column| column == name).unwrap()].clone();
    assert_eq!(cell("n"), some(digits));
    assert_eq!((cell("b"), cell("f"), cell("g"), cell("y")), (some("false"), some("-inf"), some("NaN"), some("X'DEADBEEF'")));
    assert_eq!((cell("d"), cell("ts")), (some("2024-02-29"), some("2024-01-01T03:00:00.000000123Z")));
    assert_eq!(cell("s"), some("it's \\ \"here\""));
    assert_eq!(cell("up"), some("IT'S \\ \"HERE\""));
    assert_eq!((cell("a"), cell("an")), (some("[1,null]"), some(&format!("[{digits},\"NaN\"]"))));
    assert!(cell("j").unwrap().contains("\"a\": 1"), "{:?}", cell("j"));
    mutate(&mut conn, None, "t", "update", json!({"op": "update", "key": {"id": 1}, "values": {"n": "NaN", "s": null}})).expect("update");
    let rows = read(&mut conn, "SELECT n, s FROM t");
    assert_eq!(rows.cells[0], [some("NaN"), None]);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn a_row_is_changed_by_its_whole_primary_key_or_not_at_all() {
    let database = Database::new(
        "edit",
        false,
        &[
            "CREATE SCHEMA app",
            "CREATE TABLE app.t (a STRING(10), b INT64, v STRING(20)) PRIMARY KEY (a, b DESC)",
            "CREATE TABLE one (v STRING(20)) PRIMARY KEY ()",
            "CREATE TABLE f (k FLOAT64 NOT NULL, v INT64) PRIMARY KEY (k)",
        ],
    );
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
    let mut conn = ok(ctx.connect());
    let app = Some("app");
    // A key column may hold NULL, once.
    run(&mut conn, "INSERT INTO app.t (a, b, v) VALUES (NULL, 1, 'n'), ('x', 1, 'x1'), ('x', 2, 'x2')");
    let change = |conn: &mut Conn<'_>, payload: Value| mutate(conn, app, "t", payload["op"].clone().as_str().unwrap(), payload);
    change(&mut conn, json!({"op": "update", "key": {"a": null, "b": 1}, "values": {"v": "null key"}})).expect("null key");
    let half = change(&mut conn, json!({"op": "delete", "key": {"a": "x"}}));
    assert_eq!(rejected(half).0, "mutation.bad_request");
    let gone = change(&mut conn, json!({"op": "delete", "key": {"a": "x", "b": 3}}));
    assert_eq!(rejected(gone).0, "mutation.no_rows_affected");
    let stale = change(&mut conn, json!({"op": "delete", "key": {"a": "x", "b": 1, "v": "changed meanwhile"}}));
    assert_eq!(rejected(stale).0, "mutation.no_rows_affected");
    // One bad change keeps nothing of the batch: not the key change before it, nor the insert.
    let batch = json!({"changes": [
        {"op": "insert", "values": {"a": "y", "b": 1}},
        {"op": "delete", "key": {"a": "x", "b": 1}},
        {"op": "insert", "values": {"a": "x", "b": 2}},
    ]});
    let (code, _, message) = rejected(mutate(&mut conn, app, "t", "batch", batch));
    assert_eq!(code, "mutation.failed");
    assert!(message.starts_with("change 2:"), "{message}");
    let rows = read(&mut conn, "SELECT a, b, v FROM app.t ORDER BY a, b");
    assert_eq!(rows.cells, [[None, some("1"), some("null key")], [some("x"), some("1"), some("x1")], [some("x"), some("2"), some("x2")]]);

    // The empty primary key: one row, which only a statement can change.
    mutate(&mut conn, None, "one", "insert", json!({"op": "insert", "values": {"v": "only"}})).expect("insert");
    let second = mutate(&mut conn, None, "one", "insert", json!({"op": "insert", "values": {"v": "second"}}));
    assert_eq!(rejected(second).0, "mutation.failed");
    let (code, _, message) = rejected(mutate(&mut conn, None, "one", "delete", json!({"op": "delete", "key": {"v": "only"}})));
    assert_eq!(code, "mutation.unsupported", "{message}");

    // NaN is not equal to itself, and still names its row.
    run(&mut conn, "INSERT INTO f (k, v) VALUES (CAST('nan' AS FLOAT64), 1), (CAST('inf' AS FLOAT64), 2)");
    mutate(&mut conn, None, "f", "update", json!({"op": "update", "key": {"k": "NaN"}, "values": {"v": 10}})).expect("NaN key");
    mutate(&mut conn, None, "f", "delete", json!({"op": "delete", "key": {"k": "inf"}})).expect("inf key");
    let rows = read(&mut conn, "SELECT v FROM f");
    assert_eq!(rows.cells, [[some("10")]]);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn queries_page_scripts_report_and_errors_say_why() {
    let database = Database::new("query", false, &["CREATE TABLE t (id INT64, v STRING(20)) PRIMARY KEY (id)"]);
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
    let mut conn = ok(ctx.connect());
    run(&mut conn, "INSERT INTO t (id, v) VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e')");

    for sql in [
        "SELECT id FROM t ORDER BY id",
        "SELECT id FROM t ORDER BY id LIMIT 100",
        // Pipe syntax is paged the same way; the emulator does not have it.
        "@{USE_ADDITIONAL_PARALLELISM=TRUE} SELECT id FROM t ORDER BY id -- trailing",
    ] {
        let page = read_page(&mut conn, sql, 2, 2, json!({}));
        assert_eq!((page.cells, page.truncated), (vec![vec![some("3")], vec![some("4")]], true), "{sql}");
    }
    assert_eq!(read(&mut conn, "SELECT '''it's; DROP TABLE t''' AS s").cells, [[some("it's; DROP TABLE t")]]);
    let rows = read(&mut conn, "SELECT 1, 2 AS two");
    assert_eq!(rows.names, ["$col1", "two"]);
    let changed = read(&mut conn, "UPDATE t SET v = 'z' WHERE id >= 4 THEN RETURN id, v");
    assert_eq!(changed.cells.len(), 2);

    let (code, _, message) = rejected(conn.run("INSERT INTO t (id) VALUES (6); INSERT INTO t (id) VALUES (1)"));
    assert_eq!(code, "query.failed");
    assert!(message.starts_with("statement 2 of 2:") && message.contains("statements before it are applied"), "{message}");
    assert_eq!(ok(conn.count("t")), 6);

    let (code, _, message) = rejected(conn.run("SELECT nope FROM t"));
    assert_eq!(code, "query.failed");
    assert!(!message.is_empty(), "{message}");
    eprintln!("an unknown column: {message}");
    let (code, _, message) = rejected(conn.run("SELEC 1"));
    assert_eq!(code, "query.failed");
    eprintln!("a syntax error: {message}");
    let (code, _, message) = rejected(conn.run("SELECT 1 / (id - 3) FROM t ORDER BY id"));
    assert_eq!(code, "query.failed", "{message}");

    let read_only = |conn: &mut Conn<'_>, sql: &str| conn.open_page_with(sql, 0, 10, json!({"read_only": true, "confirmed": true}));
    assert!(read_only(&mut conn, "SELECT 1; SELECT id FROM t").is_ok());
    for sql in ["DELETE FROM t WHERE true", "DROP TABLE t", "SELECT 1; INSERT INTO t (id) VALUES (9)"] {
        assert_eq!(rejected(read_only(&mut conn, sql)).0, "query.read_only_violation", "{sql}");
    }
    assert_eq!(ok(conn.count("t")), 6);

    let (code, _, message) = rejected(conn.run("EXPLAIN SELECT * FROM t"));
    assert_eq!(code, "query.failed");
    assert!(message.contains("no query plan"), "{message}");

    // A long read is cancelled, and the connection goes on.
    let running = ok(conn.spawn_query("SELECT COUNT(*) FROM UNNEST(GENERATE_ARRAY(1, 6000)) a, UNNEST(GENERATE_ARRAY(1, 6000)) b"));
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    conn.cancel(running.operation.id()).expect("cancel");
    let outcome = conn.join(running, Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    assert_eq!(rejected(outcome).0, "query.cancelled");
    assert_eq!(ok(conn.count("t")), 6);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn writes_that_meet_are_run_again_until_each_has_happened_once() {
    let database = Database::new("abort", false, &["CREATE TABLE c (id INT64, n INT64) PRIMARY KEY (id)"]);
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
    run(&mut ok(ctx.connect()), "INSERT INTO c (id, n) VALUES (1, 0)");
    // The emulator runs one read-write transaction at a time: the others are aborted.
    let uri = database.uri();
    let done: u32 = std::thread::scope(|scope| {
        (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut conn = ok(ctx.connect_to(&uri));
                    let mut done = 0;
                    for _ in 0..5 {
                        match conn.run("UPDATE c SET n = n + 1 WHERE id = 1") {
                            Ok(_) => done += 1,
                            Err(error) => {
                                let (code, retryable, message) = rejected::<()>(Err(error));
                                assert_eq!((code.as_str(), retryable), ("query.failed", true), "{message}");
                            }
                        }
                    }
                    done
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| thread.join().expect("thread"))
            .sum()
    });
    assert!(done > 0);
    let mut conn = ok(ctx.connect());
    assert_eq!(ok(conn.scalar("SELECT n FROM c")), done.to_string(), "each success applied once, each failure not at all");
}

fn navigator_and_properties(postgres: bool) {
    let google = [
        "CREATE SCHEMA app",
        "CREATE SEQUENCE seq OPTIONS (sequence_kind = 'bit_reversed_positive')",
        "CREATE TABLE Singers (SingerId INT64 NOT NULL, Name STRING(100) DEFAULT ('x'), Born DATE, Len INT64 AS (LENGTH(Name)) STORED, CONSTRAINT ck CHECK (SingerId > 0)) PRIMARY KEY (SingerId)",
        "CREATE TABLE Albums (SingerId INT64 NOT NULL, AlbumId INT64 NOT NULL, Title STRING(MAX)) PRIMARY KEY (SingerId, AlbumId DESC), INTERLEAVE IN PARENT Singers ON DELETE CASCADE",
        "CREATE UNIQUE INDEX ByName ON Singers (Name DESC) STORING (Born)",
        "CREATE TABLE app.Credits (Id INT64 NOT NULL, Singer INT64, CONSTRAINT fk FOREIGN KEY (Singer) REFERENCES Singers (SingerId)) PRIMARY KEY (Id)",
        "CREATE VIEW Names SQL SECURITY INVOKER AS SELECT s.Name FROM Singers AS s",
        "CREATE CHANGE STREAM Everything FOR ALL",
        "ALTER TABLE Albums ADD COLUMN Words TOKENLIST AS (TOKENIZE_FULLTEXT(Title)) HIDDEN",
        "CREATE SEARCH INDEX AlbumsByWords ON Albums (Words)",
    ];
    let pg = [
        "CREATE SCHEMA app",
        "CREATE SEQUENCE seq BIT_REVERSED_POSITIVE",
        "CREATE TABLE singers (singerid bigint NOT NULL, name varchar(100) DEFAULT 'x', born date, len bigint GENERATED ALWAYS AS (length(name)) STORED, PRIMARY KEY (singerid), CONSTRAINT ck CHECK (singerid > 0))",
        "CREATE TABLE albums (singerid bigint NOT NULL, albumid bigint NOT NULL, title text, PRIMARY KEY (singerid, albumid)) INTERLEAVE IN PARENT singers ON DELETE CASCADE",
        "CREATE UNIQUE INDEX byname ON singers (name DESC) INCLUDE (born)",
        "CREATE TABLE app.credits (id bigint NOT NULL, singer bigint, PRIMARY KEY (id), CONSTRAINT fk FOREIGN KEY (singer) REFERENCES singers (singerid))",
        "CREATE VIEW names SQL SECURITY INVOKER AS SELECT s.name FROM singers AS s",
    ];
    let database = Database::new("nav", postgres, if postgres { &pg } else { &google });
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
    let mut conn = ok(ctx.connect());
    let case = |name: &str| if postgres { name.to_lowercase() } else { name.to_owned() };
    let default = if postgres { "public" } else { "" };

    let root = nav(&mut conn, json!({}));
    assert_eq!((root.nodes.len(), root.nodes[0].kind.as_str(), root.nodes[0].label.clone()), (1, "database", database.name.clone()));
    let schemas = nav(&mut conn, root.nodes[0].payload.clone());
    let shown: Vec<_> = schemas.nodes.iter().map(|node| (node.payload["schema"].as_str().unwrap().to_owned(), node.subtitle.clone())).collect();
    assert_eq!(shown[0], (default.to_owned(), None));
    assert_eq!(shown[1], ("app".to_owned(), None));
    assert!(shown[2..].iter().all(|(_, subtitle)| subtitle.as_deref() == Some("system")) && shown.len() >= 4, "{shown:?}");

    let objects = nav(&mut conn, schemas.nodes[0].payload.clone());
    let listed: Vec<_> = objects.nodes.iter().map(|node| (node.label.clone(), node.kind.clone(), node.subtitle.clone())).collect();
    let mut expected = vec![
        (case("Albums"), "table".to_owned(), Some(format!("in {}", case("Singers")))),
        (case("Names"), "view".to_owned(), None),
        (case("Singers"), "table".to_owned(), None),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(listed, expected);
    let mut sequences = schemas.nodes[0].payload.clone();
    sequences["kind"] = "sequence".into();
    let sequences = nav(&mut conn, sequences);
    assert_eq!(sequences.nodes.iter().map(|node| node.label.as_str()).collect::<Vec<_>>(), ["seq"]);
    let source = conn.describe(&sequences.nodes[0].payload).expect("sequence");
    assert!(source["source"].as_str().unwrap().starts_with("CREATE SEQUENCE seq"), "{source}");
    let mut system = schemas.nodes[0].payload.clone();
    system["schema"] = schemas.nodes[2].payload["schema"].clone();
    assert!(!nav(&mut conn, system).nodes.is_empty(), "the system views are listed");

    let singers = objects.nodes.iter().find(|node| node.label == case("Singers")).unwrap();
    let columns = nav(&mut conn, singers.payload.clone());
    let shown: Vec<_> = columns.nodes.iter().map(|node| (node.label.clone(), node.payload["primary_key"] == true, node.payload["nullable"] == true)).collect();
    assert_eq!(shown, [(case("SingerId"), true, false), (case("Name"), false, true), (case("Born"), false, true), (case("Len"), false, true)]);
    assert_eq!(columns.nodes[1].subtitle.as_deref(), Some(if postgres { "character varying(100)" } else { "STRING(100)" }));

    let describe = |conn: &mut Conn<'_>, schema: &str, object: &str| -> TableProperties {
        let value = conn.describe(&json!({"schema": schema, "object": object})).unwrap_or_else(|error| panic!("{object}: {error}"));
        serde_json::from_value(value).expect("properties")
    };
    let table = describe(&mut conn, default, &case("Singers"));
    let generated = table.columns.iter().find(|column| column.name == case("Len")).unwrap();
    assert_eq!(generated.is_generated, Some(true));
    assert!(table.columns[1].default_expression.as_deref().is_some_and(|default| default.contains("'x'")), "{:?}", table.columns[1]);
    let keys = table.keys.unwrap();
    assert!(keys.iter().any(|key| key.kind == ConstraintKind::PrimaryKey && key.columns == [case("SingerId")]), "{keys:?}");
    assert!(keys.iter().any(|key| key.kind == ConstraintKind::Check && key.name == "ck" && key.definition.as_deref().is_some_and(|d| d.contains('>'))), "{keys:?}");
    assert_eq!(keys.iter().filter(|key| key.kind == ConstraintKind::Check).count(), 1, "NOT NULL is not a check of its own: {keys:?}");
    let indexes = table.indexes.unwrap();
    let by_name = indexes.iter().find(|index| index.name.eq_ignore_ascii_case("ByName")).expect("ByName");
    assert_eq!((by_name.unique, by_name.primary, by_name.columns.clone()), (true, false, vec![case("Name")]));
    let definition = by_name.definition.as_deref().unwrap();
    assert!(definition.contains("DESC") && (definition.contains("STORING (Born)") || definition.contains("INCLUDE (born)")), "{definition}");
    let ddl = table.ddl.unwrap();
    for part in [format!("CREATE TABLE {}", case("Singers")), "INDEX".to_owned()] {
        assert!(ddl.contains(&part), "{part} in {ddl}");
    }
    assert!(!ddl.contains(&case("Albums")), "{ddl}");

    let albums = describe(&mut conn, default, &case("Albums"));
    let keys = albums.keys.unwrap();
    let interleave = keys.iter().find(|key| key.name == "INTERLEAVE").expect("interleave");
    assert_eq!(interleave.definition.as_deref(), Some(format!("INTERLEAVE IN PARENT {} ON DELETE CASCADE", case("Singers")).as_str()));
    let primary = keys.iter().find(|key| key.kind == ConstraintKind::PrimaryKey).unwrap();
    assert_eq!(primary.columns, [case("SingerId"), case("AlbumId")]);
    if !postgres {
        assert_eq!(primary.definition.as_deref(), Some("PRIMARY KEY (SingerId, AlbumId DESC)"));
        let search = albums.indexes.unwrap().into_iter().find(|index| index.name == "AlbumsByWords").expect("search index");
        assert_eq!(search.method.as_deref(), Some("SEARCH"));
    }

    let credits = describe(&mut conn, "app", &case("Credits"));
    let foreign = credits.foreign_keys.unwrap();
    assert_eq!(
        (foreign.len(), foreign[0].columns.clone(), foreign[0].referenced_table.clone(), foreign[0].referenced_columns.clone()),
        (1, vec![case("Singer")], if postgres { "public.singers".to_owned() } else { ".Singers".to_owned() }, vec![case("SingerId")])
    );
    let view = describe(&mut conn, default, &case("Names"));
    assert_eq!(view.columns.iter().map(|column| column.name.clone()).collect::<Vec<_>>(), [case("Name")]);
    assert!(view.keys.is_none() && view.ddl.unwrap().contains("VIEW"));
    assert_eq!(rejected(conn.describe(&json!({"object": "nothing"}))).0, "describe.not_found");
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn googlesql_navigator_and_properties() {
    navigator_and_properties(false);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn postgresql_navigator_and_properties() {
    navigator_and_properties(true);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn doubles_keep_every_digit_through_a_read_and_an_edit() {
    let database = Database::new(
        "float",
        false,
        &[
            "CREATE TABLE kv (k FLOAT64 NOT NULL, v INT64) PRIMARY KEY (k)",
            "CREATE TABLE d (id INT64 NOT NULL, x FLOAT64, y FLOAT32, xs ARRAY<FLOAT64>, ys ARRAY<FLOAT32>) PRIMARY KEY (id)",
        ],
    );
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
    let mut conn = ok(ctx.connect());

    // A double a parser without exact rounding reads one digit off: its row is still found.
    run(&mut conn, "INSERT INTO kv (k, v) VALUES (907.3038322028689, 1)");
    let shown = read(&mut conn, "SELECT k FROM kv").cells[0][0].clone().unwrap();
    assert_eq!(shown, "907.3038322028689");
    for key in [json!(shown), json!(907.3038322028689_f64)] {
        let update = json!({"op": "update", "key": {"k": key}, "values": {"v": 2}});
        assert_eq!(mutate(&mut conn, None, "kv", "update", update).expect("found").affected_rows, 1);
    }
    let by_value = json!({"op": "delete", "key": {"k": 907.3038322028689_f64, "v": 2}});
    mutate(&mut conn, None, "kv", "delete", by_value).expect("delete");

    let mut seed = 0x2545_F491_4F6C_DD1D_u64;
    let doubles: Vec<f64> = (0..300)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ((seed >> 11) as f64 / (1_u64 << 53) as f64 - 0.5) * 100_000.0
        })
        .collect();
    let changes: Vec<Value> = doubles
        .iter()
        .enumerate()
        .map(|(id, double)| {
            let narrow = *double as f32;
            json!({"op": "insert", "values": {"id": id, "x": format!("{double:?}"), "y": format!("{narrow:?}"),
                "xs": format!("[{double:?}]"), "ys": format!("[{narrow:?}]")}})
        })
        .collect();
    mutate(&mut conn, None, "d", "batch", json!({ "changes": changes })).expect("insert");
    let rows = read(&mut conn, "SELECT x, y, xs, ys FROM d ORDER BY id");
    assert_eq!(rows.cells.len(), doubles.len());
    let exact = |text: &str, double: f64| assert_eq!(text.parse::<f64>().unwrap().to_bits(), double.to_bits(), "{text} for {double:?}");
    let exact32 = |text: &str, narrow: f32| assert_eq!(text.parse::<f32>().unwrap().to_bits(), narrow.to_bits(), "{text} for {narrow:?}");
    for (row, double) in rows.cells.iter().zip(&doubles) {
        let cell = |at: usize| row[at].as_deref().unwrap();
        let inner = |at: usize| cell(at).trim_matches(['[', ']']);
        exact(cell(0), *double);
        exact(inner(2), *double);
        let narrow = *double as f32;
        exact32(cell(1), narrow);
        exact32(inner(3), narrow);
        // Shown with the digits of its own width, nested as at the top.
        assert!(inner(3).len() <= 16, "{}", inner(3));
    }
    let nested = read(&mut conn, "SELECT ARRAY(SELECT AS STRUCT x, y FROM d WHERE id = 0) AS s").cells[0][0].clone().unwrap();
    let value: Value = serde_json::from_str(&nested).unwrap();
    exact(&value[0]["x"].to_string(), doubles[0]);
    exact32(&value[0]["y"].to_string(), doubles[0] as f32);
}

/// Foreign keys both ways: across the default schema and a named one (with a table of the same name in
/// each), composite, onto a table itself, and onto columns that are not the primary key.
fn keys_in_both_directions(postgres: bool) {
    let google = [
        "CREATE SCHEMA app",
        "CREATE TABLE P (a INT64 NOT NULL, b INT64 NOT NULL, code STRING(10) NOT NULL) PRIMARY KEY (a, b)",
        "CREATE TABLE app.P (id INT64 NOT NULL) PRIMARY KEY (id)",
        "CREATE TABLE C (id INT64 NOT NULL, pa INT64, pb INT64, app_id INT64, CONSTRAINT fk_c_p FOREIGN KEY (pa, pb) REFERENCES P (a, b) ON DELETE CASCADE, CONSTRAINT fk_c_app FOREIGN KEY (app_id) REFERENCES app.P (id)) PRIMARY KEY (id)",
        "CREATE TABLE app.O (id INT64 NOT NULL, pa INT64, pb INT64, own INT64, CONSTRAINT fk_o_p FOREIGN KEY (pa, pb) REFERENCES P (a, b), CONSTRAINT fk_o_own FOREIGN KEY (own) REFERENCES app.P (id)) PRIMARY KEY (id)",
        "CREATE TABLE Tree (id INT64 NOT NULL, up INT64, code STRING(10), CONSTRAINT fk_tree FOREIGN KEY (up) REFERENCES Tree (id), CONSTRAINT fk_tree_code FOREIGN KEY (code) REFERENCES P (code)) PRIMARY KEY (id)",
    ];
    let pg = [
        "CREATE SCHEMA app",
        "CREATE TABLE p (a bigint NOT NULL, b bigint NOT NULL, code varchar(10) NOT NULL, PRIMARY KEY (a, b))",
        "CREATE TABLE app.p (id bigint PRIMARY KEY)",
        "CREATE TABLE c (id bigint PRIMARY KEY, pa bigint, pb bigint, app_id bigint, CONSTRAINT fk_c_p FOREIGN KEY (pa, pb) REFERENCES p (a, b) ON DELETE CASCADE, CONSTRAINT fk_c_app FOREIGN KEY (app_id) REFERENCES app.p (id))",
        "CREATE TABLE app.o (id bigint PRIMARY KEY, pa bigint, pb bigint, own bigint, CONSTRAINT fk_o_p FOREIGN KEY (pa, pb) REFERENCES p (a, b), CONSTRAINT fk_o_own FOREIGN KEY (own) REFERENCES app.p (id))",
        "CREATE TABLE tree (id bigint PRIMARY KEY, up bigint, code varchar(10), CONSTRAINT fk_tree FOREIGN KEY (up) REFERENCES tree (id), CONSTRAINT fk_tree_code FOREIGN KEY (code) REFERENCES p (code))",
    ];
    let database = Database::new("keys", postgres, if postgres { &pg } else { &google });
    let fixture = database.fixture();
    let ctx = Ctx::load_bare(&dylib(), &database.uri(), &fixture).expect("load");
    let mut conn = ok(ctx.connect());
    let case = |name: &str| if postgres { name.to_lowercase() } else { name.to_owned() };
    let default = if postgres { "public" } else { "" };
    // How a table of `schema` is named to a reader of a table of `from`.
    let named = |from: &str, schema: &str, table: &str| match postgres || schema != from {
        true => format!("{schema}.{}", case(table)),
        false => case(table),
    };
    /// `(name, table, columns, referenced table, referenced columns, on delete)`.
    type Key = (String, String, Vec<String>, String, Vec<String>, String);
    let mut describe = |schema: &str, table: &str| -> (Vec<Key>, Vec<Key>) {
        let value = conn.describe(&json!({"schema": schema, "object": case(table)})).unwrap_or_else(|error| panic!("{table}: {error}"));
        let properties: TableProperties = serde_json::from_value(value).expect("properties");
        let shown = |keys: Option<Vec<engine_driver_api::sql::TableForeignKey>>| {
            keys.expect("reported")
                .into_iter()
                .map(|key| (key.name, key.table, key.columns, key.referenced_table, key.referenced_columns, key.on_delete.unwrap_or_default()))
                .collect()
        };
        (shown(properties.foreign_keys), shown(properties.references))
    };
    let key = |from: &str, name: &str, table: (&str, &str), columns: &[&str], referenced: (&str, &str), there: &[&str], on_delete: &str| -> Key {
        (
            name.to_owned(),
            named(from, table.0, table.1),
            columns.iter().map(|column| (*column).to_owned()).collect(),
            named(from, referenced.0, referenced.1),
            there.iter().map(|column| (*column).to_owned()).collect(),
            on_delete.to_owned(),
        )
    };
    let none = "NO ACTION";

    // The table everything points at: its own schema, another one, composite, and by a column that is no key.
    let by_name = |mut keys: Vec<Key>| {
        keys.sort();
        keys
    };
    let (own, referencing) = describe(default, "P");
    assert_eq!(own, []);
    assert_eq!(
        by_name(referencing),
        [
            key(default, "fk_c_p", (default, "C"), &["pa", "pb"], (default, "P"), &["a", "b"], "CASCADE"),
            key(default, "fk_o_p", ("app", "O"), &["pa", "pb"], (default, "P"), &["a", "b"], none),
            key(default, "fk_tree_code", (default, "Tree"), &["code"], (default, "P"), &["code"], none),
        ]
    );
    // Seen from a named schema, a table of the default one is told apart from its namesake here.
    let (own, referencing) = describe("app", "O");
    assert_eq!(
        own,
        [
            key("app", "fk_o_own", ("app", "O"), &["own"], ("app", "P"), &["id"], none),
            key("app", "fk_o_p", ("app", "O"), &["pa", "pb"], (default, "P"), &["a", "b"], none),
        ]
    );
    assert_eq!(referencing, []);
    let (_, referencing) = describe("app", "P");
    assert_eq!(
        by_name(referencing),
        [
            key("app", "fk_c_app", (default, "C"), &["app_id"], ("app", "P"), &["id"], none),
            key("app", "fk_o_own", ("app", "O"), &["own"], ("app", "P"), &["id"], none),
        ]
    );
    // A key onto the table itself is both.
    let (own, referencing) = describe(default, "Tree");
    let itself = key(default, "fk_tree", (default, "Tree"), &["up"], (default, "Tree"), &["id"], none);
    assert_eq!(own, [itself.clone(), key(default, "fk_tree_code", (default, "Tree"), &["code"], (default, "P"), &["code"], none)]);
    assert_eq!(referencing, [itself]);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn googlesql_foreign_keys_are_listed_in_both_directions() {
    keys_in_both_directions(false);
}

#[test]
#[ignore = "needs TABLEX_SPANNER_ENDPOINT (the emulator)"]
fn postgresql_foreign_keys_are_listed_in_both_directions() {
    keys_in_both_directions(true);
}
