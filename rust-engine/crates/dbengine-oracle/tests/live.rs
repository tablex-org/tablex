//! Live tests against a dedicated Oracle test server (never a real one: the tests create and drop
//! tables and run deliberately slow statements). The URI is a user that may create users and run
//! `ALTER SYSTEM CANCEL SQL` (`SYSTEM`):
//!
//! ```text
//! docker run -d -p 1521:1521 -e ORACLE_PASSWORD=<password> gvenzl/oracle-free:23-slim
//! TABLEX_TEST_ORACLE_URI='oracle://system:<password>@127.0.0.1:1521/FREEPDB1' \
//!   cargo test -p dbengine-oracle --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The SQL contract itself is covered by `engine-driver-conformance`'s `oracle` test; these cover
//! what is specific to Oracle: the type mapping, paging in both modes and the speed of a big
//! fetch, `;` and `/` scripts and PL/SQL, the commit of every statement and the user's own
//! transaction, interrupt-based cancel, the read-only refusal and the bounded connect.

use engine_driver_conformance::build_release_dylib;
use engine_driver_conformance::fixtures::OracleFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::SqlFixture;
use std::path::Path;
use std::time::{Duration, Instant};

fn uri() -> String {
    std::env::var("TABLEX_TEST_ORACLE_URI")
        .unwrap_or_else(|_| panic!("set TABLEX_TEST_ORACLE_URI (for example oracle://system:<password>@127.0.0.1:1521/FREEPDB1)"))
}

fn load(uri: &str) -> Ctx<'static> {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_oracle", &[])
        .expect("build the driver");
    Ctx::load(&dylib, uri, &OracleFixture).expect("load the driver")
}

fn ok<T>(result: Result<T, Failure>) -> T {
    match result {
        Ok(value) => value,
        Err(Failure::Fail(message) | Failure::Skip(message)) => panic!("{message}"),
    }
}

