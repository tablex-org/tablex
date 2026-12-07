//! Live tests against a dedicated Db2 test server (never a real one: the tests create and drop
//! tables and run deliberately slow statements). The URI is a user with `DBADM` (it creates schemas
//! and cancels activities):
//!
//! ```text
//! docker run -d -p 50000:50000 -e LICENSE=accept -e DB2INSTANCE=db2inst1 -e DB2INST1_PASSWORD=<password> \
//!   -e DBNAME=TESTDB icr.io/db2_community/db2
//! TABLEX_TEST_DB2_URI='db2://db2inst1:<password>@127.0.0.1:50000/TESTDB' \
//!   cargo test -p dbengine-db2 --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `security=auto` (the default) never sends a clear password outside TLS: against a server that does not
//! encrypt logins (the container's default) add `?security=plain` to the URI.
//!
//! The SQL contract itself is covered by `engine-driver-conformance`'s `db2` test; these cover what
//! is specific to Db2: the type mapping, paging in both modes and the speed of a big fetch, `;`
//! scripts and compound blocks, the commit of every statement and the user's own transaction,
//! cancel that keeps the session, the read-only refusal, the bounded connect, the navigator and the
//! DDL, and edits through typed literals.

use engine_driver_conformance::build_release_dylib;
use engine_driver_conformance::fixtures::Db2Fixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::SqlFixture;
use std::path::Path;
use std::time::{Duration, Instant};

fn uri() -> String {
    std::env::var("TABLEX_TEST_DB2_URI")
        .unwrap_or_else(|_| panic!("set TABLEX_TEST_DB2_URI (for example db2://db2inst1:<password>@127.0.0.1:50000/TESTDB)"))
}

/// `uri` with one more option (`?` or `&`, whichever the URI needs).
fn with_option(uri: &str, option: &str) -> String {
    format!("{uri}{}{option}", if uri.contains('?') { '&' } else { '?' })
}

fn load(uri: &str) -> Ctx<'static> {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_db2", &[])
        .expect("build the driver");
    Ctx::load(&dylib, uri, &Db2Fixture).expect("load the driver")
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

/// A table of the test user's own schema that the test drops first and last.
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
            let _ = conn.exec(&format!("DROP TABLE {}", self.name));
        }
    }
}

