//! Live tests against a dedicated Firebird test server (never a real one: the tests create and drop
//! tables, procedures and users' data, and run deliberately slow statements). The URI is a user that
//! may create and drop objects (SYSDBA):
//!
//! ```text
//! docker run -d -p 3050:3050 -e FIREBIRD_ROOT_PASSWORD=<password> -e FIREBIRD_DATABASE=test.fdb \
//!   firebirdsql/firebird:5.0.4
//! TABLEX_TEST_FIREBIRD_URI='firebird://SYSDBA:<password>@127.0.0.1:3050//var/lib/firebird/data/test.fdb' \
//!   cargo test -p dbengine-firebird --test live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Optional servers for the wire encryption tests (the same database, other settings of the server):
//! `TABLEX_TEST_FIREBIRD_REQUIRED_URI` has `WireCrypt = Required`, `TABLEX_TEST_FIREBIRD_DISABLED_URI`
//! has `WireCrypt = Disabled`, and `TABLEX_TEST_FIREBIRD_ARC4_URI`, `TABLEX_TEST_FIREBIRD_CHACHA_URI` and
//! `TABLEX_TEST_FIREBIRD_CHACHA64_URI` have `WireCrypt = Required` and that one plugin as their
//! `WireCryptPlugin`. The server of `TABLEX_TEST_FIREBIRD_URI` itself may have any `WireCrypt` (a stock
//! Firebird 4 or 5 image is `Required`, Firebird 3's `Enabled`): the checks that ask it for no
//! encryption run only when it accepts that.
//!
//! The SQL contract itself is covered by `engine-driver-conformance`'s `firebird` test; these cover what
//! is specific to Firebird: the type mapping, paging in both modes and the speed of a big fetch, scripts
//! with `SET TERM` and `EXECUTE BLOCK`, the commit of every statement and the user's own transaction,
//! cancel that keeps the session, the read-only run, the bounded connect, a server that goes away in the
//! middle of a fetch, the navigator over every kind of object, the DDL and the plan, and edits through
//! typed literals with and without a key.

use engine_driver_conformance::build_release_dylib;
use engine_driver_conformance::fixtures::FirebirdFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use serde_json::json;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

fn uri() -> String {
    std::env::var("TABLEX_TEST_FIREBIRD_URI").unwrap_or_else(|_| {
        panic!("set TABLEX_TEST_FIREBIRD_URI (for example firebird://SYSDBA:<password>@127.0.0.1:3050//var/lib/firebird/data/test.fdb)")
    })
}

/// `uri` with one more option (`?` or `&`, whichever the URI needs).
fn with_option(uri: &str, option: &str) -> String {
    format!("{uri}{}{option}", if uri.contains('?') { '&' } else { '?' })
}

fn load(uri: &str) -> Ctx<'static> {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_firebird", &[])
        .expect("build the driver");
    Ctx::load(&dylib, uri, &FirebirdFixture).expect("load the driver")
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

/// The server's major version.
fn major(conn: &mut Conn<'_>) -> u32 {
    ok(conn.scalar("SELECT RDB$GET_CONTEXT('SYSTEM', 'ENGINE_VERSION') FROM RDB$DATABASE"))
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .expect("a version")
}

/// An object of the test database that the test drops first and last (a unique name, so a test never
/// meets another's).
struct Table<'a> {
    ctx: &'a Ctx<'a>,
    name: String,
}