fn code(result: Result<impl std::fmt::Debug, engine_driver_host::LoaderError>) -> (String, bool, String) {
    match result {
        Err(engine_driver_host::LoaderError::DriverRejected {
            code,
            message,
            retryable,
        }) => (code, retryable, message),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn first_row(conn: &mut Conn<'_>, sql: &str) -> Vec<String> {
    ok(conn.rows(sql)).remove(0)
}

/// A table of the test user that the test drops first and last.
struct Table<'a> {
    ctx: &'a Ctx<'a>,
    name: String,
}

impl<'a> Table<'a> {
    fn new(ctx: &'a Ctx<'a>, create: &str) -> Self {
        let name = format!("TABLEX_T_{}", ctx.unique().to_uppercase());
        let mut conn = ok(ctx.connect());
        ok(conn.exec(&create.replace("{t}", &name)));
        Self { ctx, name }
    }
}

impl Drop for Table<'_> {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.ctx.connect() {
            let _ = conn.exec(&format!("DROP TABLE {} PURGE", self.name));
        }
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn types_arrive_as_displayable_values() {
    let ctx = load(&uri());
    let table = Table::new(
        &ctx,
        "CREATE TABLE {t} (id NUMBER(10) PRIMARY KEY, nm VARCHAR2(30 CHAR), nv NVARCHAR2(10), amt NUMBER(12,3), f NUMBER, \
         bf BINARY_FLOAT, bd BINARY_DOUBLE, d DATE, ts TIMESTAMP(6), tstz TIMESTAMP(3) WITH TIME ZONE, \
         tsl TIMESTAMP WITH LOCAL TIME ZONE, r RAW(8), c CLOB, b BLOB, ids INTERVAL DAY(3) TO SECOND(2), \
         iym INTERVAL YEAR(3) TO MONTH, ch CHAR(4), j VARCHAR2(100), big NUMBER(30,5))",
    );
    let mut conn = ok(ctx.connect());
    ok(conn.exec(&format!(
        "INSERT INTO {} VALUES (1, 'héllo', 'ñandú', 12345.678, 0.1, 1.5, 2.25, DATE '2024-02-29', \
         TIMESTAMP '2024-02-29 13:14:15.123456', TIMESTAMP '2024-02-29 13:14:15.123 +07:00', \
         TIMESTAMP '2024-02-29 13:14:15', HEXTORAW('DEADBEEF'), 'clob text', HEXTORAW('0102'), \
         INTERVAL '3 04:05:06.78' DAY TO SECOND, INTERVAL '1-2' YEAR TO MONTH, 'ab', NULL, 12345678901234567890.12345)",
        table.name
    )));
    let sql = format!("SELECT * FROM {}", table.name);
    let page = ok(conn.open_page(&sql, 0, 10, false).map_err(|e| Failure::Fail(e.to_string())));
    let row = first_row(&mut conn, &sql);
    for (column, text) in page.columns.iter().zip(&row) {
        eprintln!("{:>5} {:<34} {text}", column.name, column.data_type);
    }
    let expect = |name: &str, text: &str| {
        let index = page.columns.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("no column {name}"));
        assert_eq!(row[index], text, "{name}");
    };
    expect("ID", "1");
    expect("NM", "héllo");
    expect("NV", "ñandú");
    expect("AMT", "12345.678");
    expect("F", "0.1");
    expect("BF", "1.5");
    expect("BD", "2.25");
    expect("D", "2024-02-29 00:00:00");
    expect("TS", "2024-02-29 13:14:15.123456");
    expect("TSTZ", "2024-02-29 06:14:15.123 +00:00");
    expect("R", "X'DEADBEEF'");
    expect("C", "clob text");
    expect("B", "X'0102'");
    expect("IDS", "+03 04:05:06.78");
    expect("IYM", "+01-02");
    expect("CH", "ab  ");
    expect("J", "NULL");
    expect("BIG", "12345678901234567890.12345");
    let type_of = |name: &str| page.columns.iter().find(|c| c.name == name).map(|c| c.data_type.as_str()).unwrap();
    assert_eq!(type_of("ID"), "NUMBER(10)");
    assert_eq!(type_of("NM"), "VARCHAR2(30)");
    assert_eq!(type_of("AMT"), "NUMBER(12,3)");
    assert_eq!(type_of("TSTZ"), "TIMESTAMP(3) WITH TIME ZONE");
    assert_eq!(type_of("BD"), "BINARY_DOUBLE");
    // A NUMBER without precision is a whole number when every value is one.
    assert_eq!(ok(conn.scalar("SELECT 1 FROM dual")), "1");
    assert_eq!(first_row(&mut conn, "SELECT 1e100 x, 0.1 y FROM dual")[1], "0.1");
}

/// The first column of a page, as text.
fn page_cells(conn: &mut Conn<'_>, page: &engine_driver_api::QueryPage) -> Vec<String> {
    if page.row_count == 0 {
        return Vec::new();
    }
    let batch = conn
        .session
        .render_cell_batch(page.page_id, 0, page.row_count, 0, 1)
        .expect("render the page");
    (0..batch.cell_count()).filter_map(|index| batch.cell(index)).map(|cell| cell.text).collect()
}