/// The test user's own schema name (the table of `Table::new` lives there).
fn current_schema(conn: &mut Conn<'_>) -> String {
    ok(conn.scalar("VALUES CURRENT SCHEMA")).trim().to_owned()
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn types_arrive_as_displayable_values() {
    let ctx = load(&uri());
    let table = Table::new(
        &ctx,
        "CREATE TABLE {t} (id INTEGER NOT NULL PRIMARY KEY, nm VARCHAR(30 CODEUNITS32), amt DECIMAL(12,3), big DECIMAL(31,5), \
         f DECFLOAT(34), r REAL, d DOUBLE, dt DATE, tm TIME, ts TIMESTAMP(6), ts12 TIMESTAMP(12), bin VARCHAR(8) FOR BIT DATA, \
         vb VARBINARY(8), c CLOB(1K), b BLOB(1K), x XML, ch CHAR(4), bo BOOLEAN, sm SMALLINT, bi BIGINT, gr VARGRAPHIC(10), j VARCHAR(10))",
    );
    let mut conn = ok(ctx.connect());
    ok(conn.exec(&format!(
        "INSERT INTO {} VALUES (1, 'héllo', 12345.678, 12345678901234567890.12345, DECFLOAT('1.5'), 1.5, 2.25, DATE '2024-02-29', \
         TIME '13:14:15', TIMESTAMP '2024-02-29 13:14:15.123456', TIMESTAMP '2024-02-29 13:14:15.123456789012', BX'DEADBEEF', \
         BX'0102', 'clob text', BX'0A0B', XMLPARSE(DOCUMENT '<a>1</a>'), 'ab', TRUE, -7, 9223372036854775807, 'ñandú', NULL)",
        table.name
    )));
    let sql = format!("SELECT * FROM {}", table.name);
    let page = ok(conn.open_page(&sql, 0, 10, false).map_err(|e| Failure::Fail(e.to_string())));
    let row = first_row(&mut conn, &sql);
    for (column, text) in page.columns.iter().zip(&row) {
        eprintln!("{:>5} {:<28} {text}", column.name, column.data_type);
    }
    let expect = |name: &str, text: &str| {
        let index = page.columns.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("no column {name}"));
        assert_eq!(row[index], text, "{name}");
    };
    expect("ID", "1");
    expect("NM", "héllo");
    expect("AMT", "12345.678");
    expect("BIG", "12345678901234567890.12345");
    expect("F", "1.5");
    expect("R", "1.5");
    expect("D", "2.25");
    expect("DT", "2024-02-29");
    expect("TM", "13:14:15");
    expect("TS", "2024-02-29T13:14:15.123456");
    // Arrow has no picosecond unit: more than six fraction digits stay as text, every digit kept.
    expect("TS12", "2024-02-29 13:14:15.123456789012");
    expect("BIN", "X'DEADBEEF'");
    expect("VB", "X'0102'");
    expect("C", "clob text");
    expect("B", "X'0A0B'");
    expect("X", "<a>1</a>");
    expect("CH", "ab  ");
    // A BOOLEAN column is `Boolean` once the client types it (Db2 12.1 sends it as a SMALLINT until then).
    let index = page.columns.iter().position(|c| c.name == "BO").unwrap();
    assert!(matches!(row[index].as_str(), "true" | "1"), "BO: {}", row[index]);
    expect("SM", "-7");
    expect("BI", "9223372036854775807");
    expect("GR", "ñandú");
    expect("J", "NULL");
    let type_of = |name: &str| page.columns.iter().find(|c| c.name == name).map(|c| c.data_type.as_str()).unwrap();
    assert_eq!(type_of("AMT"), "DECIMAL(12,3)");
    assert_eq!(type_of("BIG"), "DECIMAL(31,5)");
    assert_eq!(type_of("F"), "DECFLOAT(34)");
    assert_eq!(type_of("TS12"), "TIMESTAMP(12)");
    assert_eq!(type_of("BIN"), "VARCHAR(8) FOR BIT DATA");
    assert!(matches!(type_of("BO"), "BOOLEAN" | "SMALLINT"), "BO: {}", type_of("BO"));
    // The special values of a decimal float and an exact decimal that a double would round.
    let special = first_row(
        &mut conn,
        "SELECT DECFLOAT('Infinity'), DECFLOAT('-NaN'), DECFLOAT('1E+3'), DECFLOAT('0.00001'), DECIMAL(0.1, 31, 30) FROM sysibm.sysdummy1",
    );
    assert_eq!(special, ["Infinity", "-NaN", "1E+3", "0.00001", "0.100000000000000000000000000000"]);
    assert_eq!(first_row(&mut conn, "VALUES (DATE '0001-01-01', DATE '9999-12-31')"), ["0001-01-01", "9999-12-31"]);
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
    let sql = format!("WITH t (n) AS (VALUES 1 UNION ALL SELECT n + 1 FROM t WHERE n < {n}) SELECT n FROM t");
    if ordered {
        // A top-level ORDER BY and nothing else: the server pages it (OFFSET .. FETCH FIRST).
        format!("{sql} ORDER BY n")
    } else {
        sql
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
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
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn a_hundred_thousand_rows_arrive_fast_and_a_page_of_a_huge_result_is_not_read_to_its_end() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let started = Instant::now();
    let page = conn
        .open_page(
            "WITH t (n) AS (VALUES 1 UNION ALL SELECT n + 1 FROM t WHERE n < 100000) \
             SELECT n AS id, 'name' || n AS nm, n * 1.5 AS amt, DATE '2024-01-01' + (n / 1000) DAYS AS d FROM t",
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
        .open_page("SELECT a.colno AS x FROM syscat.columns a, syscat.columns b, syscat.columns c", 0, 200, false)
        .unwrap();
    assert_eq!((page.row_count, page.flags.truncated), (200, true));
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(ok(conn.scalar("VALUES 1")), "1");
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn a_script_runs_its_statements_and_compound_blocks_run_whole() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    // `;` separates statements and the last result set is the page.
    let rows = ok(conn.rows(&format!(
        "INSERT INTO {t} VALUES (1); INSERT INTO {t} VALUES (2); SELECT a FROM {t} ORDER BY a"
    )));
    assert_eq!(rows, [["1"], ["2"]]);
    // A block keeps its inner `;`, and a statement may follow it.
    ok(conn.exec(&format!(
        "BEGIN\n  INSERT INTO {t} VALUES (3);\n  IF 1 = 1 THEN INSERT INTO {t} VALUES (4); END IF;\nEND; INSERT INTO {t} VALUES (5)"
    )));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "5");
    // `@` on a line of its own ends a unit.
    ok(conn.exec(&format!("BEGIN INSERT INTO {t} VALUES (6); END\n@\nINSERT INTO {t} VALUES (7)\n@\n")));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "7");
    // A routine created and used in one script.
    let name = format!("tablex_fn_{}", ctx.unique());
    let script = format!(
        "CREATE OR REPLACE FUNCTION {name} () RETURNS INTEGER LANGUAGE SQL BEGIN RETURN 42; END;\nSELECT {name}() AS answer FROM sysibm.sysdummy1;\nDROP FUNCTION {name}"
    );
    let page = conn.open_page(&script, 0, 10, true).expect("confirmed script");
    assert_eq!(page.columns[0].name, "ANSWER");
    // The affected-row count of a statement without a result set.
    let page = conn.open_page(&format!("UPDATE {t} SET a = a + 1"), 0, 10, true).unwrap();
    assert_eq!((page.columns.len(), page.total_count), (0, Some(7)));
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn every_statement_commits_unless_the_user_keeps_a_transaction_open() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let mut other = ok(ctx.connect());
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1)")));
    // The other session reads committed rows only (currently committed semantics: it does not wait).
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "committed after the statement");
    ok(conn.exec("BEGIN TRANSACTION"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (2)")));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "2");
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "not committed inside the transaction");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    // After the user's transaction, statements commit again.
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (3)")));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "2");
    // COMMIT keeps what the transaction did; a SAVEPOINT also keeps the transaction open.
    ok(conn.exec("BEGIN TRANSACTION"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (4)")));
    ok(conn.exec("COMMIT"));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "3");
    ok(conn.exec("SAVEPOINT sp1 ON ROLLBACK RETAIN CURSORS"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (5)")));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "3", "a savepoint opens a transaction");
    ok(conn.exec("ROLLBACK TO SAVEPOINT sp1"));
    ok(conn.exec("COMMIT"));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "3");
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn a_query_leaves_no_locks_between_calls() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let mut other = ok(ctx.connect());
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1)")));
    ok(other.exec("SET CURRENT LOCK TIMEOUT = 2"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    // A DDL statement of another session needs the table: it would wait for a reader's unit of work.
    ok(other.exec(&format!("ALTER TABLE {t} ADD COLUMN b INTEGER")));
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn the_schema_list_always_has_the_current_schema_and_no_system_schema() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let current = current_schema(&mut conn);
    let database = ok(conn.scalar("VALUES CURRENT SERVER")).trim().to_owned();
    let nav = serde_json::json!({"parent": null, "database": database, "payload": {"database": database}, "cursor": null, "limit": 0});
    let page = conn.nav(&nav).unwrap();
    assert!(page.nodes.iter().any(|node| node.label == current), "{current} is not in the schema list");
    assert!(!page.nodes.iter().any(|node| node.label == "SYSCAT" || node.label == "NULLID"), "system schemas listed");
    let databases = conn.nav(&serde_json::json!({"parent": null, "database": null, "payload": null, "cursor": null, "limit": 0})).unwrap();
    assert_eq!((databases.nodes.len(), databases.nodes[0].kind.as_str()), (1, "database"));
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn cancel_stops_a_running_statement_and_the_session_survives() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    ok(conn.exec("BEGIN TRANSACTION"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (7)")));
    for sql in [
        "SELECT COUNT(*) FROM syscat.columns a, syscat.columns b, syscat.columns c, syscat.columns d".to_owned(),
        Db2Fixture.slow_query(20),
        "BEGIN DECLARE v INTEGER; FOR r AS SELECT a.colno AS x FROM syscat.columns a, syscat.columns b, syscat.columns c DO SET v = r.x; END FOR; END"
            .to_owned(),
    ] {
        let running = ok(conn.spawn_query(&sql));
        std::thread::sleep(Duration::from_millis(700));
        let started = Instant::now();
        conn.cancel(running.operation.id()).unwrap();
        let (code, retryable, message) = code(conn.join(running, Duration::from_secs(15)));
        assert_eq!((code.as_str(), retryable), ("query.cancelled", false), "{sql}: {message}");
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    }
    // The open transaction is still there: a cancel is not a reconnect.
    assert_eq!(ok(conn.scalar(&format!("SELECT a FROM {t}"))), "7");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0");
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn a_read_only_run_refuses_whatever_could_write_and_undoes_what_slipped_through() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    for sql in [
        format!("DELETE FROM {t} WHERE 1 = 0"),
        "BEGIN DECLARE v INTEGER; SET v = 1; END".to_owned(),
        "CREATE TABLE tablex_nope (a INTEGER)".to_owned(),
        "SELECT 1 FROM sysibm.sysdummy1; COMMIT".to_owned(),
        format!("SELECT 1 FROM sysibm.sysdummy1; UPDATE {t} SET a = 1"),
        format!("SELECT a FROM FINAL TABLE (INSERT INTO {t} VALUES (1))"),
        "BEGIN TRANSACTION".to_owned(),
    ] {
        let (code_, _, message) = code(conn.open_page_with(&sql, 0, 10, serde_json::json!({"read_only": true})));
        assert_eq!(code_, "query.read_only_violation", "{sql}: {message}");
    }
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0");
    let page = conn
        .open_page_with(
            "SELECT 1 AS a FROM sysibm.sysdummy1; SELECT 2 AS a FROM sysibm.sysdummy1",
            0,
            10,
            serde_json::json!({"read_only": true}),
        )
        .unwrap();
    assert_eq!(page.row_count, 1);
    // The run ends with a rollback: even a table function that writes leaves nothing behind.
    let name = format!("tablex_w_{}", ctx.unique());
    let created = conn.exec(&format!(
        "CREATE FUNCTION {name} () RETURNS TABLE (x INTEGER) LANGUAGE SQL MODIFIES SQL DATA \
         BEGIN ATOMIC INSERT INTO {t} VALUES (1); RETURN SELECT 1 FROM sysibm.sysdummy1; END"
    ));
    if created.is_ok() {
        let page = conn.open_page_with(&format!("SELECT x FROM TABLE({name}()) AS f"), 0, 10, serde_json::json!({"read_only": true}));
        eprintln!("read-only run of a writing table function: {:?}", page.map(|page| page.row_count));
        assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0");
        ok(conn.exec(&format!("DROP FUNCTION {name}")));
    } else {
        eprintln!("this server refuses a writing table function: the rollback of a read-only run is not exercised");
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn a_server_error_is_the_servers_code_without_credentials() {
    let uri = uri();
    let ctx = load(&uri);
    let mut conn = ok(ctx.connect());
    let (code_, _, message) = code(conn.open_page("SELECT * FROM no_such_table_here", 0, 10, false));
    assert_eq!(code_, "query.failed");
    assert!(message.contains("SQL0204N") && message.contains("NO_SUCH_TABLE_HERE"), "{message}");
    // The session is fine after an error, and a failed script leaves no half-run unit behind.
    assert_eq!(ok(conn.scalar("VALUES 1")), "1");
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER NOT NULL PRIMARY KEY)");
    let t = &table.name;
    assert!(conn.open_page(&format!("INSERT INTO {t} VALUES (1); INSERT INTO {t} VALUES (1)"), 0, 10, true).is_err());
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    let password = uri.split_once('@').and_then(|(head, _)| head.rsplit_once(':')).map(|(_, p)| p.to_owned()).unwrap_or_default();
    assert!(!message.contains(&password) || password.is_empty());
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn a_forced_off_session_is_a_lost_connection() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let mut admin = ok(ctx.connect());
    let id = ok(conn.scalar("VALUES MON_GET_APPLICATION_HANDLE()"));
    ok(admin.exec(&format!("CALL SYSPROC.ADMIN_CMD('FORCE APPLICATION ({id})')")));
    std::thread::sleep(Duration::from_millis(500));
    let (code_, _, _) = code(conn.open_page("VALUES 1", 0, 10, false));
    assert_eq!(code_, "query.not_connected");
    let (code_, _, _) = code(conn.open_page("VALUES 1", 0, 10, false));
    assert_eq!(code_, "query.not_connected");
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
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
    // A listener that accepts and never answers: the connect timeout ends it.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let hang = with_option(&format!("{head}@127.0.0.1:{port}/{path}"), "connect_timeout=2");
    let started = Instant::now();
    assert!(ctx.connect_to(&hang).is_err());
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn the_current_schema_option_is_set_for_both_sessions() {
    let uri = uri();
    let ctx = load(&uri);
    let mut conn = ok(ctx.connect_to(&with_option(&uri, "currentSchema=SYSCAT")));
    assert_eq!(current_schema(&mut conn), "SYSCAT");
    assert!(ok(conn.scalar("SELECT COUNT(*) FROM schemata")).parse::<u32>().unwrap() > 0);
    // The catalog session of the same connection uses it too: no schema in the request means it.
    let object = serde_json::json!({"database": "TESTDB", "object": "SCHEMATA"});
    assert!(conn.describe(&object).is_ok());
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn the_navigator_lists_every_object_kind_and_describe_prints_the_ddl() {
    let ctx = load(&uri());
    let scratch = ok(ctx.scratch(true));
    let s = &scratch.scratch.name;
    let mut conn = ok(ctx.connect());
    let database = ok(conn.scalar("VALUES CURRENT SERVER")).trim().to_owned();
    for sql in [
        format!("CREATE VIEW {s}.v_items AS SELECT tenant, id FROM {s}.items"),
        format!("CREATE ALIAS {s}.al_items FOR {s}.items"),
        format!("CREATE SEQUENCE {s}.seq1 AS BIGINT START WITH 3 INCREMENT BY 2"),
        format!("CREATE FUNCTION {s}.f1 (a INTEGER) RETURNS INTEGER LANGUAGE SQL RETURN a + 1"),
        format!("CREATE PROCEDURE {s}.p1 (IN a INTEGER) LANGUAGE SQL BEGIN DECLARE x INTEGER; SET x = a; END"),
        format!("CREATE TRIGGER {s}.trg1 BEFORE INSERT ON {s}.dups REFERENCING NEW AS n FOR EACH ROW MODE DB2SQL BEGIN ATOMIC SET n.v = 1; END"),
        format!("CREATE INDEX {s}.ix_name ON {s}.items (name DESC)"),
        format!("CREATE TABLE {s}.ids (id INTEGER NOT NULL GENERATED ALWAYS AS IDENTITY (START WITH 5 INCREMENT BY 2), \
                 a VARCHAR(10) NOT NULL DEFAULT 'x', b DECIMAL(10,2), g INTEGER GENERATED ALWAYS AS (id * 2), \
                 PRIMARY KEY (id), CONSTRAINT u_a UNIQUE (a), CONSTRAINT ck_b CHECK (b > 0)) IN USERSPACE1"),
        format!("COMMENT ON TABLE {s}.ids IS 'it''s a table'"),
        format!("COMMENT ON COLUMN {s}.ids.a IS 'the a'"),
    ] {
        ok(conn.exec(&sql));
    }
    // A materialized query table needs REFRESH TABLE; the user may lack the right on some servers.
    let has_mqt = conn
        .exec(&format!(
            "CREATE TABLE {s}.mqt1 AS (SELECT tenant, COUNT(*) AS c FROM {s}.items GROUP BY tenant) DATA INITIALLY DEFERRED REFRESH DEFERRED"
        ))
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
    assert!(tables.contains(&("alias".into(), "AL_ITEMS".into())), "{tables:?}");
    assert!(tables.contains(&("table".into(), "ITEMS".into())), "{tables:?}");
    assert!(!tables.iter().any(|(_, name)| name == "MQT1"), "a materialized query table is listed by its kind: {tables:?}");
    for (kind, expected) in [("function", "F1"), ("procedure", "P1"), ("trigger", "TRG1"), ("sequence", "SEQ1")]
        .into_iter()
        .chain(has_mqt.then_some(("materialized_view", "MQT1")))
    {
        let found = list(&mut conn, Some(kind));
        assert!(found.iter().any(|(_, name)| name == expected), "{kind}: {found:?}");
    }
    // Sequences of identity columns are the column's, not listed.
    assert!(!list(&mut conn, Some("sequence")).iter().any(|(_, name)| name != "SEQ1"));
    for kind in ["type", "package", "event"] {
        assert!(list(&mut conn, Some(kind)).is_empty(), "{kind}");
    }
    // The source of each.
    for (kind, name, needle) in [
        ("function", "F1", "CREATE FUNCTION"),
        ("procedure", "P1", "CREATE PROCEDURE"),
        ("sequence", "SEQ1", "START WITH 3 INCREMENT BY 2"),
        ("trigger", "TRG1", "CREATE TRIGGER"),
    ] {
        let source = conn
            .describe(&serde_json::json!({"database": database, "schema": s, "kind": kind, "name": name}))
            .unwrap();
        let text = source["source"].as_str().unwrap().to_uppercase();
        assert!(text.contains(needle) && text.ends_with(';'), "{kind}: {text}");
    }
    let view = conn.describe(&serde_json::json!({"database": database, "schema": s, "object": "V_ITEMS"})).unwrap();
    assert!(view["ddl"].as_str().unwrap().to_uppercase().contains("CREATE VIEW"), "{view}");
    let alias = conn.describe(&serde_json::json!({"database": database, "schema": s, "object": "AL_ITEMS"})).unwrap();
    assert_eq!(alias["columns"].as_array().unwrap().len(), 4, "{alias}");
    assert!(alias["ddl"].as_str().unwrap().contains("CREATE ALIAS"), "{alias}");
    let items = conn.describe(&serde_json::json!({"database": database, "schema": s, "object": "items"})).unwrap();
    let ddl = items["ddl"].as_str().unwrap();
    assert!(ddl.contains("CREATE TABLE") && ddl.contains("PRIMARY KEY (\"TENANT\", \"ID\")"), "{ddl}");
    assert!(ddl.contains("CREATE INDEX") && ddl.contains("\"NAME\" DESC"), "{ddl}");
    let indexes = items["indexes"].as_array().unwrap();
    assert!(indexes.iter().any(|index| index["primary"] == true && index["unique"] == true), "{indexes:?}");
    assert_eq!(items["references"][0]["table"], "REFS", "{items}");
    let refs = conn.describe(&serde_json::json!({"database": database, "schema": s, "object": "REFS"})).unwrap();
    let fk = &refs["foreign_keys"][0];
    assert_eq!((fk["referenced_table"].as_str(), fk["columns"].as_array().map(Vec::len)), (Some("ITEMS"), Some(2)), "{refs}");
    assert_eq!(fk["referenced_columns"], serde_json::json!(["TENANT", "ID"]), "{refs}");
    // Identity, generated columns, defaults, constraints, tablespace and comments are rebuilt.
    let ids = conn.describe(&serde_json::json!({"database": database, "schema": s, "object": "IDS"})).unwrap();
    let ddl = ids["ddl"].as_str().unwrap();
    for needle in [
        "GENERATED ALWAYS AS IDENTITY (START WITH 5 INCREMENT BY 2",
        "DEFAULT 'x'",
        "GENERATED ALWAYS AS (ID * 2)",
        "CONSTRAINT \"U_A\" UNIQUE (\"A\")",
        "CONSTRAINT \"CK_B\" CHECK (B > 0)",
        ") IN \"USERSPACE1\";",
        "COMMENT ON TABLE",
        "COMMENT ON COLUMN",
    ] {
        assert!(ddl.contains(needle), "{needle} not in {ddl}");
    }
    assert!(ids["columns"].as_array().unwrap().iter().any(|c| c["name"] == "ID" && c["auto_increment"] == true && c["primary_key"] == true), "{ids}");
    assert_eq!(ids["keys"].as_array().unwrap().len(), 3, "{ids}");
    // The DDL runs: the table it describes can be created again under another name.
    let triggers = conn.describe(&serde_json::json!({"database": database, "schema": s, "object": "DUPS"})).unwrap();
    assert_eq!(triggers["triggers"][0]["timing"], "BEFORE", "{triggers}");
    assert_eq!(triggers["triggers"][0]["events"], serde_json::json!(["INSERT"]), "{triggers}");
    let missing = conn.describe(&serde_json::json!({"database": database, "schema": s, "object": "NOPE"}));
    assert_eq!(code(missing).0, "describe.not_found");
    // The columns of every table and view at once, paged.
    let all = conn
        .nav(&serde_json::json!({"parent": null, "database": database, "payload": {"database": database, "schema": s, "columns": true}, "cursor": null, "limit": 5}))
        .unwrap();
    assert_eq!(all.nodes.len(), 5);
    assert!(all.next_cursor.is_some());
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn a_row_is_edited_by_its_key_and_typed_values_are_written_from_text() {
    let ctx = load(&uri());
    let table = Table::new(
        &ctx,
        "CREATE TABLE {t} (id INTEGER NOT NULL GENERATED ALWAYS AS IDENTITY PRIMARY KEY, a VARCHAR(20), d DATE, ts TIMESTAMP(3), \
         m DECIMAL(10,2), b BOOLEAN, r VARCHAR(4) FOR BIT DATA, bl BLOB(10), x XML)",
    );
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let scratch_like = engine_driver_conformance::Scratch {
        name: current_schema(&mut conn),
        database: String::new(),
    };
    let insert = serde_json::json!({"op": "insert", "values": {"a": "O'Brien \"x\" ?", "d": "2024-02-29", "ts": "2024-02-29T13:14:15.5", "m": "12.50", "b": true, "r": "0xDEADBEEF", "bl": "0x0A0B", "x": "<a>1</a>"}});
    conn.mutate(&scratch_like, t, "insert", insert).unwrap();
    let rows = ok(conn.rows(&format!("SELECT a, CHAR(d), CHAR(ts), RTRIM(CHAR(m)), RTRIM(CHAR(b)), HEX(r), HEX(bl), XMLSERIALIZE(x AS VARCHAR(20)) FROM {t}")));
    assert_eq!(rows[0], ["O'Brien \"x\" ?", "2024-02-29", "2024-02-29-13.14.15.500", "12.50", "TRUE", "DEADBEEF", "0A0B", "<a>1</a>"].map(str::to_owned));
    let id = ok(conn.scalar(&format!("SELECT id FROM {t}")));
    let key: i64 = id.parse().unwrap();
    let update = serde_json::json!({"op": "update", "key": {"ID": key}, "values": {"m": "1e1", "a": null}});
    conn.mutate(&scratch_like, t, "update", update).unwrap();
    assert_eq!(first_row(&mut conn, &format!("SELECT m, a FROM {t}")), ["10.00", "NULL"]);
    // The key the server gave an insert comes back when asked for.
    let batch = serde_json::json!({"changes": [{"op": "insert", "values": {"a": "k1"}}, {"op": "insert", "values": {"a": "k2"}}], "report_inserted_keys": true});
    let result = conn.mutate(&scratch_like, t, "batch", batch).unwrap();
    assert_eq!(result.affected_rows, 2);
    let keys: Vec<_> = result.inserted_keys.iter().map(|key| key["ID"].as_str().unwrap().parse::<i64>().unwrap()).collect();
    assert_eq!(keys.len(), 2);
    assert_eq!(ok(conn.scalar(&format!("SELECT a FROM {t} WHERE id = {}", keys[1]))), "k2");
    // No row, or the wrong row count, rolls everything back.
    let missing = serde_json::json!({"op": "delete", "key": {"ID": 999_999}});
    assert_eq!(code(conn.mutate(&scratch_like, t, "delete", missing)).0, "mutation.no_rows_affected");
    let delete = serde_json::json!({"op": "delete", "key": {"ID": key}});
    conn.mutate(&scratch_like, t, "delete", delete).unwrap();
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "2");
    let bad = serde_json::json!({"op": "update", "key": {"ID": keys[0]}, "values": {"m": "12; DROP TABLE x"}});
    assert_eq!(code(conn.mutate(&scratch_like, t, "update", bad)).0, "mutation.invalid_value");
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn describe_and_the_navigator_answer_quickly_while_a_statement_runs() {
    let ctx = load(&uri());
    let scratch = ok(ctx.scratch(true));
    let s = &scratch.scratch.name;
    let mut conn = ok(ctx.connect());
    let database = ok(conn.scalar("VALUES CURRENT SERVER")).trim().to_owned();
    let object = serde_json::json!({"database": database, "schema": s, "object": "ITEMS"});
    let nav = serde_json::json!({"parent": null, "database": database, "payload": {"database": database, "schema": s}, "cursor": null, "limit": 0});
    for (label, busy) in [("while a statement runs", true), ("idle", false)] {
        let running = busy.then(|| ok(conn.spawn_query(&Db2Fixture.slow_query(12))));
        std::thread::sleep(Duration::from_millis(700));
        for round in 0..2 {
            let started = Instant::now();
            conn.describe(&object).unwrap();
            let describe = started.elapsed();
            let started = Instant::now();
            conn.nav(&nav).unwrap();
            let navigator = started.elapsed();
            eprintln!("{label} round {round}: describe {describe:?}, navigator {navigator:?}");
            if busy {
                assert!(describe < Duration::from_secs(5) && navigator < Duration::from_secs(5));
            }
        }
        if let Some(running) = running {
            let _ = conn.cancel(running.operation.id());
            let _ = conn.join(running, Duration::from_secs(15));
        }
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn a_cancel_of_a_statement_waiting_for_a_lock_ends_it_and_keeps_the_session() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut holder = ok(ctx.connect());
    let mut conn = ok(ctx.connect());
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1)")));
    ok(holder.exec("BEGIN TRANSACTION"));
    ok(holder.exec(&format!("UPDATE {t} SET a = 2")));
    let running = ok(conn.spawn_query(&format!("UPDATE {t} SET a = 3 WHERE a = 1")));
    std::thread::sleep(Duration::from_millis(700));
    let started = Instant::now();
    conn.cancel(running.operation.id()).unwrap();
    let (code_, _, _) = code(conn.join(running, Duration::from_secs(30)));
    eprintln!("cancel of a lock wait: {code_} after {:?}", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    ok(holder.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT a FROM {t}"))), "1");
}