impl<'a> Table<'a> {
    fn new(ctx: &'a Ctx<'a>, create: &str) -> Self {
        let name = format!("TX_T_{}", ctx.unique().to_uppercase());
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

/// The statement that names the database the way the navigator does.
fn current_database_query() -> String {
    use engine_driver_conformance::SqlFixture;
    FirebirdFixture.current_database_query()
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

/// The integers `1..=n` (two recursive series crossed: Firebird's recursion stops at 1024).
fn numbers(n: u64, ordered: bool) -> String {
    let sql = format!(
        "WITH RECURSIVE a (i) AS (SELECT 0 FROM RDB$DATABASE UNION ALL SELECT i + 1 FROM a WHERE i < 999), \
         b (j) AS (SELECT 0 FROM RDB$DATABASE UNION ALL SELECT j + 1 FROM b WHERE j < 249) \
         SELECT a.i * 250 + b.j + 1 AS n FROM a CROSS JOIN b WHERE a.i * 250 + b.j + 1 <= {n}"
    );
    if ordered {
        // A top-level ORDER BY and nothing else: the server pages it (OFFSET .. FETCH FIRST).
        format!("{sql} ORDER BY n")
    } else {
        sql
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn types_arrive_as_displayable_values() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let v4 = major(&mut conn) >= 4;
    let mut columns = String::from(
        "id INTEGER NOT NULL PRIMARY KEY, sm SMALLINT, bi BIGINT, n42 NUMERIC(4,2), d93 DECIMAL(9,3), n184 NUMERIC(18,4), \
         f FLOAT, d DOUBLE PRECISION, cu CHAR(5) CHARACTER SET UTF8, vu VARCHAR(30) CHARACTER SET UTF8, vw VARCHAR(30) CHARACTER SET WIN1252, \
         oc CHAR(4) CHARACTER SET OCTETS, ov VARCHAR(8) CHARACTER SET OCTETS, vn VARCHAR(20) CHARACTER SET NONE, bo BOOLEAN, \
         dt DATE, tm TIME, ts TIMESTAMP, bt BLOB SUB_TYPE TEXT CHARACTER SET UTF8, bb BLOB SUB_TYPE BINARY, ar INTEGER[3]",
    );
    let mut values = String::from(
        "1, -32768, 9223372036854775807, -12.34, 123456.789, 12345678901234.5678, 1.5, 3.141592653589793, 'h\u{e9}llo', \
         '\u{dc}n\u{ef}\u{20ac} \u{65e5}\u{672c}\u{8a9e}', 'caf\u{e9} \u{20ac}', x'DEADBEEF', x'0001FF', x'C3A9FF', TRUE, \
         '2024-02-29', '23:59:59.1234', '2024-02-29 23:59:59.1234', 'blob text', x'0A0B', NULL",
    );
    if v4 {
        columns.push_str(
            ", i128 INT128, n3810 NUMERIC(38,10), df16 DECFLOAT(16), df34 DECFLOAT(34), ttz TIME WITH TIME ZONE, tstz TIMESTAMP WITH TIME ZONE",
        );
        values.push_str(
            ", 170141183460469231731687303715884105727, 1234567890123456789012345678.1234567890, 1.234567890123456E+10, \
             1.234567890123456789012345678901234E+10, '12:30:45.1234 +02:00', '2024-02-29 23:59:59.1234 Europe/Berlin'",
        );
    }
    let table = Table::new(&ctx, &format!("CREATE TABLE {{t}} ({columns})"));
    ok(conn.exec(&format!("INSERT INTO {} VALUES ({values})", table.name)));
    ok(conn.exec(&format!("INSERT INTO {} (id) VALUES (2)", table.name)));
    let sql = format!("SELECT * FROM {} ORDER BY id", table.name);
    let page = ok(conn.open_page(&sql, 0, 10, false).map_err(|e| Failure::Fail(e.to_string())));
    let rows = ok(conn.rows(&sql));
    for (column, text) in page.columns.iter().zip(&rows[0]) {
        eprintln!("{:>6} {:<30} {text}", column.name, column.data_type);
    }
    let cell = |row: usize, name: &str| {
        let index = page.columns.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("no column {name}"));
        rows[row][index].clone()
    };
    let type_of = |name: &str| page.columns.iter().find(|c| c.name == name).map(|c| c.data_type.as_str()).unwrap().to_owned();
    let expect = |name: &str, text: &str| assert_eq!(cell(0, name), text, "{name}");
    expect("SM", "-32768");
    expect("BI", "9223372036854775807");
    expect("N42", "-12.34");
    expect("D93", "123456.789");
    expect("N184", "12345678901234.5678");
    expect("F", "1.5");
    expect("D", "3.141592653589793");
    expect("CU", "h\u{e9}llo");
    expect("VU", "\u{dc}n\u{ef}\u{20ac} \u{65e5}\u{672c}\u{8a9e}");
    expect("VW", "caf\u{e9} \u{20ac}");
    expect("OC", "X'DEADBEEF'");
    expect("OV", "X'0001FF'");
    // A `CHARACTER SET NONE` column holds bytes as they were stored: these are not UTF-8.
    expect("VN", "\u{e9}\u{fffd}");
    expect("BO", "true");
    expect("DT", "2024-02-29");
    // TIME is a time of day: no date of today in front of it.
    expect("TM", "23:59:59.123400");
    expect("TS", "2024-02-29T23:59:59.123400");
    expect("BT", "blob text");
    expect("BB", "X'0A0B'");
    expect("AR", "NULL");
    assert_eq!(type_of("SM"), "SMALLINT");
    assert_eq!(type_of("N42"), "NUMERIC(4,2)");
    assert_eq!(type_of("N184"), "NUMERIC(18,4)");
    assert_eq!(type_of("VU"), "VARCHAR(30)");
    assert_eq!(type_of("VN"), "VARCHAR(20) CHARACTER SET NONE");
    assert_eq!(type_of("OC"), "CHAR(4) CHARACTER SET OCTETS");
    assert_eq!(type_of("BT"), "BLOB SUB_TYPE TEXT");
    assert_eq!(type_of("BB"), "BLOB SUB_TYPE BINARY");
    if v4 {
        expect("I128", "170141183460469231731687303715884105727");
        expect("N3810", "1234567890123456789012345678.1234567890");
        expect("DF16", "12345678901.23456");
        expect("DF34", "12345678901.23456789012345678901234");
        expect("TTZ", "12:30:45.1234 +02:00");
        expect("TSTZ", "2024-02-29 23:59:59.1234 Europe/Berlin");
        assert_eq!(type_of("I128"), "INT128");
        assert_eq!(type_of("N3810"), "NUMERIC(38,10)");
        assert_eq!(type_of("DF34"), "DECFLOAT(34)");
        assert_eq!(type_of("TSTZ"), "TIMESTAMP WITH TIME ZONE");
    }
    // The row of NULLs.
    for column in &page.columns {
        if column.name != "ID" {
            assert_eq!(cell(1, &column.name), "NULL", "{} of the NULL row", column.name);
        }
    }
    // An array is a marker, and a value read through the array API is not needed to show the row.
    ok(conn.exec(&format!("UPDATE {} SET id = id WHERE id = 1", table.name)));
    // The bytes that were not UTF-8 did not leave the connection mid-row: it still answers.
    assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1");
    // The special values of a decimal float, and a TIME next to its date.
    if v4 {
        let special = first_row(
            &mut conn,
            "SELECT CAST('Infinity' AS DECFLOAT(34)), CAST('-NaN' AS DECFLOAT(34)), CAST('1E+3' AS DECFLOAT(34)), CAST('0.00001' AS DECFLOAT(34)) FROM RDB$DATABASE",
        );
        assert_eq!(special, ["Infinity", "-NaN", "1E+3", "0.00001"]);
    }
    assert_eq!(
        first_row(&mut conn, "SELECT CAST('00:00:00' AS TIME), CAST('0001-01-01' AS DATE), CAST('9999-12-31' AS DATE) FROM RDB$DATABASE"),
        ["00:00:00", "0001-01-01", "9999-12-31"]
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn paging_walks_a_result_in_both_modes_without_repeats() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    // Server-paged: has a top-level ORDER BY. Client-paged: has none, rows are skipped on arrival.
    for (label, sql) in [("ORDER BY", numbers(2500, true)), ("no ORDER BY", numbers(2500, false))] {
        let mut seen = 0_u64;
        let mut offset = 0;
        loop {
            let page = conn.open_page(&sql, offset, 1000, false).unwrap();
            let cells = page_cells(&mut conn, &page);
            if label == "ORDER BY" {
                // The page holds exactly the next numbers, in order: no repeat, no gap.
                let expected: Vec<String> = (offset + 1..=offset + page.row_count).map(|n| n.to_string()).collect();
                assert_eq!(cells, expected, "{label} at offset {offset}");
            }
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
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn two_hundred_thousand_rows_arrive_fast_and_a_page_of_a_huge_result_is_not_read_to_its_end() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (id INTEGER NOT NULL PRIMARY KEY, nm VARCHAR(20), amt NUMERIC(12,2), d DATE, ts TIMESTAMP, f DOUBLE PRECISION)");
    let mut conn = ok(ctx.connect());
    ok(conn.exec(&format!(
        "EXECUTE BLOCK AS DECLARE VARIABLE i INTEGER = 1; BEGIN WHILE (i <= 200000) DO BEGIN \
         INSERT INTO {} VALUES (:i, 'name' || :i, :i * 1.5, DATEADD(:i / 1000 DAY TO DATE '2024-01-01'), TIMESTAMP '2024-01-01 00:00:00', :i / 3.0); \
         i = i + 1; END END",
        table.name
    )));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {}", table.name))), "200000");
    let started = Instant::now();
    let page = conn.open_page(&format!("SELECT * FROM {}", table.name), 0, 100_000, false).unwrap();
    let took = started.elapsed();
    eprintln!("100000 rows, 6 columns: {took:?}");
    assert_eq!((page.row_count, page.flags.truncated), (100_000, true));
    assert!(took < Duration::from_secs(10), "{took:?}");
    // All 200 000 rows, in two walks of pages of 100 000 (client paging skips what came before).
    let started = Instant::now();
    let second = conn.open_page(&format!("SELECT * FROM {}", table.name), 100_000, 100_000, false).unwrap();
    eprintln!("rows 100000..200000: {:?}", started.elapsed());
    assert_eq!(second.row_count, 100_000);
    // A cross join of billions of rows with no ORDER BY: reading it to the end would never return;
    // closing the cursor after the page does.
    let started = Instant::now();
    let page = conn
        .open_page("SELECT a.RDB$FIELD_POSITION AS x FROM RDB$RELATION_FIELDS a, RDB$RELATION_FIELDS b, RDB$RELATION_FIELDS c", 0, 200, false)
        .unwrap();
    assert_eq!((page.row_count, page.flags.truncated), (200, true));
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_script_runs_its_statements_and_blocks_and_routines_run_whole() {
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
        "EXECUTE BLOCK AS DECLARE VARIABLE i INTEGER = 3; BEGIN WHILE (i <= 4) DO BEGIN INSERT INTO {t} VALUES (:i); i = i + 1; END END; INSERT INTO {t} VALUES (5)"
    )));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "5");
    // A block that returns rows is the page.
    let rows = ok(conn.rows("EXECUTE BLOCK RETURNS (n INTEGER) AS BEGIN n = 1; WHILE (n <= 3) DO BEGIN SUSPEND; n = n + 1; END END"));
    assert_eq!(rows, [["1"], ["2"], ["3"]]);
    // `SET TERM` is read, not sent; a procedure is created, called and dropped in one script.
    let name = format!("TX_P_{}", ctx.unique().to_uppercase());
    let script = format!(
        "SET TERM ^ ;\nCREATE PROCEDURE {name} (a INTEGER) RETURNS (b INTEGER) AS BEGIN b = a * 2; SUSPEND; END^\nSET TERM ; ^\n\
         SELECT b AS answer FROM {name}(21);\nDROP PROCEDURE {name}"
    );
    let page = conn.open_page(&script, 0, 10, true).expect("confirmed script");
    assert_eq!(page.columns[0].name, "ANSWER");
    // The same without `SET TERM`: the block of a procedure is one statement anyway.
    let script = format!(
        "CREATE PROCEDURE {name} RETURNS (b INTEGER) AS DECLARE VARIABLE x INTEGER = 4; BEGIN b = x; SUSPEND; END;\nSELECT b FROM {name};\nDROP PROCEDURE {name}"
    );
    let page = conn.open_page(&script, 0, 10, true).expect("confirmed script");
    assert_eq!(page_cells(&mut conn, &page), ["4"]);
    // EXECUTE PROCEDURE with an output, and INSERT .. RETURNING, give a row.
    ok(conn.exec(&format!(
        "CREATE PROCEDURE {name} (a INTEGER) RETURNS (b INTEGER) AS BEGIN b = a + 1; END"
    )));
    assert_eq!(first_row(&mut conn, &format!("EXECUTE PROCEDURE {name}(41)")), ["42"]);
    ok(conn.exec(&format!("DROP PROCEDURE {name}")));
    assert_eq!(first_row(&mut conn, &format!("INSERT INTO {t} VALUES (9) RETURNING a")), ["9"]);
    // The affected-row count of a statement without a result set.
    let page = conn.open_page(&format!("UPDATE {t} SET a = a + 1"), 0, 10, true).unwrap();
    assert_eq!((page.columns.len(), page.total_count), (0, Some(6)));
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn every_statement_commits_unless_the_user_keeps_a_transaction_open() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let mut other = ok(ctx.connect());
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1)")));
    // The other session reads committed rows only (read committed with record versions: it does not wait).
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "committed after the statement");
    ok(conn.exec("SET TRANSACTION"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (2)")));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "2");
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "not committed inside the transaction");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    // After the user's transaction, statements commit again.
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (3)")));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "2");
    // COMMIT keeps what the transaction did; COMMIT RETAIN keeps the transaction too.
    ok(conn.exec("START TRANSACTION"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (4)")));
    ok(conn.exec("COMMIT"));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "3");
    ok(conn.exec("SET TRANSACTION READ COMMITTED"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (5)")));
    ok(conn.exec("COMMIT RETAIN"));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "4");
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (6)")));
    ok(conn.exec("ROLLBACK RETAIN"));
    ok(conn.exec("COMMIT"));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "4");
    // A savepoint also keeps the transaction open, and rolls back to itself.
    ok(conn.exec("SAVEPOINT sp1"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (7)")));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "4", "a savepoint opens a transaction");
    ok(conn.exec("ROLLBACK TO SAVEPOINT sp1"));
    ok(conn.exec("COMMIT"));
    assert_eq!(ok(other.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "4");
    // A transaction that cannot be opened with what the text says is refused, and a second one too.
    let (code_, _, message) = code(conn.open_page("SET TRANSACTION RESERVING x FOR SHARED READ", 0, 10, true));
    assert_eq!(code_, "query.bad_request", "{message}");
    ok(conn.exec("SET TRANSACTION"));
    let (code_, _, _) = code(conn.open_page("SET TRANSACTION", 0, 10, true));
    assert_eq!(code_, "query.bad_request");
    ok(conn.exec("ROLLBACK"));
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_query_leaves_no_locks_between_calls() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let mut other = ok(ctx.connect());
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1)")));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    // A DDL statement of another session needs the table: it would fail on a reader's open transaction.
    ok(other.exec(&format!("ALTER TABLE {t} ADD b INTEGER")));
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn cancel_stops_a_running_statement_and_the_session_survives() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    ok(conn.exec("SET TRANSACTION"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (7)")));
    for sql in [
        "SELECT COUNT(*) FROM RDB$RELATION_FIELDS a, RDB$RELATION_FIELDS b, RDB$FIELDS c WHERE a.RDB$FIELD_POSITION + b.RDB$FIELD_POSITION + c.RDB$FIELD_TYPE < 0"
            .to_owned(),
        "EXECUTE BLOCK AS DECLARE VARIABLE i BIGINT = 0; BEGIN WHILE (i < 4000000000) DO i = i + 1; END".to_owned(),
    ] {
        let running = ok(conn.spawn_query(&sql));
        std::thread::sleep(Duration::from_millis(700));
        let started = Instant::now();
        conn.cancel(running.operation.id()).unwrap();
        let (code_, retryable, message) = code(conn.join(running, Duration::from_secs(15)));
        assert_eq!((code_.as_str(), retryable), ("query.cancelled", false), "{sql}: {message}");
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    }
    // The open transaction is still there: a cancel is not a reconnect.
    assert_eq!(ok(conn.scalar(&format!("SELECT a FROM {t}"))), "7");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0");
    // A cancel that arrives when nothing runs does nothing to the next statement.
    let idle = ok(conn.spawn_query("SELECT 1 FROM RDB$DATABASE"));
    let id = idle.operation.id();
    let _ = conn.join(idle, Duration::from_secs(10));
    let _ = conn.cancel(id);
    assert_eq!(ok(conn.scalar("SELECT 2 FROM RDB$DATABASE")), "2");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_read_only_run_refuses_whatever_could_write_and_runs_in_a_read_only_transaction() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    for sql in [
        format!("DELETE FROM {t} WHERE 1 = 0"),
        "EXECUTE BLOCK AS BEGIN END".to_owned(),
        "CREATE TABLE tx_nope (a INTEGER)".to_owned(),
        "SELECT 1 FROM RDB$DATABASE; COMMIT".to_owned(),
        format!("SELECT 1 FROM RDB$DATABASE; UPDATE {t} SET a = 1"),
        "SET TRANSACTION".to_owned(),
    ] {
        let (code_, _, message) = code(conn.open_page_with(&sql, 0, 10, json!({"read_only": true})));
        assert_eq!(code_, "query.read_only_violation", "{sql}: {message}");
    }
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0");
    let page = conn
        .open_page_with("SELECT 1 AS a FROM RDB$DATABASE; SELECT 2 AS a FROM RDB$DATABASE", 0, 10, json!({"read_only": true}))
        .unwrap();
    assert_eq!(page.row_count, 1);
    // A selectable procedure that writes is stopped by the server: the transaction is READ ONLY.
    let name = format!("TX_W_{}", ctx.unique().to_uppercase());
    ok(conn.exec(&format!(
        "CREATE PROCEDURE {name} RETURNS (x INTEGER) AS BEGIN INSERT INTO {t} VALUES (1); x = 1; SUSPEND; END"
    )));
    let result = conn.open_page_with(&format!("SELECT x FROM {name}"), 0, 10, json!({"read_only": true}));
    eprintln!("read-only run of a writing procedure: {:?}", result.as_ref().map(|page| page.row_count).map_err(|e| e.to_string()));
    assert!(result.is_err(), "the READ ONLY transaction must refuse the write");
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "0");
    ok(conn.exec(&format!("DROP PROCEDURE {name}")));
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_server_error_is_the_servers_message_without_credentials_and_the_session_goes_on() {
    let uri = uri();
    let ctx = load(&uri);
    let mut conn = ok(ctx.connect());
    let (code_, _, message) = code(conn.open_page("SELECT * FROM no_such_table_here", 0, 10, false));
    assert_eq!(code_, "query.failed");
    assert!(message.contains("NO_SUCH_TABLE_HERE") && message.contains("Table unknown"), "{message}");
    assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1");
    // A failed script leaves no half-run unit behind (the statement that failed is undone, the earlier ones kept).
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER NOT NULL PRIMARY KEY)");
    let t = &table.name;
    assert!(conn.open_page(&format!("INSERT INTO {t} VALUES (1); INSERT INTO {t} VALUES (1)"), 0, 10, true).is_err());
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    let password = uri.split_once('@').and_then(|(head, _)| head.rsplit_once(':')).map(|(_, p)| p.to_owned()).unwrap_or_default();
    assert!(password.is_empty() || !message.contains(&password));
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_forced_off_attachment_is_a_lost_connection() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let mut admin = ok(ctx.connect());
    let id = ok(conn.scalar("SELECT CURRENT_CONNECTION FROM RDB$DATABASE"));
    ok(admin.exec(&format!("DELETE FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = {id}")));
    std::thread::sleep(Duration::from_millis(500));
    let (code_, _, _) = code(conn.open_page("SELECT 1 FROM RDB$DATABASE", 0, 10, false));
    assert_eq!(code_, "query.not_connected");
    let (code_, _, _) = code(conn.open_page("SELECT 1 FROM RDB$DATABASE", 0, 10, false));
    assert_eq!(code_, "query.not_connected");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn connecting_wrongly_fails_in_bounded_time() {
    let uri = uri();
    let ctx = load(&uri);
    let (head, tail) = uri.split_once('@').expect("uri has credentials");
    let user = head.split_once("://").unwrap().1.split(':').next().unwrap();
    let scheme = head.split_once("://").unwrap().0;
    // Wrong password: the server's refusal, quickly, and no password in the message.
    let bad = format!("{scheme}://{user}:definitely-not-the-password@{tail}");
    let started = Instant::now();
    let result = ctx.connect_to(&bad);
    let message = match result {
        Err(Failure::Fail(message)) => message,
        other => panic!("a wrong password must not connect: {:?}", other.map(|_| ())),
    };
    assert!(!message.contains("definitely-not-the-password"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    // A database that does not exist.
    let (host_port, path) = tail.split_once('/').unwrap();
    let missing = format!("{head}@{host_port}/{}", path.replacen(".fdb", "-nope.fdb", 1));
    let started = Instant::now();
    assert!(ctx.connect_to(&missing).is_err());
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    // A port nobody listens on: refused at once, never a hang.
    let host = host_port.split(':').next().unwrap();
    let dead = format!("{head}@{host}:1/{path}");
    let started = Instant::now();
    assert!(ctx.connect_to(&dead).is_err());
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    // A listener that accepts and never answers: the connect timeout ends the login.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = silent.local_addr().unwrap().port();
    let hang = with_option(&format!("{head}@127.0.0.1:{port}/{path}"), "connect_timeout=2");
    let started = Instant::now();
    assert!(ctx.connect_to(&hang).is_err());
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    // An address that drops the packets: the connect to it is bounded too.
    let blackhole = with_option(&format!("{head}@10.255.255.1:3050/{path}"), "connect_timeout=3");
    let started = Instant::now();
    assert!(ctx.connect_to(&blackhole).is_err());
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

/// A relay to `target` that cuts both directions once `limit` bytes came back from the server: what a
/// server killed in the middle of a reply looks like to a client.
fn cutting_relay(target: &str, limit: usize) -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let target = target.to_owned();
    let thread = std::thread::spawn(move || {
        let (client, _) = listener.accept().unwrap();
        let server = TcpStream::connect(&target).unwrap();
        let (mut client_in, mut client_out) = (client.try_clone().unwrap(), client);
        let (mut server_in, mut server_out) = (server.try_clone().unwrap(), server);
        let up = std::thread::spawn(move || {
            let mut buffer = [0u8; 8192];
            while let Ok(n) = client_in.read(&mut buffer) {
                if n == 0 || server_out.write_all(&buffer[..n]).is_err() {
                    break;
                }
            }
            let _ = server_out.shutdown(std::net::Shutdown::Both);
        });
        let mut seen = 0;
        let mut buffer = [0u8; 8192];
        while let Ok(n) = server_in.read(&mut buffer) {
            if n == 0 {
                break;
            }
            seen += n;
            if seen > limit {
                // Part of this chunk goes out: the client is left in the middle of a reply.
                let _ = client_out.write_all(&buffer[..n / 2]);
                break;
            }
            if client_out.write_all(&buffer[..n]).is_err() {
                break;
            }
        }
        let _ = client_out.shutdown(std::net::Shutdown::Both);
        let _ = server_in.shutdown(std::net::Shutdown::Both);
        let _ = up.join();
    });
    (port, thread)
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_server_that_goes_away_in_the_middle_of_a_fetch_is_a_lost_connection_in_bounded_time() {
    let uri = uri();
    let ctx = load(&uri);
    let (head, tail) = uri.split_once('@').unwrap();
    let (host_port, path) = tail.split_once('/').unwrap();
    // The login and the setup take a few thousand bytes; the fetch sends megabytes.
    let (port, relay) = cutting_relay(host_port, 400_000);
    let mut conn = ok(ctx.connect_to(&format!("{head}@127.0.0.1:{port}/{path}")));
    let started = Instant::now();
    let result = conn.open_page(&numbers(100_000, false), 0, 100_000, false);
    let (code_, _, message) = code(result);
    eprintln!("cut in the middle of a fetch: {code_} after {:?}: {message}", started.elapsed());
    assert_eq!(code_, "query.not_connected");
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    // The session is closed for good: every later call says so, at once.
    let started = Instant::now();
    let (code_, _, _) = code(conn.open_page("SELECT 1 FROM RDB$DATABASE", 0, 10, false));
    assert_eq!(code_, "query.not_connected");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    let _ = relay.join();
    // And a fresh connection works.
    let mut fresh = ok(ctx.connect());
    assert_eq!(ok(fresh.scalar("SELECT 1 FROM RDB$DATABASE")), "1");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_user_name_in_any_case_and_the_options_of_the_uri_connect() {
    let uri = uri();
    let ctx = load(&uri);
    let (scheme, rest) = uri.split_once("://").unwrap();
    let lower = format!("{scheme}://{}", rest.replacen("SYSDBA", "sysdba", 1));
    let variants = vec![
        ("lower-case user", lower.clone()),
        ("wire_crypt=enabled", with_option(&uri, "wire_crypt=enabled")),
        ("charset=WIN1252", with_option(&uri, "charset=WIN1252")),
        ("charset=NONE", with_option(&uri, "charset=none")),
        ("role", with_option(&uri, "role=RDB$ADMIN")),
    ];
    for (label, uri) in variants {
        let mut conn = ctx.connect_to(&uri).unwrap_or_else(|failure| panic!("{label}: {failure:?}"));
        assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1", "{label}");
    }
    // The user name is the server's, whatever case it was written in.
    let mut conn = ok(ctx.connect_to(&lower));
    assert_eq!(ok(conn.scalar("SELECT CURRENT_USER FROM RDB$DATABASE")), "SYSDBA");
    // A charset that is not WIN1252 shows its text as the server converts it.
    let mut conn = ok(ctx.connect_to(&with_option(&uri, "charset=WIN1252")));
    assert_eq!(ok(conn.scalar("SELECT CAST(x'E9' AS CHAR(1) CHARACTER SET WIN1252) FROM RDB$DATABASE")), "\u{e9}");
    if let Ok(required) = std::env::var("TABLEX_TEST_FIREBIRD_REQUIRED_URI") {
        // A server that requires encryption, with its default plugins: a client that refuses it is refused.
        let mut conn = ok(ctx.connect_to(&required));
        assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1");
        if major(&mut conn) >= 4 {
            // The server's own first plugin (the default list is ChaCha64, ChaCha, Arc4).
            assert_eq!(wire_plugin(&mut conn), "ChaCha64");
        }
        let mut conn = ok(ctx.connect_to(&with_option(&required, "wire_crypt=required")));
        assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1");
        assert!(ctx.connect_to(&with_option(&required, "wire_crypt=disabled")).is_err());
    }
}

/// A scalar of the session, to know how the wire of the connection is encrypted (Firebird 4 and later
/// tell it in the monitoring tables).
fn wire_plugin(conn: &mut Conn<'_>) -> String {
    ok(conn.scalar(
        "SELECT COALESCE(MON$WIRE_CRYPT_PLUGIN, '-') FROM MON$ATTACHMENTS WHERE MON$ATTACHMENT_ID = CURRENT_CONNECTION",
    ))
}

/// The server of `uri` lets a client that wants no encryption in (`WireCrypt = Enabled` or `Disabled`; a
/// `Required` server, the default of the stock Firebird 4 and 5 images, refuses it).
fn takes_no_encryption(ctx: &Ctx<'_>, uri: &str) -> bool {
    match ctx.connect_to(&with_option(uri, "wire_crypt=disabled")) {
        Ok(_) => true,
        Err(Failure::Fail(message)) if message.contains("ncompatible wire encryption") => false,
        Err(failure) => panic!("{failure:?}"),
    }
}

/// A connection works: a scalar, and a fetch of many packets (the cipher goes on through them).
fn works(conn: &mut Conn<'_>, label: &str) {
    assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1", "{label}");
    let page = conn.open_page(&numbers(30_000, false), 0, 30_000, false).unwrap_or_else(|e| panic!("{label}: {e:?}"));
    assert_eq!(page.row_count, 30_000, "{label}");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI and a server with one wire encryption plugin"]
fn a_server_with_one_wire_encryption_plugin_connects_with_it() {
    let ctx = load(&uri());
    let mut ran = Vec::new();
    for (env, plugin) in [
        ("TABLEX_TEST_FIREBIRD_ARC4_URI", "Arc4"),
        ("TABLEX_TEST_FIREBIRD_CHACHA_URI", "ChaCha"),
        ("TABLEX_TEST_FIREBIRD_CHACHA64_URI", "ChaCha64"),
    ] {
        let Ok(uri) = std::env::var(env) else { continue };
        // WireCrypt = Required on the server: the default client and one that insists both connect,
        // with the plugin the server lists, and one that wants no encryption is refused.
        for (label, uri) in [("default", uri.clone()), ("required", with_option(&uri, "wire_crypt=required"))] {
            let mut conn = ctx.connect_to(&uri).unwrap_or_else(|failure| panic!("{plugin} {label}: {failure:?}"));
            works(&mut conn, &format!("{plugin} {label}"));
            if major(&mut conn) >= 4 {
                assert_eq!(wire_plugin(&mut conn), plugin, "{label}");
            }
        }
        assert!(ctx.connect_to(&with_option(&uri, "wire_crypt=disabled")).is_err(), "{plugin} disabled");
        ran.push(plugin);
    }
    assert!(!ran.is_empty(), "set TABLEX_TEST_FIREBIRD_ARC4_URI, ..._CHACHA_URI or ..._CHACHA64_URI");
    eprintln!("connected with: {ran:?}");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_login_without_wire_encryption_connects() {
    let uri = uri();
    let ctx = load(&uri);
    // The client asks for no encryption of a server that lets it (`Enabled`; not a `Required` one).
    if takes_no_encryption(&ctx, &uri) {
        let mut conn = ok(ctx.connect_to(&with_option(&uri, "wire_crypt=disabled")));
        works(&mut conn, "wire_crypt=disabled");
        if major(&mut conn) >= 4 {
            assert_eq!(wire_plugin(&mut conn), "-");
        }
    } else {
        eprintln!("the server of TABLEX_TEST_FIREBIRD_URI has WireCrypt = Required: asking it for no encryption was not tried");
    }
    // A server with WireCrypt = Disabled, asked with every setting that allows it.
    if let Ok(disabled) = std::env::var("TABLEX_TEST_FIREBIRD_DISABLED_URI") {
        for (label, uri) in [("default", disabled.clone()), ("wire_crypt=disabled", with_option(&disabled, "wire_crypt=disabled"))] {
            let mut conn = ctx.connect_to(&uri).unwrap_or_else(|failure| panic!("WireCrypt = Disabled, {label}: {failure:?}"));
            works(&mut conn, label);
        }
        // A client that insists on encryption is refused, and says so.
        assert!(ctx.connect_to(&with_option(&disabled, "wire_crypt=required")).is_err());
    } else {
        eprintln!("no TABLEX_TEST_FIREBIRD_DISABLED_URI: the server with WireCrypt = Disabled was not tried");
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn the_navigator_lists_every_object_kind_and_describe_prints_the_ddl() {
    let ctx = load(&uri());
    let scratch = ok(ctx.scratch(true));
    let mut conn = ok(ctx.connect());
    let database = ok(conn.scalar(&current_database_query())).trim().to_owned();
    let v4 = major(&mut conn) >= 4;
    let cleanup = |conn: &mut Conn<'_>| {
        // What `drop_scratch` leaves (it drops tables, views, triggers and procedures).
        for sql in [
            "DROP PACKAGE BODY pk1", "DROP PACKAGE pk1", "DROP FUNCTION f1", "DROP PROCEDURE p1", "DROP TABLE ids", "DROP TABLE gtt1",
            "DROP DOMAIN money_d", "DROP EXCEPTION e_bad", "DROP SEQUENCE seq1",
        ] {
            let _ = conn.exec(sql);
        }
    };
    cleanup(&mut conn);
    for sql in [
        "CREATE VIEW v_items AS SELECT tenant, id FROM items".to_owned(),
        if v4 { "CREATE SEQUENCE seq1 START WITH 3 INCREMENT BY 2" } else { "CREATE SEQUENCE seq1" }.to_owned(),
        "CREATE DOMAIN money_d AS NUMERIC(12,2) DEFAULT 0 NOT NULL CHECK (VALUE >= 0)".to_owned(),
        "CREATE EXCEPTION e_bad 'it''s bad'".to_owned(),
        "CREATE PROCEDURE p1 (a INTEGER, b VARCHAR(10) = 'x') RETURNS (c INTEGER) AS BEGIN c = a; SUSPEND; END".to_owned(),
        "CREATE FUNCTION f1 (a INTEGER) RETURNS INTEGER AS BEGIN RETURN a + 1; END".to_owned(),
        "CREATE TRIGGER trg1 FOR dups ACTIVE BEFORE INSERT OR UPDATE POSITION 3 AS BEGIN new.v = coalesce(new.v, 1); END".to_owned(),
        "CREATE INDEX ix_name ON items (name)".to_owned(),
        "CREATE DESCENDING INDEX ix_qty ON items (qty)".to_owned(),
        "CREATE GLOBAL TEMPORARY TABLE gtt1 (a INTEGER) ON COMMIT PRESERVE ROWS".to_owned(),
        "CREATE TABLE ids (id INTEGER GENERATED BY DEFAULT AS IDENTITY NOT NULL, a VARCHAR(10) CHARACTER SET UTF8 DEFAULT 'x' NOT NULL, \
         b NUMERIC(10,2), g COMPUTED BY (id * 2), m money_d, arr INTEGER[1:3], PRIMARY KEY (id), CONSTRAINT u_a UNIQUE (a), CONSTRAINT ck_b CHECK (b > 0))"
            .to_owned(),
        "COMMENT ON TABLE ids IS 'it''s a table'".to_owned(),
        "COMMENT ON COLUMN ids.a IS 'the a'".to_owned(),
    ] {
        ok(conn.exec(&sql));
    }
    if major(&mut conn) >= 3 {
        ok(conn.exec(
            "CREATE PACKAGE pk1 AS BEGIN FUNCTION pf (a INTEGER) RETURNS INTEGER; END",
        ));
        ok(conn.exec(
            "CREATE PACKAGE BODY pk1 AS BEGIN FUNCTION pf (a INTEGER) RETURNS INTEGER AS BEGIN RETURN a * 3; END END",
        ));
    }
    let list = |conn: &mut Conn<'_>, kind: Option<&str>| -> Vec<(String, String)> {
        let mut payload = json!({"database": database});
        if let Some(kind) = kind {
            payload["kind"] = json!(kind);
        }
        let page = conn
            .nav(&json!({"parent": null, "database": database, "payload": payload, "cursor": null, "limit": 0}))
            .unwrap();
        page.nodes.into_iter().map(|node| (node.kind, node.label)).collect()
    };
    let has = |nodes: &[(String, String)], kind: &str, label: &str| nodes.iter().any(|(k, l)| k == kind && l.eq_ignore_ascii_case(label));
    let relations = list(&mut conn, None);
    for table in ["ITEMS", "REFS", "NOTES", "DUPS", "IDS", "GTT1"] {
        assert!(has(&relations, "table", table), "table {table} in {relations:?}");
    }
    assert!(has(&relations, "view", "V_ITEMS"), "{relations:?}");
    assert!(!relations.iter().any(|(_, label)| label.starts_with("RDB$") || label.starts_with("MON$")), "system tables listed");
    let system = list(&mut conn, Some("system_table"));
    assert!(has(&system, "system_table", "RDB$RELATIONS") && has(&system, "system_table", "MON$ATTACHMENTS"), "{} system tables", system.len());
    assert!(has(&list(&mut conn, Some("procedure")), "procedure", "P1"));
    assert!(has(&list(&mut conn, Some("function")), "function", "F1"));
    assert!(has(&list(&mut conn, Some("trigger")), "trigger", "TRG1"));
    assert!(has(&list(&mut conn, Some("sequence")), "sequence", "SEQ1"));
    assert!(!list(&mut conn, Some("sequence")).iter().any(|(_, label)| label.starts_with("RDB$")), "an identity's generator is listed");
    assert!(has(&list(&mut conn, Some("domain")), "domain", "MONEY_D"));
    assert!(has(&list(&mut conn, Some("exception")), "exception", "E_BAD"));
    assert!(has(&list(&mut conn, Some("package")), "package", "PK1"));
    assert!(list(&mut conn, Some("materialized_view")).is_empty());
    assert!(conn
        .nav(&json!({"parent": null, "database": database, "payload": {"database": database, "kind": "cluster"}, "cursor": null, "limit": 0}))
        .is_err());
    // A function of a package is not a function of the database.
    assert!(!has(&list(&mut conn, Some("function")), "function", "PF"));

    // The columns of a table, through the table's node.
    let columns = conn
        .nav(&json!({"parent": null, "database": database, "payload": {"database": database, "object": "ids"}, "cursor": null, "limit": 0}))
        .unwrap();
    let labels: Vec<&str> = columns.nodes.iter().map(|node| node.label.as_str()).collect();
    assert_eq!(labels, ["ID", "A", "B", "G", "M", "ARR"]);
    let subtitles: Vec<&str> = columns.nodes.iter().map(|node| node.subtitle.as_deref().unwrap_or("")).collect();
    assert_eq!(subtitles, ["INTEGER", "VARCHAR(10)", "NUMERIC(10,2)", "BIGINT", "MONEY_D", "INTEGER[1:3]"]);

    // describe: the table
    let described = conn.describe(&json!({"database": database, "object": "IDS"})).unwrap();
    let ddl = described["ddl"].as_str().unwrap();
    eprintln!("{ddl}");
    assert!(ddl.starts_with("CREATE TABLE \"IDS\" ("), "{ddl}");
    for part in [
        "\"ID\" INTEGER GENERATED BY DEFAULT AS IDENTITY NOT NULL",
        "\"A\" VARCHAR(10) CHARACTER SET UTF8 DEFAULT 'x' NOT NULL",
        "\"B\" NUMERIC(10,2)",
        "\"G\" COMPUTED BY",
        "\"M\" MONEY_D",
        "CONSTRAINT \"U_A\" UNIQUE (\"A\")",
        "COMMENT ON TABLE \"IDS\" IS 'it''s a table';",
        "COMMENT ON COLUMN \"IDS\".\"A\" IS 'the a';",
    ] {
        assert!(ddl.contains(part), "{part} in {ddl}");
    }
    assert!(ddl.contains("PRIMARY KEY (\"ID\")") && ddl.contains("CHECK"), "{ddl}");
    let keys: Vec<String> = described["keys"].as_array().unwrap().iter().map(|key| key["kind"].as_str().unwrap().to_owned()).collect();
    assert!(keys.contains(&"primary_key".into()) && keys.contains(&"unique".into()) && keys.contains(&"check".into()), "{keys:?}");
    // The items table: a composite key, an index each way, refs pointing at it.
    let items = conn.describe(&json!({"database": database, "object": "items"})).unwrap();
    let ddl = items["ddl"].as_str().unwrap();
    assert!(ddl.contains("CREATE INDEX \"IX_NAME\" ON \"ITEMS\" (\"NAME\");") && ddl.contains("CREATE DESCENDING INDEX \"IX_QTY\""), "{ddl}");
    assert_eq!(items["references"].as_array().unwrap().len(), 1);
    assert_eq!(items["references"][0]["table"], "REFS");
    assert_eq!(items["references"][0]["columns"], json!(["TENANT", "ITEM_ID"]));
    assert_eq!(items["references"][0]["referenced_columns"], json!(["TENANT", "ID"]));
    let refs = conn.describe(&json!({"database": database, "object": "REFS"})).unwrap();
    assert_eq!(refs["foreign_keys"].as_array().unwrap().len(), 1);
    assert_eq!(refs["foreign_keys"][0]["referenced_table"], "ITEMS");
    // The trigger of a table, with its timing and events.
    let dups = conn.describe(&json!({"database": database, "object": "DUPS"})).unwrap();
    assert_eq!(dups["triggers"][0]["name"], "TRG1");
    assert_eq!(dups["triggers"][0]["timing"], "BEFORE");
    assert_eq!(dups["triggers"][0]["events"], json!(["INSERT", "UPDATE"]));
    assert!(dups["triggers"][0]["definition"].as_str().unwrap().contains("POSITION 3"), "{dups}");
    // A global temporary table, a view and a system table.
    let gtt = conn.describe(&json!({"database": database, "object": "GTT1"})).unwrap();
    assert!(gtt["ddl"].as_str().unwrap().contains("CREATE GLOBAL TEMPORARY TABLE \"GTT1\"") && gtt["ddl"].as_str().unwrap().contains("ON COMMIT PRESERVE ROWS"));
    let view = conn.describe(&json!({"database": database, "object": "V_ITEMS"})).unwrap();
    assert!(view["ddl"].as_str().unwrap().contains("CREATE VIEW \"V_ITEMS\" (\"TENANT\", \"ID\") AS"), "{view}");
    assert!(conn.describe(&json!({"database": database, "object": "RDB$RELATIONS"})).is_ok());
    assert!(conn.describe(&json!({"database": database, "object": "MON$STATEMENTS"})).is_ok());
    // `SELECT *` of a system table with a BLR blob reads.
    assert!(ok(conn.rows("SELECT * FROM RDB$PROCEDURES")).iter().any(|row| row.iter().any(|cell| cell.trim() == "P1")));
    let (code_, _, _) = code(conn.describe(&json!({"database": database, "object": "no_such_thing"})));
    assert_eq!(code_, "describe.not_found");

    // describe: the source of the schema objects
    let source = |conn: &mut Conn<'_>, kind: &str, name: &str| -> String {
        conn.describe(&json!({"database": database, "kind": kind, "name": name}))
            .unwrap_or_else(|e| panic!("{kind} {name}: {e}"))["source"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let procedure = source(&mut conn, "procedure", "P1");
    assert!(procedure.starts_with("CREATE OR ALTER PROCEDURE P1 (A INTEGER, B VARCHAR(10)"), "{procedure}");
    assert!(procedure.contains(" = 'x')\nRETURNS (C INTEGER)\nAS\n"), "{procedure}");
    assert!(procedure.contains("c = a;") && procedure.ends_with(';'), "{procedure}");
    let function = source(&mut conn, "function", "F1");
    assert!(function.starts_with("CREATE OR ALTER FUNCTION F1 (A INTEGER)\nRETURNS INTEGER\nAS\n") && function.contains("RETURN a + 1;"), "{function}");
    let trigger = source(&mut conn, "trigger", "TRG1");
    assert!(trigger.starts_with("CREATE OR ALTER TRIGGER TRG1 FOR DUPS\nACTIVE BEFORE INSERT OR UPDATE POSITION 3\nAS\n"), "{trigger}");
    let sequence = source(&mut conn, "sequence", "SEQ1");
    let expected = if v4 { "CREATE SEQUENCE SEQ1 START WITH 3 INCREMENT BY 2;" } else { "CREATE SEQUENCE SEQ1;" };
    assert!(sequence.starts_with(expected), "{sequence}");
    let domain = source(&mut conn, "domain", "MONEY_D");
    assert!(domain.starts_with("CREATE DOMAIN MONEY_D AS NUMERIC(12,2)") && domain.contains("NOT NULL") && domain.contains("CHECK (VALUE >= 0)"), "{domain}");
    assert_eq!(source(&mut conn, "exception", "E_BAD"), "CREATE EXCEPTION E_BAD 'it''s bad';");
    let package = source(&mut conn, "package", "PK1");
    assert!(package.contains("CREATE OR ALTER PACKAGE PK1") && package.contains("RECREATE PACKAGE BODY PK1") && package.contains("a * 3"), "{package}");
    // What describe prints for a routine runs again: drop the procedure, run its source, call it.
    ok(conn.exec("DROP PROCEDURE p1"));
    ok(conn.exec(&procedure));
    assert_eq!(first_row(&mut conn, "SELECT c FROM p1(5)"), ["5"]);
    cleanup(&mut conn);
    drop(scratch);
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn the_plan_of_a_statement_is_read_without_running_it() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (id INTEGER NOT NULL PRIMARY KEY, a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let database = ok(conn.scalar(&current_database_query()));
    let plan = conn
        .describe(&json!({"database": database, "kind": "plan", "sql": format!("SELECT * FROM {t} WHERE id = 1")}))
        .unwrap();
    eprintln!("{plan}");
    let legacy = plan["legacy"].as_str().expect("a legacy plan");
    assert!(legacy.starts_with("PLAN (") && legacy.contains(t) && legacy.contains("INDEX"), "{legacy}");
    let version = major(&mut conn);
    if version >= 3 {
        let explained = plan["explained"].as_str().expect("an explained plan on Firebird 3 and later");
        assert!(explained.contains(t) && explained.contains("Select Expression"), "{explained}");
    }
    // A statement that is no query has no plan, and nothing ran.
    let plan = conn
        .describe(&json!({"database": database, "kind": "plan", "sql": format!("DELETE FROM {t}")}))
        .unwrap();
    assert!(plan.get("legacy").is_some());
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (1, 1)")));
    conn.describe(&json!({"database": database, "kind": "plan", "sql": format!("DELETE FROM {t}")})).unwrap();
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "a plan is no execution");
    let (code_, _, _) = code(conn.describe(&json!({"database": database, "kind": "plan", "sql": "SELEKT"})));
    assert_eq!(code_, "describe.failed");
    let (code_, _, _) = code(conn.describe(&json!({"database": database, "kind": "plan"})));
    assert_eq!(code_, "describe.bad_request");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn edits_with_and_without_a_key_and_by_the_place_of_a_row() {
    let ctx = load(&uri());
    let keyed = Table::new(&ctx, "CREATE TABLE {t} (id INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, name VARCHAR(20), qty NUMERIC(9,2), ts TIMESTAMP, flag BOOLEAN, bin BLOB SUB_TYPE BINARY)");
    let keyless = Table::new(&ctx, "CREATE TABLE {t} (k INTEGER, v VARCHAR(10))");
    let mut conn = ok(ctx.connect());
    let mutate = |conn: &mut Conn<'_>, table: &str, kind: &str, payload: serde_json::Value| {
        let operation = conn.session.begin_operation().unwrap();
        conn.session.mutate(&engine_driver_api::MutationRequest {
            operation_id: operation.id(),
            kind: kind.into(),
            database: None,
            object: Some(table.to_owned()),
            identity: serde_json::Value::Null,
            payload,
        })
    };
    // insert, with the key the server gave and typed values
    let result = mutate(
        &mut conn,
        &keyed.name,
        "batch",
        json!({"report_inserted_keys": true, "changes": [
            {"op": "insert", "values": {"name": "O'Brien", "qty": "12.50", "ts": "2024-02-29T13:14:15Z", "flag": true, "bin": "0xDEAD"}},
            {"op": "insert", "values": {"name": "b", "qty": null}},
        ]}),
    )
    .unwrap();
    assert_eq!(result.affected_rows, 2);
    assert_eq!(result.inserted_keys.len(), 2);
    assert_ne!(result.inserted_keys[0]["ID"], result.inserted_keys[1]["ID"]);
    let id = result.inserted_keys[0]["ID"].as_str().unwrap().to_owned();
    assert_eq!(
        first_row(&mut conn, &format!("SELECT name, qty, ts, flag, bin FROM {} WHERE id = {id}", keyed.name)),
        ["O'Brien", "12.50", "2024-02-29T13:14:15", "true", "X'DEAD'"]
    );
    // update and delete by the key; a row that is gone, and a key of the wrong shape
    let id_number: i64 = id.parse().unwrap();
    assert_eq!(mutate(&mut conn, &keyed.name, "update", json!({"op": "update", "key": {"id": id_number}, "values": {"name": "x", "qty": "1e2"}})).unwrap().affected_rows, 1);
    assert_eq!(first_row(&mut conn, &format!("SELECT name, qty FROM {} WHERE id = {id}", keyed.name)), ["x", "100.00"]);
    assert_eq!(code(mutate(&mut conn, &keyed.name, "delete", json!({"op": "delete", "key": {"id": 987654}}))).0, "mutation.no_rows_affected");
    assert_eq!(code(mutate(&mut conn, &keyed.name, "update", json!({"op": "update", "key": {"id": id_number}, "values": {"qty": "12; DROP TABLE x"}}))).0, "mutation.invalid_value");
    assert_eq!(mutate(&mut conn, &keyed.name, "delete", json!({"op": "delete", "key": {"id": id_number}})).unwrap().affected_rows, 1);
    // without a key: the caller's own columns, and a change that matches two rows is refused and undone
    ok(conn.exec(&format!("INSERT INTO {} VALUES (1, 'a'); INSERT INTO {} VALUES (1, 'a'); INSERT INTO {} VALUES (2, NULL)", keyless.name, keyless.name, keyless.name)));
    assert_eq!(mutate(&mut conn, &keyless.name, "update", json!({"op": "update", "key": {"k": 2, "v": null}, "values": {"v": "set"}})).unwrap().affected_rows, 1);
    assert_eq!(code(mutate(&mut conn, &keyless.name, "update", json!({"op": "update", "key": {"k": 1, "v": "a"}, "values": {"v": "changed"}}))).0, "mutation.identity_not_unique");
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {} WHERE v = 'a'", keyless.name))), "2");
    // by the place of the row (a RDB$DB_KEY the caller read): one row whatever the data
    let place = ok(conn.scalar(&format!("SELECT FIRST 1 RDB$DB_KEY FROM {} WHERE k = 1", keyless.name)));
    assert!(place.starts_with("X'"), "{place}");
    let hex = format!("0x{}", place.trim_start_matches("X'").trim_end_matches('\''));
    assert_eq!(mutate(&mut conn, &keyless.name, "update", json!({"op": "update", "key": {"RDB$DB_KEY": hex}, "values": {"v": "one"}})).unwrap().affected_rows, 1);
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {} WHERE v = 'one'", keyless.name))), "1");
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {} WHERE v = 'a'", keyless.name))), "1");
    // a failed batch is undone as a whole; inside the user's transaction the change joins it
    assert!(mutate(&mut conn, &keyed.name, "batch", json!({"changes": [
        {"op": "insert", "values": {"name": "first"}}, {"op": "update", "key": {"id": 987654}, "values": {"name": "no"}}]})).is_err());
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {} WHERE name = 'first'", keyed.name))), "0");
    ok(conn.exec("SET TRANSACTION"));
    mutate(&mut conn, &keyed.name, "insert", json!({"op": "insert", "values": {"name": "joined"}})).unwrap();
    assert!(mutate(&mut conn, &keyed.name, "insert", json!({"op": "insert", "values": {"id": 1000}})).is_ok());
    assert!(mutate(&mut conn, &keyed.name, "insert", json!({"op": "insert", "values": {"id": 1000}})).is_err());
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {} WHERE name = 'joined' OR id = 1000", keyed.name))), "2");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {} WHERE name = 'joined' OR id = 1000", keyed.name))), "0");
    // what is not a base table is not edited
    assert_eq!(code(mutate(&mut conn, "RDB$RELATIONS", "insert", json!({"op": "insert", "values": {"RDB$RELATION_NAME": "X"}}))).0, "mutation.failed");
}

/// A selectable procedure that writes a row into `table` for each of the 3 rows it returns.
fn writing_procedure(conn: &mut Conn<'_>, name: &str, table: &str) {
    ok(conn.exec(&format!(
        "CREATE PROCEDURE {name} RETURNS (x INTEGER) AS BEGIN \
           x = 1; WHILE (x <= 3) DO BEGIN INSERT INTO {table} VALUES (:x); SUSPEND; x = x + 1; END END"
    )));
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_read_only_run_inside_the_users_transaction_is_undone_and_the_users_work_stays() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let name = format!("TX_W_{}", ctx.unique().to_uppercase());
    writing_procedure(&mut conn, &name, t);
    ok(conn.exec("SET TRANSACTION"));
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (100)")));
    // The transaction is the user's and cannot be made READ ONLY: the text runs in a savepoint that is rolled back to.
    let page = conn
        .open_page_with(&format!("SELECT x FROM {name}"), 0, 10, json!({"read_only": true}))
        .expect("the run is not refused: the writes are undone");
    assert_eq!(page.row_count, 3);
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "only the user's own row is left");
    // The same run twice, and a failing one: the user's transaction is intact each time.
    for sql in [format!("SELECT x FROM {name}"), format!("SELECT x / 0 FROM {name}")] {
        let _ = conn.open_page_with(&sql, 0, 10, json!({"read_only": true}));
        assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1", "{sql}");
    }
    ok(conn.exec("COMMIT"));
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    // Without `read_only` the same procedure writes, and the write is committed.
    assert_eq!(conn.open_page_with(&format!("SELECT x FROM {name}"), 0, 10, json!({})).unwrap().row_count, 3);
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "4");
    ok(conn.exec(&format!("DROP PROCEDURE {name}")));
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn a_page_after_the_first_runs_read_only_so_a_writing_procedure_is_not_run_again() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (a INTEGER)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    let name = format!("TX_W_{}", ctx.unique().to_uppercase());
    writing_procedure(&mut conn, &name, t);
    // Offset 0 is the user's query: it runs, writes included.
    let page = conn.open_page(&format!("SELECT x FROM {name} ORDER BY x"), 0, 2, false).unwrap();
    assert_eq!(page.row_count, 2);
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "3");
    // The next pages run READ ONLY, paged by the server (ORDER BY) or by skipping rows: both are refused, nothing is repeated.
    for sql in [format!("SELECT x FROM {name} ORDER BY x"), format!("SELECT x FROM {name}")] {
        let (code_, _, message) = code(conn.open_page(&sql, 2, 2, false));
        assert_eq!(code_, "query.not_pageable", "{sql}: {message}");
        assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "3", "{sql}");
    }
    // Inside the user's own transaction the page runs in a savepoint that is undone: it is served, and writes nothing.
    ok(conn.exec("SET TRANSACTION"));
    let page = conn.open_page(&format!("SELECT x FROM {name}"), 2, 2, false).expect("served from a savepoint");
    assert_eq!(page.row_count, 1);
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "3");
    ok(conn.exec("ROLLBACK"));
    // A plain read pages at any offset, and leaves no read-only transaction behind.
    assert_eq!(conn.open_page("SELECT 1 AS a FROM RDB$DATABASE", 0, 10, false).unwrap().row_count, 1);
    ok(conn.exec(&format!("INSERT INTO {t} VALUES (9)")));
    ok(conn.exec(&format!("DROP PROCEDURE {name}")));
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn blobs_of_fifty_megabytes_are_refused_in_a_page_while_they_arrive_and_skipped_rows_cost_none() {
    let ctx = load(&uri());
    let table = Table::new(&ctx, "CREATE TABLE {t} (id INTEGER NOT NULL PRIMARY KEY, b BLOB SUB_TYPE TEXT)");
    let t = &table.name;
    let mut conn = ok(ctx.connect());
    // One row of 50 000 000 bytes (6250 pieces of 8000, joined by `LIST`). Copying such a blob is slow on the
    // server, so the query repeats the one stored blob in 24 rows: the client reads it for every row, as it would 24.
    ok(conn.exec(&format!(
        "INSERT INTO {t} (id, b) SELECT 1, LIST(LPAD('', 8000, 'x'), '') \
         FROM (SELECT FIRST 6250 1 AS one FROM RDB$TYPES a, RDB$TYPES b)"
    )));
    let rows = format!("SELECT FIRST 24 r.RDB$TYPE AS id, t.b FROM {t} t, RDB$TYPES r");
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM ({rows})"))), "24");
    // The default page (200 rows): refused, in bounded time, with the way out; the session goes on.
    let started = Instant::now();
    let (code_, _, message) = code(conn.open_page(&rows, 0, 0, false));
    eprintln!("blobs over the page limit after {:?}: {message}", started.elapsed());
    assert_eq!(code_, "query.failed");
    assert!(message.contains("BLOB") && message.contains("SUBSTRING"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(120), "{:?}", started.elapsed());
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}"))), "1");
    // Rows before the offset are skipped without their blobs: 22 of them are 1.1 GB that are never read.
    let started = Instant::now();
    let page = conn.open_page(&rows, 22, 2, false).expect("the skipped rows cost no blob");
    assert_eq!(page.row_count, 2);
    eprintln!("a page after 22 skipped rows of 50 MB blobs: {:?}", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(60), "{:?}", started.elapsed());
    // The rest of a script's first result is dropped the same way.
    let started = Instant::now();
    let page = conn
        .open_page(&format!("{rows}; SELECT 1 AS one FROM RDB$DATABASE"), 0, 1, true)
        .expect("a drained result costs no blob");
    assert_eq!(page.row_count, 1);
    eprintln!("a drained script result: {:?}", started.elapsed());
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn the_fixtures_drop_everything_only_where_it_made_its_marker() {
    use engine_driver_conformance::{Scratch, SqlFixture};
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    let scratch = Scratch { name: "CF_MARKER_TEST".into(), database: String::new() };
    let table = format!("TX_KEEP_{}", ctx.unique().to_uppercase());
    // Start from a database without the marker (a left-over of an earlier test is removed first).
    for sql in FirebirdFixture.drop_scratch(&scratch) {
        let _ = conn.exec(&sql);
    }
    ok(conn.exec(&format!("CREATE TABLE {table} (a INTEGER)")));
    // Without the marker the statement refuses, says why, and drops nothing.
    for sql in FirebirdFixture.drop_scratch(&scratch) {
        let Err(Failure::Fail(message)) = conn.exec(&sql) else { panic!("the drop must be refused: {sql}") };
        assert!(message.contains("drop_scratch refused"), "{message}");
    }
    assert_eq!(ok(conn.scalar(&format!("SELECT COUNT(*) FROM {table}"))), "0");
    // The fixture's own scratch makes the marker; then the drop removes every user object, the marker included.
    for sql in FirebirdFixture.create_scratch(&scratch) {
        ok(conn.exec(&sql));
    }
    for sql in FirebirdFixture.drop_scratch(&scratch) {
        ok(conn.exec(&sql));
    }
    assert!(conn.exec(&format!("SELECT COUNT(*) FROM {table}")).is_err(), "the table is gone");
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn the_server_takes_q_strings_and_the_driver_reads_them_as_one_string() {
    let ctx = load(&uri());
    let mut conn = ok(ctx.connect());
    // Firebird takes `q'X…X'` (checked on 3.0, 4.0 and 5.0), and its `;` and `--` are no terminator and no comment.
    for (literal, value) in [
        ("q'{a;b -- c}'", "a;b -- c"),
        ("q'[it's]'", "it's"),
        ("Q'(x)y)'", "x)y"),
        ("q'<a>b>'", "a>b"),
        ("q'#a'b#'", "a'b"),
    ] {
        assert_eq!(ok(conn.scalar(&format!("SELECT {literal} FROM RDB$DATABASE"))), value, "{literal}");
    }
    // One statement: the page is that one's row, not a script cut at the `;` inside the string.
    let page = conn.open_page("SELECT q'{a;b}' AS s FROM RDB$DATABASE; ", 0, 10, false).unwrap();
    assert_eq!(page_cells(&mut conn, &page), ["a;b"]);
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn the_session_reports_the_wire_encryption_it_was_given() {
    let uri = uri();
    let ctx = load(&uri);
    if major(&mut ok(ctx.connect())) < 4 {
        // `MON$WIRE_CRYPT_PLUGIN` is Firebird 4's: Firebird 3 can only be asked to connect.
        let mut conn = ok(ctx.connect_to(&with_option(&uri, "wire_crypt=required")));
        assert_eq!(ok(conn.scalar("SELECT 1 FROM RDB$DATABASE")), "1");
        return;
    }
    // A server that encrypts (`WireCrypt = Enabled` or `Required`, the default plugins `ChaCha64, ChaCha, Arc4`):
    // `required` and `enabled` are met with its first plugin.
    for option in ["wire_crypt=required", "wire_crypt=enabled"] {
        let mut conn = ok(ctx.connect_to(&with_option(&uri, option)));
        assert_eq!(wire_plugin(&mut conn), "ChaCha64", "{option}");
    }
    // A client that asks for none gets none from a server that lets it (a `Required` one refuses it).
    if takes_no_encryption(&ctx, &uri) {
        let mut conn = ok(ctx.connect_to(&with_option(&uri, "wire_crypt=disabled")));
        assert_eq!(wire_plugin(&mut conn), "-");
    }
}