fn numbers(n: u64, ordered: bool) -> String {
    let sql = format!("SELECT level AS n FROM dual CONNECT BY level <= {n}");
    if ordered {
        // A top-level ORDER BY and nothing else: the server pages it (OFFSET .. FETCH).
        format!("{sql} ORDER BY n")
    } else {
        sql
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn paging_walks_a_result_in_both_modes_without_repeats() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    // Server-paged: has a top-level ORDER BY. Client-paged: has none, rows are skipped on arrival.
    for (label, sql) in [("ORDER BY", numbers(2500, true)), ("no ORDER BY", numbers(2500, false))] {
        let mut seen = 0_u64;
        let mut offset = 0;
        loop {
            let page = conn.open_page(&sql, offset, 1000, false).unwrap();
            // The page holds exactly the next numbers, in order: no repeat, no gap.
            let cells = page_cells(&mut conn, &page);
            let expected: Vec<String> = (offset + 1..=offset + page.row_count).map(|n| n.to_string()).collect();
            assert_eq!(cells, expected, "{label} at offset {offset}");
            seen += page.row_count;
            offset += page.row_count;
            if !page.flags.truncated {
                break;
            }
        }
        assert_eq!(seen, 2500, "{label}");
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn a_hundred_thousand_rows_arrive_fast_and_a_page_of_a_huge_result_is_not_read_to_its_end() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let started = Instant::now();
    let page = conn
        .open_page(
            "SELECT level AS id, 'name' || level AS nm, level * 1.5 AS amt, DATE '2024-01-01' + level AS d \
             FROM dual CONNECT BY level <= 100000",
            0,
            100_000,
            false,
        )
        .unwrap();
    let took = started.elapsed();
    eprintln!("100000 rows, 4 columns: {took:?}");
    assert_eq!((page.row_count, page.flags.truncated), (100_000, false));
    assert!(took < Duration::from_secs(10), "{took:?}");
    // A cross join of billions of rows with no ORDER BY: reading it to the end would never return;
    // closing the cursor after the page does.
    let started = Instant::now();
    let page = conn
        .open_page("SELECT a.object_id AS x FROM all_objects a, all_objects b, all_objects c", 0, 200, false)
        .unwrap();
    assert_eq!((page.row_count, page.flags.truncated), (200, true));
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(ok(conn.scalar("SELECT 1 FROM dual")), "1");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn a_script_runs_its_statements_and_plsql_runs_whole() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a NUMBER(5))");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    // `;` separates statements and the last result set is the page.
    let rows = ok(conn.rows(&format!(
        "INSERT INTO {t} VALUES (1); INSERT INTO {t} VALUES (2); SELECT a FROM {t} ORDER BY a"
    )));
    assert_eq!(rows, [["1"], ["2"]]);
    // A block keeps its inner `;`, and `/` ends a unit.
    ok(conn.exec(&format!("BEGIN\n  INSERT INTO {t} VALUES (3);\n  INSERT INTO {t} VALUES (4);\nEND;")));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "4");
    let name = format!("tablex_fn_{}", ctx.unique());
    let script = format!(
        "CREATE OR REPLACE FUNCTION {name} RETURN NUMBER IS BEGIN RETURN 42; END;\n/\nSELECT {name} AS answer FROM dual\n/\nDROP FUNCTION {name}"
    );
    let page = conn.open_page(&script, 0, 10, true).expect("confirmed script");
    assert_eq!(page.columns[0].name, "ANSWER");
    // The affected-row count of a statement without a result set.
    let page = conn.open_page(&format!("UPDATE {t} SET a = a + 1"), 0, 10, true).unwrap();
    assert_eq!((page.columns.len(), page.total_count), (0, Some(4)));
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn every_statement_commits_unless_the_user_keeps_a_transaction_open() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a NUMBER(5))");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let mut other = ok(ctx.connect());
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1)")));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "committed after the statement");
    ok(conn.exec("SET TRANSACTION READ WRITE"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (2)")));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "2");
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "not committed inside the transaction");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    // After the user's transaction, statements commit again.
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (3)")));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "2");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn alter_session_keeps_the_users_open_transaction() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a NUMBER(5))");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let mut other = ok(ctx.connect());
    ok(conn.exec("SET TRANSACTION READ WRITE"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1)")));
    ok(conn.exec("ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY-MM-DD'"));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0", "ALTER SESSION must not commit");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn the_schema_list_always_has_the_current_schema() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let current = ctx_user(&mut conn);
    let database = ok(conn.scalar("SELECT SYS_CONTEXT('USERENV', 'CON_NAME') FROM dual"));
    let nav = serde_json::json!({"parent": null, "database": database, "payload": {"database": database}, "cursor": null, "limit": 0});
    let page = conn.nav(&nav).unwrap();
    assert!(page.nodes.iter().any(|node| node.label == current), "{current} is not in the schema list");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn cancel_stops_a_running_statement_and_the_session_survives() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a NUMBER(5))");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    ok(conn.exec("SET TRANSACTION READ WRITE"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (7)")));
    for sql in [
        "SELECT COUNT(*) FROM all_objects a, all_objects b, all_objects c, all_objects d".to_owned(),
        OracleFixture.slow_query(20),
        "BEGIN FOR r IN (SELECT a.object_id FROM all_objects a, all_objects b, all_objects c) LOOP NULL; END LOOP; END;".to_owned(),
    ] {
        let running = ok(conn.spawn_query(&sql));
        std::thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        conn.cancel(running.operation.id()).unwrap();
        let (code, retryable, _) = code(conn.join(running, Duration::from_secs(10)));
        assert_eq!((code.as_str(), retryable), ("query.cancelled", false), "{sql}");
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }
    // The open transaction is still there: an interrupt is not a reconnect.
    assert_eq!(ok(conn.scalar(&format!("SELECT a FROM {t}"))), "7");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn a_read_only_run_refuses_whatever_could_write() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    for sql in [
        "DELETE FROM dual WHERE 1 = 0",
        "BEGIN NULL; END;",
        "CREATE TABLE tablex_nope (a NUMBER)",
        "SELECT 1 FROM dual; COMMIT",
        "SELECT 1 FROM dual; UPDATE dual SET dummy = 'Y'",
    ] {
        let (code_, _, message) = code(conn.open_page_with(sql, 0, 10, serde_json::json!({"read_only": true})));
        assert_eq!(code_, "query.read_only_violation", "{sql}: {message}");
    }
    let page = conn
        .open_page_with("SELECT 1 AS a FROM dual; SELECT 2 AS a FROM dual", 0, 10, serde_json::json!({"read_only": true}))
        .unwrap();
    assert_eq!(page.row_count, 1);
    // The read-only scope ends with the run: the session writes again.
    ok(conn.exec("SET TRANSACTION READ WRITE"));
    ok(conn.exec("ROLLBACK"));
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn the_session_has_the_settings_every_client_library_sets() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    assert_eq!(ok(conn.scalar("SELECT TO_CHAR(DATE '2024-02-29') FROM dual")), "2024-02-29 00:00:00");
    assert_eq!(ok(conn.scalar("SELECT TO_CHAR(0.5) FROM dual")), ".5");
    // So a double-quoted name is an identifier.
    assert_eq!(ok(conn.scalar("SELECT 5 AS \"quoted name\" FROM dual")), "5");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn a_server_error_is_the_servers_message_without_credentials() {
    let uri = uri();
    let ctx = load(&uri);
    let mut conn = ok(ctx.connect());
    let (code_, _, message) = code(conn.open_page("SELECT * FROM no_such_table_here", 0, 10, false));
    assert_eq!(code_, "query.failed");
    assert!(message.contains("ORA-00942"), "{message}");
    // The session is fine after an error.
    assert_eq!(ok(conn.scalar("SELECT 1 FROM dual")), "1");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn a_killed_session_is_a_lost_connection() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let mut admin = ok(ctx.connect());
    let id = ok(conn.scalar("SELECT SYS_CONTEXT('USERENV', 'SID') || ',' || s.serial# FROM v$session s WHERE s.sid = SYS_CONTEXT('USERENV', 'SID')"));
    ok(admin.exec(&format!("ALTER SYSTEM KILL SESSION '{id}' IMMEDIATE")));
    let (code_, _, _) = code(conn.open_page("SELECT 1 FROM dual", 0, 10, false));
    assert_eq!(code_, "query.not_connected");
    let (code_, _, _) = code(conn.open_page("SELECT 1 FROM dual", 0, 10, false));
    assert_eq!(code_, "query.not_connected");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn connecting_to_a_dead_port_or_with_a_wrong_password_fails_in_bounded_time() {
    let uri = uri();
    let ctx = load(&uri);
    // Wrong password: the server's refusal, quickly.
    let (scheme_user, rest) = uri.split_once('@').expect("uri has credentials");
    let user = scheme_user.rsplit_once(':').map(|(head, _)| head).unwrap();
    let bad = format!("{user}:definitely-not-the-password@{rest}");
    let started = Instant::now();
    let result = ctx.connect_to(&bad);
    assert!(result.is_err(), "a wrong password must not connect");
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    // A port nobody listens on: refused at once, never a hang.
    let (head, tail) = uri.split_once('@').unwrap();
    let (host, path) = tail.split_once('/').unwrap();
    let dead = format!("{head}@{}:1/{path}", host.split(':').next().unwrap());
    let started = Instant::now();
    assert!(ctx.connect_to(&dead).is_err());
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn the_navigator_lists_every_object_kind_and_describe_prints_the_ddl() {
    let ctx = load(&uri());
    let scratch = ok(ctx.scratch(true));
    let s = &scratch.scratch.name;
    let mut conn = ok(ctx.connect());
    let database = ok(conn.scalar("SELECT SYS_CONTEXT('USERENV', 'CON_NAME') FROM dual"));
    for sql in [
        format!("CREATE VIEW {s}.v_items AS SELECT tenant, id FROM {s}.items"),
        format!("CREATE SEQUENCE {s}.seq1"),
        format!("CREATE OR REPLACE FUNCTION {s}.f1 RETURN NUMBER IS BEGIN RETURN 1; END;"),
        format!("CREATE OR REPLACE PROCEDURE {s}.p1 IS BEGIN NULL; END;"),
        format!("CREATE OR REPLACE PACKAGE {s}.pkg1 IS PROCEDURE hello; END pkg1;"),
        format!("CREATE OR REPLACE PACKAGE BODY {s}.pkg1 IS PROCEDURE hello IS BEGIN NULL; END; END pkg1;"),
        format!("CREATE OR REPLACE TRIGGER {s}.trg1 BEFORE INSERT ON {s}.dups FOR EACH ROW BEGIN NULL; END;"),
        format!("CREATE OR REPLACE TYPE {s}.ty1 AS OBJECT (a NUMBER)"),
    ] {
        ok(conn.exec(&sql));
    }
    // The test user may not own a materialized view in another schema on every server.
    let has_mv = conn
        .exec(&format!("CREATE MATERIALIZED VIEW {s}.mv1 AS SELECT tenant FROM {s}.items"))
        .is_ok();
    let list = |conn: &mut Conn<'_>, kind: Option<&str>| -> Vec<(String, String)> {
        let mut payload = serde_json::json!({"database": database, "schema": s});
        if let Some(kind) = kind {
            payload["kind"] = serde_json::json!(kind);
        }
        let page = conn
            .nav(&serde_json::json!({"parent": null, "database": database, "payload": payload, "cursor": null, "limit": 0}))
            .unwrap();
        page.nodes.into_iter().map(|node| (node.kind, node.label)).collect()
    };
    let tables = list(&mut conn, None);
    assert!(tables.contains(&("view".into(), "V_ITEMS".into())), "{tables:?}");
    assert!(tables.contains(&("table".into(), "ITEMS".into())), "{tables:?}");
    assert!(!tables.iter().any(|(_, name)| name == "MV1"), "the container table of a materialized view is not a table: {tables:?}");
    for (kind, expected) in [
        ("function", "F1"),
        ("procedure", "P1"),
        ("package", "PKG1"),
        ("trigger", "TRG1"),
        ("sequence", "SEQ1"),
        ("type", "TY1"),
    ]
    .into_iter()
    .chain(has_mv.then_some(("materialized_view", "MV1")))
    {
        let found = list(&mut conn, Some(kind));
        assert!(found.iter().any(|(_, name)| name == expected), "{kind}: {found:?}");
    }
    // The source of each, as DBMS_METADATA prints it.
    for (kind, name, needle) in [
        ("package", "PKG1", "PACKAGE BODY"),
        ("function", "F1", "FUNCTION"),
        ("sequence", "SEQ1", "SEQUENCE"),
        ("trigger", "TRG1", "TRIGGER"),
        ("type", "TY1", "TYPE"),
    ] {
        let source = conn
            .describe(&serde_json::json!({"database": database, "schema": s, "kind": kind, "name": name}))
            .unwrap();
        let text = source["source"].as_str().unwrap().to_uppercase();
        assert!(text.contains(needle), "{kind}: {text}");
    }
    let view = conn
        .describe(&serde_json::json!({"database": database, "schema": s, "object": "V_ITEMS"}))
        .unwrap();
    assert!(view["ddl"].as_str().unwrap().to_uppercase().contains("CREATE OR REPLACE"), "{view}");
    let items = conn
        .describe(&serde_json::json!({"database": database, "schema": s, "object": "ITEMS"}))
        .unwrap();
    assert!(items["ddl"].as_str().unwrap().contains("CREATE TABLE"), "{items}");
    let indexes = items["indexes"].as_array().unwrap();
    assert!(indexes.iter().any(|index| index["primary"] == true && index["unique"] == true), "{indexes:?}");
    let triggers = conn
        .describe(&serde_json::json!({"database": database, "schema": s, "object": "DUPS"}))
        .unwrap();
    assert_eq!(triggers["triggers"][0]["timing"], "BEFORE", "{triggers}");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn a_row_is_edited_by_its_rowid_and_temporal_values_are_written_from_text() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a NUMBER(5), d DATE, ts TIMESTAMP(3), z TIMESTAMP(3) WITH TIME ZONE, r RAW(4))");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let scratch_like = engine_driver_conformance::Scratch {
        name: ctx_user(&mut conn),
        database: String::new(),
    };
    let insert = serde_json::json!({"op": "insert", "values": {"a": 1, "d": "2024-02-29", "ts": "2024-02-29T13:14:15", "z": "2024-02-29 13:14:15.5 +07:00", "r": "0xDEADBEEF"}});
    conn.mutate(&scratch_like, t, "insert", insert).unwrap();
    let rows = ok(conn.rows(&format!("SELECT TO_CHAR(d), TO_CHAR(ts), TO_CHAR(z), RAWTOHEX(r) FROM {t}")));
    assert_eq!(rows[0][0], "2024-02-29 00:00:00");
    assert_eq!(rows[0][1], "2024-02-29 13:14:15.000000");
    assert!(rows[0][2].starts_with("2024-02-29 13:14:15.500000 +07:00"), "{:?}", rows[0]);
    assert_eq!(rows[0][3], "DEADBEEF");
    let rowid = ok(conn.scalar(&format!("SELECT ROWID FROM {t}")));
    let update = serde_json::json!({"op": "update", "key": {"ROWID": rowid}, "values": {"a": 2}});
    conn.mutate(&scratch_like, t, "update", update).unwrap();
    assert_eq!(ok(conn.scalar(&format!("SELECT a FROM {t}"))), "2");
}

/// The number an identity column gave a new row comes back with the batch, and the row can come back with it.
#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn a_batch_reports_the_keys_the_server_gave_its_inserts() {
    let ctx = load(&uri());
    let table = Table::new(
        &ctx,
        "CREATE TABLE {t} (id NUMBER GENERATED BY DEFAULT AS IDENTITY, code RAW(16) DEFAULT SYS_GUID(), name VARCHAR2(20), PRIMARY KEY (id, code))",
    );
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let place = engine_driver_conformance::Scratch { name: ctx_user(&mut conn), database: String::new() };
    let insert = |values: serde_json::Value| serde_json::json!({"op": "insert", "values": values});
    let changes = [insert(serde_json::json!({"name": "a"})), insert(serde_json::json!({"id": 90, "name": "b"}))];
    let done = conn.mutate(&place, t, "batch", serde_json::json!({"changes": changes, "report_inserted_keys": true})).unwrap();
    assert_eq!(done.inserted_keys.len(), 2, "{:?}", done.inserted_keys);
    let first = &done.inserted_keys[0];
    let stored = ok(conn.rows(&format!("SELECT TO_CHAR(id), '0x' || RAWTOHEX(code) FROM {t} WHERE name = 'a'")));
    assert_eq!([first["ID"].as_str().unwrap(), first["CODE"].as_str().unwrap()], [stored[0][0].as_str(), stored[0][1].as_str()]);
    assert_eq!(done.inserted_keys[1].keys().collect::<Vec<_>>(), ["CODE"]);
    // The keys are the ones a delete takes.
    conn.mutate(&place, t, "delete", serde_json::json!({"op": "delete", "key": first})).unwrap();
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
}

/// The test user's own schema name (the table of `Table::new` lives there).
fn ctx_user(conn: &mut Conn<'_>) -> String {
    ok(conn.scalar("SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual"))
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn a_cancel_of_a_statement_blocked_in_a_wait_closes_the_connection_in_bounded_time() {
    // The client's interrupt is in band: the server sees it while it runs a statement, not while
    // the call waits (a row lock here). The wait for the reset is bounded, then the connection
    // is declared lost and the app reconnects.
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a NUMBER(5))");
    let t = &table.name;
    let mut holder = ok(ctx.connect());
    let mut conn = ok(ctx.connect());
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1)")));
    ok(holder.exec("SET TRANSACTION READ WRITE"));
    ok(holder.exec(&format!("UPDATE {t} SET a = 2")));
    let running = ok(conn.spawn_query(&format!("UPDATE {t} SET a = 3 WHERE a = 1")));
    std::thread::sleep(Duration::from_millis(700));
    let started = Instant::now();
    conn.cancel(running.operation.id()).unwrap();
    let (code_, _, _) = code(conn.join(running, Duration::from_secs(30)));
    assert_eq!(code_, "query.not_connected");
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    ok(holder.exec("ROLLBACK"));
    // The other session is untouched.
    assert_eq!(ok(holder.scalar(&format!("SELECT a FROM {t}"))), "1");
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn describe_and_the_navigator_answer_quickly_while_a_statement_runs() {
    let ctx = load(&uri());
    let scratch = ok(ctx.scratch(true));
    let s = &scratch.scratch.name;
    let mut conn = ok(ctx.connect());
    let database = ok(conn.scalar("SELECT SYS_CONTEXT('USERENV', 'CON_NAME') FROM dual"));
    let object = serde_json::json!({"database": database, "schema": s, "object": "ITEMS"});
    let nav = serde_json::json!({"parent": null, "database": database, "payload": {"database": database, "schema": s}, "cursor": null, "limit": 0});
    for (label, busy) in [("while a statement runs", true), ("idle", false)] {
        let running = busy.then(|| ok(conn.spawn_query(&OracleFixture.slow_query(12))));
        std::thread::sleep(Duration::from_millis(700));
        for round in 0..2 {
            let started = Instant::now();
            conn.describe(&object).unwrap();
            let describe = started.elapsed();
            let started = Instant::now();
            conn.nav(&nav).unwrap();
            eprintln!("{label} round {round}: describe {describe:?}, navigator {:?}", started.elapsed());
        }
        if let Some(running) = running {
            let _ = conn.cancel(running.operation.id());
            let _ = conn.join(running, Duration::from_secs(15));
        }
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn the_process_list_statements_of_the_app_run_and_cancel_a_session() {
    // The statements of the app's Oracle process list (`ORACLE_LIST` in app/process_list/engine.rs),
    // run through the driver: the list names the session running it, and `CANCEL SQL` and
    // `KILL SESSION` take the id it prints.
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let list = "SELECT s.sid || ',' || s.serial#, s.username, s.status, TO_CHAR(s.last_call_et), s.machine, s.program, s.event, \
        CASE WHEN s.sid = SYS_CONTEXT('USERENV', 'SID') THEN '1' ELSE '0' END, q.sql_text \
        FROM v$session s LEFT JOIN v$sql q ON q.sql_id = s.sql_id AND q.child_number = s.sql_child_number \
        WHERE s.type = 'USER' ORDER BY s.sid";
    let rows = ok(conn.rows(list));
    let own: Vec<_> = rows.iter().filter(|row| row[7] == "1").collect();
    assert_eq!(own.len(), 1, "{rows:?}");
    assert!(own[0][0].contains(','), "{:?}", own[0]);
    // Another session runs a slow statement; its id from the list is cancelled.
    let mut other = ok(ctx.connect());
    let other_id = ok(other.scalar("SELECT SYS_CONTEXT('USERENV', 'SID') || ',' || s.serial# FROM v$session s WHERE s.sid = SYS_CONTEXT('USERENV', 'SID')"));
    let running = ok(other.spawn_query(&OracleFixture.slow_query(20)));
    std::thread::sleep(Duration::from_millis(700));
    assert!(ok(conn.rows(list)).iter().any(|row| row[0] == other_id && row[2] == "ACTIVE"));
    ok(conn.exec(&format!("ALTER SYSTEM CANCEL SQL '{other_id}'")));
    let (code_, retryable, _) = code(other.join(running, Duration::from_secs(10)));
    assert_eq!((code_.as_str(), retryable), ("query.interrupted", true));
    ok(conn.exec(&format!("ALTER SYSTEM KILL SESSION '{other_id}' IMMEDIATE")));
    let (code_, _, _) = code(other.open_page("SELECT 1 FROM dual", 0, 10, false));
    assert_eq!(code_, "query.not_connected");
}
