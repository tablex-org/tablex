//! Tests against a live Db2 LUW server. All `#[ignore]`: run with
//! `TABLEX_TEST_DB2_URI=db2://user:password@host:port/DATABASE cargo test -p engine-drda -- --include-ignored --test-threads=1`.
//! `Security::Auto` sends no clear password outside TLS, so against a server that does not encrypt logins (the
//! default, `TABLEX_TEST_DB2_AUTH=server`) the connections here ask for `Security::Plain`.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use engine_drda::{Authentication, Config, Connection, Error, Security, SqlType, TlsConfig, Value};

fn config() -> Config {
    let uri = std::env::var("TABLEX_TEST_DB2_URI").expect("set TABLEX_TEST_DB2_URI=db2://user:password@host:port/DATABASE");
    let url = url::Url::parse(&uri).expect("TABLEX_TEST_DB2_URI is not a URL");
    let decode = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8().unwrap().into_owned();
    let mut cfg = Config::new(
        url.host_str().unwrap(),
        url.port().unwrap_or(50000),
        url.path().trim_start_matches('/'),
        decode(url.username()),
        decode(url.password().unwrap_or("")),
    );
    cfg.security = if server_requires_encryption() { Security::Auto } else { Security::Plain };
    cfg
}

fn connect() -> Connection {
    Connection::connect(&config()).unwrap_or_else(|e| panic!("connect: {e}"))
}

fn render(conn: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let mut cursor = conn.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut rows = Vec::new();
    cursor.for_each(|row| rows.push(row.iter().map(|v| v.to_string()).collect())).unwrap_or_else(|e| panic!("{sql}: {e}"));
    rows
}

fn drop_quietly(conn: &mut Connection, table: &str) {
    let _ = conn.execute(&format!("drop table {table}"));
    let _ = conn.commit();
}

#[test]
#[ignore]
fn connects_and_reports_the_server() {
    let conn = connect();
    let info = conn.server_info();
    eprintln!("server: {info:?}");
    assert!(info.product_id.starts_with("SQL"), "{info:?}");
    assert_eq!(info.ccsid_sbc, 1208);
    conn.close().unwrap();
}

#[test]
#[ignore]
fn wrong_password_and_unknown_user() {
    let mut cfg = config();
    cfg.password = "definitely-not-the-password".into();
    match Connection::connect(&cfg) {
        Err(Error::Auth(a)) => eprintln!("wrong password: {}", Error::Auth(a)),
        other => panic!("expected an authentication error, got {:?}", other.map(|_| ())),
    }
    let mut cfg = config();
    cfg.user = "nosuchuser".into();
    match Connection::connect(&cfg) {
        Err(Error::Auth(a)) => eprintln!("unknown user: {}", Error::Auth(a)),
        other => panic!("expected an authentication error, got {:?}", other.map(|_| ())),
    }
}

#[test]
#[ignore]
fn unknown_database() {
    let mut cfg = config();
    cfg.database = "NOSUCHDB".into();
    match Connection::connect(&cfg) {
        Err(e @ Error::DatabaseNotFound(_)) => eprintln!("unknown database: {e}"),
        Err(e) => panic!("expected DatabaseNotFound, got {e:?}"),
        Ok(_) => panic!("connected to a database that does not exist"),
    }
}

#[test]
#[ignore]
fn connection_refused_is_a_network_error() {
    let mut cfg = config();
    cfg.port = 1;
    match Connection::connect(&cfg) {
        Err(Error::Io(_)) | Err(Error::Timeout) => {}
        other => panic!("expected a network error, got {:?}", other.map(|_| ())),
    }
}

const T1: &str = "db2inst1.tbx_drda_types";

#[test]
#[ignore]
fn every_type_roundtrips() {
    let mut c = connect();
    drop_quietly(&mut c, T1);
    c.execute(&format!(
        "create table {T1} (id int not null primary key, c_small smallint, c_int integer, c_big bigint, c_dec decimal(10,2), \
         c_dec31 decimal(31,5), c_df16 decfloat(16), c_df34 decfloat(34), c_real real, c_dbl double, c_char char(8), \
         c_vchar varchar(100), c_long long varchar, c_gr graphic(4), c_vgr vargraphic(20), c_bin binary(4), c_vbin varbinary(16), \
         c_bit char(4) for bit data, c_vbit varchar(8) for bit data, c_date date, c_time time, c_ts0 timestamp(0), \
         c_ts6 timestamp(6), c_ts12 timestamp(12), c_bool boolean, c_xml xml, c_blob blob(1M), c_clob clob(1M), c_dbclob dbclob(1M))"
    ))
    .unwrap();
    let n = c
        .execute(&format!(
            "insert into {T1} values (1, -5, 123456, 9876543210123, 12345.67, 12345678901234567890123456.78901, 1.5, \
             decfloat('3.14159265358979323846264338327950', 34), 1.5, 2.718281828459045, 'abc', 'h\u{1EBF}llo \u{1F600}', 'long', \
             graphic('xy\u{1EBF}'), vargraphic('\u{1EBF}\u{1EBF}z\u{1F600}'), binary(x'01020304', 4), varbinary(x'0A0B', 16), \
             char(x'00FF00FF'), varchar(x'AA', 8), '2024-02-29', '13:45:59', '2024-02-29 13:45:59', '2024-02-29 13:45:59.123456', \
             '2024-02-29 13:45:59.123456789012', true, xmlparse(document '<a>1</a>'), blob(x'DEADBEEF'), clob('clob text'), \
             dbclob('dbclob text'))"
        ))
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(c.execute(&format!("insert into {T1} (id) values (2), (3)")).unwrap(), 2);
    c.commit().unwrap();

    let mut cursor = c.query(&format!("select * from {T1} order by id")).unwrap();
    let names: Vec<String> = cursor.columns().iter().map(|c| c.name.clone()).collect();
    assert_eq!(&names[..5], ["ID", "C_SMALL", "C_INT", "C_BIG", "C_DEC"]);
    let types: Vec<SqlType> = cursor.columns().iter().map(|c| c.sql_type.clone()).collect();
    eprintln!("types: {types:?}");
    assert_eq!(types[0], SqlType::Integer);
    assert!(!cursor.columns()[0].nullable && cursor.columns()[1].nullable);
    assert_eq!(types[4], SqlType::Decimal { precision: 10, scale: 2 });
    assert_eq!(types[6], SqlType::DecFloat { digits: 16 });
    assert_eq!(types[7], SqlType::DecFloat { digits: 34 });
    assert_eq!(types[21], SqlType::Timestamp { precision: 0 });
    assert_eq!(types[23], SqlType::Timestamp { precision: 12 });
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut kinds: Vec<&'static str> = Vec::new();
    cursor
        .for_each(|row| {
            if rows.is_empty() {
                kinds = row
                    .iter()
                    .map(|v| match v {
                        Value::Null => "null",
                        Value::Bool(_) => "bool",
                        Value::SmallInt(_) => "i16",
                        Value::Int(_) => "i32",
                        Value::BigInt(_) => "i64",
                        Value::Real(_) => "f32",
                        Value::Double(_) => "f64",
                        Value::Decimal(_) => "decimal",
                        Value::DecFloat(_) => "decfloat",
                        Value::Text(_) => "text",
                        Value::Bytes(_) => "bytes",
                        Value::Date(_) => "date",
                        Value::Time(_) => "time",
                        Value::Timestamp(_) => "timestamp",
                    })
                    .collect();
            }
            rows.push(row.iter().map(|v| v.to_string()).collect());
        })
        .unwrap();
    eprintln!("kinds: {kinds:?}");
    assert_eq!(rows.len(), 3);
    let expected: Vec<&str> = vec![
        "1", "-5", "123456", "9876543210123", "12345.67", "12345678901234567890123456.78901", "1.5",
        "3.14159265358979323846264338327950", "1.5", "2.718281828459045", "abc     ", "hếllo 😀", "long", "xyế ", "ếếz😀",
        "01020304", "0A0B", "00FF00FF", "AA", "2024-02-29", "13:45:59", "2024-02-29 13:45:59", "2024-02-29 13:45:59.123456",
        "2024-02-29 13:45:59.123456789012", "BOOL", "<a>1</a>", "DEADBEEF", "clob text", "dbclob text",
    ];
    for (i, (got, want)) in rows[0].iter().zip(&expected).enumerate() {
        if *want == "BOOL" {
            // BOOLEAN: the server describes it as SMALLINT (1) unless the requester is at a newer level
            assert!(got == "true" || got == "1", "col {i}: {got}");
        } else {
            assert_eq!(got, want, "col {i} ({})", names[i]);
        }
    }
    // the NULL rows: every column but the key is NULL
    for r in &rows[1..] {
        assert!(r[1..].iter().all(|v| v == "NULL"), "{r:?}");
    }
    assert_eq!(rows[1][0], "2");
    assert_eq!(rows[2][0], "3");
    drop(cursor);
    drop_quietly(&mut c, T1);
}

#[test]
#[ignore]
fn non_ascii_text_roundtrips() {
    let mut c = connect();
    let t = "db2inst1.tbx_drda_text";
    drop_quietly(&mut c, t);
    c.execute(&format!("create table {t} (id int not null, v varchar(200), g vargraphic(50), cl clob(1M))")).unwrap();
    let samples = ["Tiếng Việt: Hà Nội, Đà Nẵng", "emoji 😀🎉👩‍👩‍👧", "日本語のテキスト", "it's \"quoted\"", ""];
    for (i, s) in samples.iter().enumerate() {
        let lit = s.replace('\'', "''");
        c.execute(&format!("insert into {t} values ({i}, '{lit}', vargraphic('{lit}'), clob('{lit}'))")).unwrap();
    }
    c.commit().unwrap();
    let rows = render(&mut c, &format!("select v, g, cl from {t} order by id"));
    for (row, want) in rows.iter().zip(samples) {
        assert_eq!(row[0], want);
        assert_eq!(row[1], want);
        assert_eq!(row[2], want);
    }
    assert_eq!(rows.len(), samples.len());
    drop_quietly(&mut c, t);
}

#[test]
#[ignore]
fn large_objects_over_the_block_size() {
    let mut c = connect();
    let t = "db2inst1.tbx_drda_lob";
    drop_quietly(&mut c, t);
    c.execute(&format!("create table {t} (id int not null, b blob(4M), c clob(4M))")).unwrap();
    // 300 kB blob and 100k character clob, doubled on the server from a small start
    c.execute(&format!("insert into {t} select 1, cast(repeat(x'AB', 18750) as blob(4M)), cast(repeat('ế', 6250) as clob(4M)) from sysibm.sysdummy1")).unwrap();
    for _ in 0..4 {
        c.execute(&format!("update {t} set b = b || b, c = c || c where id = 1")).unwrap();
    }
    c.execute(&format!("insert into {t} values (2, blob(x'01'), clob('x'))")).unwrap();
    c.commit().unwrap();
    let mut cursor = c.query(&format!("select id, b, c from {t} order by id")).unwrap();
    let mut seen = Vec::new();
    cursor
        .for_each(|row| match (&row[0], &row[1], &row[2]) {
            (Value::Int(id), Value::Bytes(b), Value::Text(t)) => seen.push((*id, b.len(), b.iter().all(|&x| x == 0xAB || *id == 2), t.chars().count(), t.chars().all(|c| c == 'ế' || *id == 2))),
            other => panic!("{other:?}"),
        })
        .unwrap();
    assert_eq!(seen, [(1, 300_000, true, 100_000, true), (2, 1, true, 1, true)]);
    drop(cursor);
    drop_quietly(&mut c, t);
}

#[test]
#[ignore]
fn hundred_thousand_rows_in_blocks() {
    let mut c = connect();
    let sql = "with t(n) as (values 1 union all select n + 1 from t where n < 100000) \
               select n, 'row number ' || varchar(n), cast(cast(n as decimal(12,3)) / 7 as decimal(12,3)), current date + mod(n, 1000) days, bigint(n) * 1000000000 from t";
    let started = Instant::now();
    let mut cursor = c.query(sql).unwrap();
    let (mut rows, mut blocks, mut sum) = (0usize, 0usize, 0i64);
    let mut first = None;
    let mut last = None;
    while {
        blocks += 1;
        let before = rows;
        let more = cursor
            .fetch(|row| {
                rows += 1;
                if let Value::Int(n) = row[0] {
                    sum += n as i64;
                    if first.is_none() {
                        first = Some(row.iter().map(|v| v.to_string()).collect::<Vec<_>>());
                    }
                    last = Some(row.iter().map(|v| v.to_string()).collect::<Vec<_>>());
                }
            })
            .unwrap();
        let _ = before;
        more
    } {}
    let elapsed = started.elapsed();
    eprintln!("100k rows: {rows} rows in {blocks} blocks, {elapsed:?}; first {first:?} last {last:?}");
    assert_eq!(rows, 100_000);
    assert_eq!(sum, 100_000i64 * 100_001 / 2);
    assert_eq!(first.unwrap()[..3], ["1", "row number 1", "0.142"]);
    assert_eq!(last.unwrap()[..3], ["100000", "row number 100000", "14285.714"]);
    drop(cursor);
    // the connection is usable again
    assert_eq!(render(&mut c, "values 7"), [["7"]]);
}

#[test]
#[ignore]
fn closing_a_cursor_early() {
    let mut c = connect();
    let sql = "with t(n) as (values 1 union all select n + 1 from t where n < 100000) select n, repeat('x', 200) from t";
    let mut cursor = c.query(sql).unwrap();
    let mut got = 0;
    assert!(cursor.fetch(|_| got += 1).unwrap());
    assert!(got > 0 && got < 100_000, "{got}");
    cursor.close().unwrap();
    // the same connection runs the next query (the section of the closed cursor is free again)
    assert_eq!(render(&mut c, "values (1, 'a')"), [["1", "a"]]);
    // dropping an unfinished cursor closes it too
    {
        let mut cursor = c.query(sql).unwrap();
        cursor.fetch(|_| {}).unwrap();
    }
    assert_eq!(render(&mut c, "values 2"), [["2"]]);
}

#[test]
#[ignore]
fn commit_and_rollback() {
    let mut a = connect();
    let mut b = connect();
    let t = "db2inst1.tbx_drda_tx";
    drop_quietly(&mut a, t);
    a.execute(&format!("create table {t} (id int not null)")).unwrap();
    a.commit().unwrap();
    a.execute(&format!("insert into {t} values (1)")).unwrap();
    a.rollback().unwrap();
    assert!(render(&mut a, &format!("select id from {t}")).is_empty());
    a.execute(&format!("insert into {t} values (2)")).unwrap();
    // not committed: the other session (uncommitted read) sees nothing yet
    let uncommitted = render(&mut b, &format!("select id from {t} with ur"));
    assert_eq!(uncommitted, [["2"]], "uncommitted read sees the pending row");
    a.rollback().unwrap();
    a.execute(&format!("insert into {t} values (3)")).unwrap();
    assert_eq!(a.execute(&format!("update {t} set id = id + 10")).unwrap(), 1);
    assert_eq!(a.execute(&format!("delete from {t} where id = 99")).unwrap(), 0);
    assert_eq!(a.execute(&format!("update {t} set id = 3")).unwrap(), 1);
    a.commit().unwrap();
    assert_eq!(render(&mut b, &format!("select id from {t}")), [["3"]]);
    drop_quietly(&mut a, t);
}

#[test]
#[ignore]
fn sql_errors_carry_code_state_and_tokens() {
    let mut c = connect();
    match c.query("select * from db2inst1.no_such_table_zz") {
        Err(Error::Sql(e)) => {
            assert_eq!((e.sqlcode, e.sqlstate.as_str()), (-204, "42704"));
            assert_eq!(e.to_string(), "SQL0204N SQLSTATE=42704: DB2INST1.NO_SUCH_TABLE_ZZ");
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
    match c.execute("insert into db2inst1.no_such_table_zz values (1)") {
        Err(Error::Sql(e)) => assert_eq!(e.sqlcode, -204),
        other => panic!("{other:?}"),
    }
    match c.execute("this is not sql") {
        Err(Error::Sql(e)) => {
            assert_eq!(e.sqlcode, -104);
            eprintln!("syntax error: {e}");
        }
        other => panic!("{other:?}"),
    }
    // the connection survives errors
    assert_eq!(render(&mut c, "values 1"), [["1"]]);
    // an error in the middle of an answer set arrives after the rows before it
    let mut cursor = c.query("with t(n) as (values 1 union all select n + 1 from t where n < 10) select 10 / (n - 5) from t").unwrap();
    let mut rows = 0;
    let err = cursor.for_each(|_| rows += 1).unwrap_err();
    match err {
        Error::Sql(e) => assert_eq!(e.sqlcode, -801, "{e}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(rows, 4);
}

#[test]
#[ignore]
fn a_statement_without_rows_through_query() {
    let mut c = connect();
    let t = "db2inst1.tbx_drda_noq";
    drop_quietly(&mut c, t);
    c.execute(&format!("create table {t} (id int)")).unwrap();
    let cursor = c.query(&format!("insert into {t} values (1), (2), (3)")).unwrap();
    assert!(cursor.columns().is_empty());
    assert_eq!(cursor.rows_affected(), Some(3));
    drop(cursor);
    c.rollback().unwrap();
    drop_quietly(&mut c, t);
}

const SLOW: &str = "with t(n) as (values 1 union all select n + 1 from t where n < 30000000) select max(n) from t";

#[test]
#[ignore]
fn the_interrupt_flag_ends_a_wait() {
    let mut c = connect();
    let flag = c.interrupt_flag();
    let waker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::SeqCst);
    });
    let started = Instant::now();
    let r = c.query(SLOW).map(|_| ());
    waker.join().unwrap();
    assert!(matches!(r, Err(Error::Interrupted)), "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    // an interrupted exchange leaves the stream out of step: the connection says so
    assert!(matches!(c.execute("values 1"), Err(Error::Broken(_))));
}

#[test]
#[ignore]
fn a_wait_longer_than_the_io_timeout_fails() {
    let mut cfg = config();
    cfg.io_timeout = Some(Duration::from_millis(1500));
    let mut c = Connection::connect(&cfg).unwrap();
    let started = Instant::now();
    let r = c.query(SLOW).map(|_| ());
    assert!(matches!(r, Err(Error::Timeout)), "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

/// Cancels `c`'s running call after `after` and returns what the call returned.
fn cancelled_after<T>(c: &mut Connection, after: Duration, call: impl FnOnce(&mut Connection) -> engine_drda::Result<T>) -> (engine_drda::Result<T>, Duration) {
    let canceller = c.canceller().expect("the server returns an interrupt token");
    let waker = std::thread::spawn(move || {
        std::thread::sleep(after);
        canceller.cancel()
    });
    let started = Instant::now();
    let r = call(c);
    let took = started.elapsed();
    waker.join().unwrap().expect("the cancel request");
    (r, took)
}

#[test]
#[ignore]
fn cancel_ends_a_query_and_keeps_the_session() {
    let mut c = connect();
    for round in 0..3 {
        let (r, took) = cancelled_after(&mut c, Duration::from_millis(300), |c| {
            let mut cursor = c.query(SLOW)?;
            cursor.for_each(|_| {})
        });
        match r {
            Err(Error::Cancelled(e)) => assert_eq!((e.sqlcode, e.sqlstate.as_str()), (-952, "57014"), "{e}"),
            other => panic!("round {round}: {other:?}"),
        }
        assert!(took < Duration::from_secs(5), "{took:?}");
        // the same connection runs the next statement
        assert_eq!(render(&mut c, "values 1"), [["1"]]);
    }
    // a cursor that was not read (the error waits in it) closes without a complaint
    let (r, _) = cancelled_after(&mut c, Duration::from_millis(300), |c| c.query(SLOW).map(|cur| cur.close()));
    eprintln!("cancel seen by query(): {:?}", r.map(|_| ()));
    assert_eq!(render(&mut c, "values 2"), [["2"]]);
}

#[test]
#[ignore]
fn cancel_ends_a_statement_and_leaves_the_unit_of_work_open() {
    let mut a = connect();
    let mut b = connect();
    let t = "db2inst1.tbx_drda_cancel";
    drop_quietly(&mut a, t);
    a.execute(&format!("create table {t} (id bigint not null)")).unwrap();
    a.commit().unwrap();
    // one change made before, one statement cancelled after it
    a.execute(&format!("insert into {t} values (1)")).unwrap();
    let slow_insert = format!(
        "insert into {t} with r(n) as (values bigint(1) union all select n + 1 from r where n < 300000000) select n from r where n = 299999999"
    );
    let (r, took) = cancelled_after(&mut a, Duration::from_millis(300), |c| c.execute(&slow_insert));
    assert!(matches!(r, Err(Error::Cancelled(_))), "{r:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    // the earlier insert is still there, uncommitted, and the unit of work commits
    assert_eq!(render(&mut a, &format!("select id from {t}")), [["1"]]);
    assert_eq!(render(&mut b, &format!("select id from {t} with ur")), [["1"]]);
    a.execute(&format!("insert into {t} values (2)")).unwrap();
    a.commit().unwrap();
    assert_eq!(render(&mut b, &format!("select id from {t} order by id")), [["1"], ["2"]]);
    // and a rollback after a cancel works as well
    a.execute(&format!("insert into {t} values (3)")).unwrap();
    let (r, _) = cancelled_after(&mut a, Duration::from_millis(300), |c| c.execute(&slow_insert));
    assert!(matches!(r, Err(Error::Cancelled(_))), "{r:?}");
    a.rollback().unwrap();
    assert_eq!(render(&mut a, &format!("select id from {t} order by id")), [["1"], ["2"]]);
    drop_quietly(&mut a, t);
}

#[test]
#[ignore]
fn cancel_without_a_running_statement_does_nothing() {
    let mut c = connect();
    let canceller = c.canceller().unwrap();
    canceller.cancel().unwrap();
    canceller.clone().cancel().unwrap();
    // an interrupt that found nothing to interrupt does not hit the next statement
    assert_eq!(render(&mut c, "values 1"), [["1"]]);
    assert_eq!(render(&mut c, SLOW.replace("30000000", "1000").as_str()), [["1000"]]);
    // after the connection ended, the canceller is a no-op
    drop(c);
    canceller.cancel().unwrap();
    // a second connection is not touched by the first one's canceller
    let mut d = connect();
    canceller.cancel().unwrap();
    assert_eq!(render(&mut d, "values 3"), [["3"]]);
}

#[test]
#[ignore]
fn cancel_works_while_the_connection_is_blocked_by_a_lock() {
    let mut a = connect();
    let mut b = connect();
    let t = "db2inst1.tbx_drda_cancel_lock";
    drop_quietly(&mut a, t);
    a.execute(&format!("create table {t} (id int not null)")).unwrap();
    a.execute(&format!("insert into {t} values (1)")).unwrap();
    a.commit().unwrap();
    a.execute(&format!("update {t} set id = 2")).unwrap(); // row lock held by a
    // b waits for the lock; cancel gets it out of the wait
    let (r, took) = cancelled_after(&mut b, Duration::from_millis(500), |c| c.execute(&format!("update {t} set id = 3")));
    assert!(matches!(r, Err(Error::Cancelled(_))), "{r:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(render(&mut b, "values 1"), [["1"]]);
    a.rollback().unwrap();
    b.rollback().unwrap();
    drop_quietly(&mut a, t);
}

// ---- bound parameters ----

use engine_drda::Param;

#[test]
#[ignore]
fn every_param_type_roundtrips() {
    let mut c = connect();
    let t = "db2inst1.tbx_drda_params";
    drop_quietly(&mut c, t);
    c.execute(&format!(
        "create table {t} (id int not null primary key, c_small smallint, c_int integer, c_big bigint, c_dec decimal(10,2), \
         c_dec31 decimal(31,5), c_real real, c_dbl double, c_vchar varchar(200), c_clob clob(2M), c_vbin varbinary(100), \
         c_blob blob(2M), c_date date, c_time time, c_ts timestamp(6), c_ts12 timestamp(12), c_bool boolean)"
    ))
    .unwrap();
    let insert = format!("insert into {t} values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)");
    let big_text = "ế".repeat(400_000); // 1.2 MB
    let big_bytes: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
    let n = c
        .execute_with(
            &insert,
            &[
                Param::Int(1),
                Param::SmallInt(-5),
                Param::Int(-2_000_000_000),
                Param::BigInt(i64::MIN + 1),
                Param::Decimal("12345.67".parse().unwrap()),
                Param::Decimal("-12345678901234567890123456.78901".parse().unwrap()),
                Param::Real(1.5),
                Param::Double(std::f64::consts::E),
                Param::Text("Tiếng Việt 😀 'quoted'"),
                Param::Text(&big_text),
                Param::Bytes(&[0, 1, 0xFF, 0xFE]),
                Param::Bytes(&big_bytes),
                Param::Date("2024-02-29"),
                Param::Time("13:45:59"),
                Param::Timestamp("2024-02-29 13:45:59.123456"),
                Param::Timestamp("2024-02-29T13:45:59.123456789012"),
                Param::Bool(true),
            ],
        )
        .unwrap();
    assert_eq!(n, 1);
    // a row of NULLs
    let mut nulls = vec![Param::Int(2)];
    nulls.extend((0..16).map(|_| Param::Null));
    assert_eq!(c.execute_with(&insert, &nulls).unwrap(), 1);
    c.commit().unwrap();

    let mut cursor = c.query_with(&format!("select * from {t} where id >= ? order by id"), &[Param::Int(1)]).unwrap();
    let mut rows: Vec<Vec<String>> = Vec::new();
    cursor.for_each(|r| rows.push(r.iter().map(|v| if let Value::Text(s) = v { if s.len() > 100_000 { format!("text:{}:{}", s.chars().count(), s.chars().all(|c| c == 'ế')) } else { v.to_string() } } else if let Value::Bytes(b) = v { if b.len() > 1000 { format!("bytes:{}:{}", b.len(), b.iter().enumerate().all(|(i, x)| *x == (i % 251) as u8)) } else { v.to_string() } } else { v.to_string() }).collect())).unwrap();
    drop(cursor);
    assert_eq!(rows.len(), 2);
    let want: Vec<String> = [
        "1", "-5", "-2000000000", "-9223372036854775807", "12345.67", "-12345678901234567890123456.78901", "1.5", "2.718281828459045",
        "Tiếng Việt 😀 'quoted'", "text:400000:true", "0001FFFE", "bytes:1000000:true", "2024-02-29", "13:45:59", "2024-02-29 13:45:59.123456",
        "2024-02-29 13:45:59.123456789012", "BOOL",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for (i, (got, want)) in rows[0].iter().zip(&want).enumerate() {
        if want == "BOOL" {
            assert!(got == "true" || got == "1", "col {i}: {got}");
        } else {
            assert_eq!(got, want, "col {i}");
        }
    }
    assert_eq!(rows[1][0], "2");
    assert!(rows[1][1..].iter().all(|v| v == "NULL"), "{:?}", rows[1]);
    drop_quietly(&mut c, t);
}

#[test]
#[ignore]
fn a_prepared_statement_runs_for_a_batch_of_rows() {
    let mut c = connect();
    let t = "db2inst1.tbx_drda_batch";
    drop_quietly(&mut c, t);
    c.execute(&format!("create table {t} (id int not null primary key, name varchar(50), amount decimal(12,2), note clob(1M), raw varbinary(20))")).unwrap();
    c.commit().unwrap();
    {
        let mut ins = c.prepare(&format!("insert into {t} values (?, ?, ?, ?, ?)")).unwrap();
        assert_eq!(ins.param_count(), 5);
        assert!(!ins.returns_rows());
        let names: Vec<String> = (0..500).map(|i| format!("n\u{1EBF}me {i}")).collect();
        let amounts: Vec<String> = (0..500).map(|i| format!("{}.{:02}", i * 3, i % 100)).collect();
        let rows: Vec<Vec<Param>> = (0..500)
            .map(|i| {
                vec![
                    Param::Int(i as i32),
                    Param::Text(&names[i]),
                    Param::Decimal(amounts[i].parse().unwrap()),
                    if i % 10 == 0 { Param::Null } else { Param::Text("note") },
                    if i % 7 == 0 { Param::Null } else { Param::Bytes(&[1, 2, 3]) },
                ]
            })
            .collect();
        let started = Instant::now();
        assert_eq!(ins.execute_batch(&rows).unwrap(), 500);
        eprintln!("500 inserts through one prepared statement: {:?}", started.elapsed());
        // wrong number of values: a parameter error from the client, the statement stays usable
        match ins.execute(&[Param::Int(1)]) {
            Err(Error::Param(m)) => eprintln!("count mismatch: {m}"),
            other => panic!("{other:?}"),
        }
        // a key violation is an SQL error and does not break the statement or the connection
        match ins.execute(&[Param::Int(3), Param::Null, Param::Null, Param::Null, Param::Null]) {
            Err(Error::Sql(e)) => assert_eq!(e.sqlcode, -803, "{e}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(ins.execute(&[Param::Int(1000), Param::Text("x"), Param::Null, Param::Null, Param::Null]).unwrap(), 1);
        // the statement is still prepared after a commit and after a rollback
        ins.commit().unwrap();
        assert_eq!(ins.execute(&[Param::Int(1001), Param::Text("y"), Param::Null, Param::Null, Param::Null]).unwrap(), 1);
        ins.rollback().unwrap();
        assert_eq!(ins.execute(&[Param::Int(1001), Param::Text("z"), Param::Null, Param::Null, Param::Null]).unwrap(), 1);
        ins.commit().unwrap();
    }
    assert_eq!(render(&mut c, &format!("select name from {t} where id = 1001")), [["z"]]);
    c.commit().unwrap();
    // the prepared update and delete, and a query run again with other values, across a commit
    {
        let mut upd = c.prepare(&format!("update {t} set name = ?, amount = amount + ? where id between ? and ?")).unwrap();
        assert_eq!(upd.param_count(), 4);
        assert_eq!(upd.execute(&[Param::Text("renamed"), Param::Decimal("0.50".parse().unwrap()), Param::Int(10), Param::Int(19)]).unwrap(), 10);
        assert_eq!(upd.execute(&[Param::Null, Param::Int(1), Param::Int(20), Param::Int(20)]).unwrap(), 1);
    }
    c.commit().unwrap();
    {
        let mut sel = c.prepare(&format!("select id, name, amount, raw from {t} where id = ? or name = ? order by id")).unwrap();
        assert!(sel.returns_rows());
        for (id, name, want) in [(10, "renamed", 10usize), (20, "nobody", 1), (501, "nobody", 0)] {
            let mut cur = sel.query(&[Param::Int(id), Param::Text(name)]).unwrap();
            let mut rows = Vec::new();
            cur.for_each(|r| rows.push(r.iter().map(|v| v.to_string()).collect::<Vec<_>>())).unwrap();
            assert_eq!(rows.len(), want, "id {id}");
            if id == 20 {
                assert_eq!(rows[0][1], "NULL");
                assert_eq!(rows[0][2], "61.20"); // 60.20 + 1
            }
        }
        // execute on a query statement is an error from the server; query on a non-query is a client error
        assert!(sel.execute(&[Param::Int(1), Param::Text("a")]).is_err());
        assert!(matches!(sel.query(&[Param::Int(1)]), Err(Error::Param(_))));
    }
    let mut del = c.prepare(&format!("delete from {t} where id = ?")).unwrap();
    assert_eq!(del.execute(&[Param::Int(1001)]).unwrap(), 1);
    assert_eq!(del.execute(&[Param::Int(1000)]).unwrap(), 1);
    assert_eq!(del.execute(&[Param::Int(1000)]).unwrap(), 0);
    assert_eq!(del.execute(&[Param::BigInt(0)]).unwrap(), 1);
    drop(del);
    c.rollback().unwrap();
    assert_eq!(render(&mut c, &format!("select count(*) from {t}")), [["502"]]);
    // untouched rows read back exactly
    assert_eq!(render(&mut c, &format!("select id, name, amount, note, raw from {t} where id = 5")), [["5", "n\u{1EBF}me 5", "15.05", "note", "010203"]]);
    drop_quietly(&mut c, t);
}

#[test]
#[ignore]
fn one_shot_parameters_text_search_and_mismatch() {
    let mut c = connect();
    // a count mismatch is the server's error (SQLSTATE 07001), and the connection survives it
    match c.query_with("values cast(? as int) + cast(? as int)", &[Param::Int(1)]) {
        Err(Error::Sql(e)) => assert_eq!((e.sqlcode, e.sqlstate.as_str()), (-313, "07001"), "{e}"),
        other => panic!("{:?}", other.map(|_| ())),
    }
    match c.execute_with("select 1 from sysibm.sysdummy1 where 1 = ?", &[]) {
        Err(Error::Sql(e)) => eprintln!("execute_with without its values: {e}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(render(&mut c, "values 1"), [["1"]]);
    // a value that does not fit is the server's too
    match c.query_with("values cast(? as smallint)", &[Param::Int(100_000)]) {
        Err(Error::Sql(e)) => assert_eq!(e.sqlcode, -302, "{e}"),
        other => panic!("{:?}", other.map(|_| ())),
    }
    // parameters in expressions and predicates
    let mut cur = c.query_with("select cast(? as varchar(50)) || 'x', length(cast(? as varchar(50))), ? + 1, ? * 2.5, upper(cast(? as varchar(5))) from sysibm.sysdummy1 where ? between 1 and 3", &[
        Param::Text("Tiếng Việt"), Param::Text("Đà Nẵng"), Param::Int(41), Param::Int(2), Param::Text("ế"), Param::BigInt(2)]).unwrap();
    let mut rows = Vec::new();
    cur.for_each(|r| rows.push(r.iter().map(|v| v.to_string()).collect::<Vec<_>>())).unwrap();
    drop(cur);
    assert_eq!(rows, [["Tiếng Việtx", "11", "42", "5.00", "Ế"]]);
    // a statement without result columns through query_with
    let t = "db2inst1.tbx_drda_qw";
    drop_quietly(&mut c, t);
    c.execute(&format!("create table {t} (a int, b varchar(10))")).unwrap();
    let cur = c.query_with(&format!("insert into {t} values (?, ?)"), &[Param::Int(1), Param::Text("x")]).unwrap();
    assert_eq!(cur.rows_affected(), Some(1));
    drop(cur);
    let cur = c.query_with(&format!("insert into {t} values (?, ?)"), &[Param::Int(2), Param::Null]).unwrap();
    assert_eq!(cur.rows_affected(), Some(1));
    drop(cur);
    let mut cur = c.query_with(&format!("select a, b from {t} where b is null and a = ?"), &[Param::Int(2)]).unwrap();
    let mut n = 0;
    cur.for_each(|r| {
        assert_eq!(r[1], Value::Null);
        n += 1
    })
    .unwrap();
    drop(cur);
    assert_eq!(n, 1);
    c.rollback().unwrap();
    drop_quietly(&mut c, t);
}

#[test]
#[ignore]
fn statements_and_parameters_over_32_kilobytes() {
    let mut c = connect();
    // an SQL text longer than a DDM object can say in two bytes
    let long_sql = format!("values 0{}", "+1".repeat(30_000));
    let mut cur = c.query(&long_sql).map_err(|e| e.to_string()).expect("long SQL text");
    let mut rows = Vec::new();
    cur.for_each(|r| rows.push(r[0].to_string())).unwrap();
    drop(cur);
    assert_eq!(rows, ["30000"]);
    let sql_with_param = format!("select 0{} + ? from sysibm.sysdummy1", "+1".repeat(30_000));
    let mut cur = c.query_with(&sql_with_param, &[Param::Int(1)]).unwrap();
    let mut rows = Vec::new();
    cur.for_each(|r| rows.push(r[0].to_string())).unwrap();
    drop(cur);
    assert_eq!(rows, ["30001"]);
    // two values of 30 kB each: the SQLDTA itself is over 32 kB
    let (a, b) = ("p".repeat(30_000), "q".repeat(30_000));
    let mut cur = c.query_with("select length(cast(? as varchar(32000))) + length(cast(? as clob(1M))), length(cast(? as varbinary(32000))) from sysibm.sysdummy1", &[Param::Text(&a), Param::Text(&b), Param::Bytes(&[0u8; 31_000])]).unwrap();
    let mut rows = Vec::new();
    cur.for_each(|r| rows.push(vec![r[0].to_string(), r[1].to_string()])).unwrap();
    drop(cur);
    assert_eq!(rows, [["60000", "31000"]]);
    // 3000 markers: the descriptor continues in CPT triplets
    let markers = vec!["(cast(? as int))"; 3000].join(", ");
    let ps: Vec<Param> = (0..3000).map(Param::Int).collect();
    let mut cur = c.query_with(&format!("select sum(bigint(a)), count(*) from (values {markers}) t(a)"), &ps).unwrap();
    let mut got = Vec::new();
    cur.for_each(|r| got.push((r[0].to_string(), r[1].to_string()))).unwrap();
    drop(cur);
    assert_eq!(got, [("4498500".to_string(), "3000".to_string())]);
}

// ---- authentication ----

/// What the server under test expects: `TABLEX_TEST_DB2_AUTH=server` (the default, user id and password in
/// the clear), `encrypt_aes` (AUTHENTICATION SERVER_ENCRYPT with ALTERNATE_AUTH_ENC AES_ONLY) or
/// `encrypt_des` (SERVER_ENCRYPT with ALTERNATE_AUTH_ENC NOT_SPECIFIED: DES, and AES as well on 12.1).
fn server_requires_encryption() -> bool {
    match std::env::var("TABLEX_TEST_DB2_AUTH").as_deref() {
        Ok("encrypt_aes") | Ok("encrypt_des") => true,
        Ok("server") | Err(_) => false,
        Ok(other) => panic!("TABLEX_TEST_DB2_AUTH={other}: use server, encrypt_aes or encrypt_des"),
    }
}

#[test]
#[ignore]
fn the_security_settings_against_the_server_configuration() {
    let encrypted_server = server_requires_encryption();
    for (setting, works) in [(Security::Auto, encrypted_server), (Security::Encrypted, encrypted_server), (Security::Plain, !encrypted_server)] {
        let mut cfg = config();
        cfg.security = setting;
        match Connection::connect(&cfg) {
            Ok(mut c) => {
                assert!(works, "{setting:?} connected, but should have been refused");
                let used = c.authentication();
                eprintln!("{setting:?} on the {} server: {used:?}", if encrypted_server { "encrypting" } else { "plain" });
                match (setting, encrypted_server) {
                    (Security::Plain, _) => assert_eq!(used, Authentication::Plain),
                    (_, true) => assert!(used != Authentication::Plain),
                    (Security::Auto | Security::Encrypted, false) => unreachable!(),
                }
                // a server that knows AES gets AES
                if encrypted_server {
                    assert_eq!(used, Authentication::Aes256);
                }
                assert_eq!(render(&mut c, "values 1"), [["1"]], "{setting:?}");
                // statements, parameters and the cancel work the same on this connection
                assert_eq!(c.execute_with("update db2inst1.no_such_table_zz set a = ?", &[Param::Int(1)]).map_err(|e| matches!(e, Error::Sql(_))), Err(true));
                let k = c.canceller().unwrap();
                k.cancel().unwrap();
                assert_eq!(render(&mut c, "values 2"), [["2"]]);
            }
            // Auto outside TLS never falls back to the clear: a server without encryption is refused
            Err(e @ (Error::SecurityMismatch { .. } | Error::UnsupportedSecurity(_))) => {
                assert!(!works, "{setting:?} was refused: {e}");
                eprintln!("{setting:?} against encrypt_aes={encrypted_server}: {e}");
            }
            Err(e) => panic!("{setting:?}: {e}"),
        }
    }
}

#[test]
#[ignore]
fn wrong_credentials_are_refused_with_every_security_setting() {
    let encrypted_server = server_requires_encryption();
    let settings: &[Security] = if encrypted_server { &[Security::Auto, Security::Encrypted] } else { &[Security::Plain] };
    for &setting in settings {
        let mut cfg = config();
        cfg.security = setting;
        cfg.password = "definitely-not-the-password".into();
        match Connection::connect(&cfg) {
            Err(Error::Auth(a)) => eprintln!("{setting:?}, wrong password: {}", Error::Auth(a)),
            other => panic!("{setting:?}: expected an authentication error, got {:?}", other.map(|_| ())),
        }
        let mut cfg = config();
        cfg.security = setting;
        cfg.user = "nosuchuser".into();
        match Connection::connect(&cfg) {
            Err(Error::Auth(a)) => eprintln!("{setting:?}, unknown user: {}", Error::Auth(a)),
            other => panic!("{setting:?}: expected an authentication error, got {:?}", other.map(|_| ())),
        }
    }
}

#[test]
#[ignore]
fn encrypted_login_with_long_and_unusual_credentials() {
    if !server_requires_encryption() {
        return;
    }
    // a user id and a password longer than one cipher block are encrypted in several blocks: the
    // server answers with an authentication error (the user does not exist), not a protocol error
    let mut cfg = config();
    cfg.security = Security::Encrypted;
    cfg.user = "an_unknown_user_with_a_long_name".into();
    cfg.password = "a password with spaces, symbols !@#$%^&*() and more than thirty-two characters".into();
    assert!(matches!(Connection::connect(&cfg), Err(Error::Auth(_))));
    // characters the encrypted exchange cannot carry are refused before anything is sent
    for security in [Security::Encrypted, Security::Auto] {
        cfg.security = security;
        cfg.password = "m\u{1EBF}t kh\u{1EA9}u".into();
        match Connection::connect(&cfg) {
            Err(Error::Config(m)) => eprintln!("{security:?}: {m}"),
            other => panic!("{security:?}: {:?}", other.map(|_| ())),
        }
    }
}

// ---- TLS ----
//
// Against the server's SSL listener: `TABLEX_TEST_DB2_TLS_URI=db2://user:password@host:ssl_port/DATABASE`,
// `TABLEX_TEST_DB2_TLS_CA=/path/to/ca.pem` (the server certificate, exported from its key database) and
// `TABLEX_TEST_DB2_TLS_NAME=name` (a name the certificate carries; the URI may hold an address it does not).

fn tls_config() -> (Config, std::path::PathBuf, String) {
    let uri = std::env::var("TABLEX_TEST_DB2_TLS_URI").expect("set TABLEX_TEST_DB2_TLS_URI=db2://user:password@host:ssl_port/DATABASE");
    let ca = std::path::PathBuf::from(std::env::var("TABLEX_TEST_DB2_TLS_CA").expect("set TABLEX_TEST_DB2_TLS_CA=/path/to/ca.pem"));
    let name = std::env::var("TABLEX_TEST_DB2_TLS_NAME").expect("set TABLEX_TEST_DB2_TLS_NAME=a name the certificate carries");
    let url = url::Url::parse(&uri).unwrap();
    let decode = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8().unwrap().into_owned();
    let mut cfg = Config::new(url.host_str().unwrap(), url.port().unwrap(), url.path().trim_start_matches('/'), decode(url.username()), decode(url.password().unwrap_or("")));
    cfg.io_timeout = Some(Duration::from_secs(30));
    (cfg, ca, name)
}

#[test]
#[ignore]
fn tls_with_the_server_certificate_as_the_trusted_ca() {
    let (mut cfg, ca, name) = tls_config();
    cfg.tls = Some(TlsConfig { ca_file: Some(ca), server_name: Some(name) });
    let mut c = Connection::connect(&cfg).unwrap_or_else(|e| panic!("TLS connect: {e}"));
    eprintln!("TLS session: {:?}, {:?}", c.authentication(), c.server_info().product_id);
    // Auto sends the credentials in the clear inside TLS; a server set to SERVER_ENCRYPT accepts that too
    assert_eq!(c.authentication(), Authentication::Plain);
    assert_eq!(render(&mut c, "values 'over tls'"), [["over tls"]]);
    // a large answer set and a parameterized statement over the same session
    let mut cur = c.query_with("select count(*), sum(n) from (with t(n) as (values 1 union all select n + 1 from t where n < ?) select n from t)", &[Param::Int(50_000)]).unwrap();
    let mut rows = Vec::new();
    cur.for_each(|r| rows.push(vec![r[0].to_string(), r[1].to_string()])).unwrap();
    drop(cur);
    assert_eq!(rows, [["50000", "1250025000"]]);
    // the cancel goes over TLS as well, and the session survives it
    let (r, took) = cancelled_after(&mut c, Duration::from_millis(300), |c| {
        let mut cursor = c.query(SLOW)?;
        cursor.for_each(|_| {})
    });
    assert!(matches!(r, Err(Error::Cancelled(_))), "{r:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(render(&mut c, "values 3"), [["3"]]);
}

#[test]
#[ignore]
fn tls_with_the_wrong_ca_or_the_wrong_name_fails() {
    let (cfg, ca, name) = tls_config();
    // a CA that did not issue the server's certificate
    let other = rcgen::generate_simple_self_signed(vec!["somewhere.else".to_string()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let wrong = dir.path().join("wrong.pem");
    std::fs::write(&wrong, other.cert.pem()).unwrap();
    let mut bad = cfg.clone();
    bad.tls = Some(TlsConfig { ca_file: Some(wrong), server_name: Some(name.clone()) });
    match Connection::connect(&bad) {
        Err(Error::Tls(m)) => eprintln!("wrong CA: {m}"),
        other => panic!("wrong CA: {:?}", other.map(|_| ())),
    }
    // the right CA, a name the certificate does not carry
    let mut bad = cfg.clone();
    bad.tls = Some(TlsConfig { ca_file: Some(ca.clone()), server_name: Some("not.the.name".into()) });
    match Connection::connect(&bad) {
        Err(Error::Tls(m)) => eprintln!("wrong name: {m}"),
        other => panic!("wrong name: {:?}", other.map(|_| ())),
    }
    // the system roots do not know this CA either
    let mut bad = cfg.clone();
    bad.tls = Some(TlsConfig { ca_file: None, server_name: Some(name.clone()) });
    match Connection::connect(&bad) {
        Err(Error::Tls(m)) => eprintln!("system roots: {m}"),
        other => panic!("system roots: {:?}", other.map(|_| ())),
    }
    // a CA file that is not there is a settings error
    let mut bad = cfg.clone();
    bad.tls = Some(TlsConfig { ca_file: Some(dir.path().join("missing.pem")), server_name: Some(name.clone()) });
    assert!(matches!(Connection::connect(&bad), Err(Error::Config(_))));
    // TLS to the plain TCP listener fails too (and quickly): the server does not speak it
    let plain = config();
    let mut bad = plain.clone();
    bad.tls = Some(TlsConfig { ca_file: Some(ca), server_name: Some(name) });
    bad.io_timeout = Some(Duration::from_secs(5));
    assert!(Connection::connect(&bad).is_err());
}

#[test]
#[ignore]
fn not_null_lobs_keep_their_first_byte() {
    let mut c = connect();
    let t = "db2inst1.tbx_drda_nnlob";
    drop_quietly(&mut c, t);
    c.execute(&format!("create table {t} (id int not null, c clob(1M) not null, b blob(1M) not null, nc clob(1M), nb blob(1M))")).unwrap();
    let text = "CREATE TRIGGER x ".repeat(5000);
    let bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8 ^ 0x5A).collect();
    c.execute_with(&format!("insert into {t} values (1, ?, ?, ?, ?)"), &[Param::Text(&text), Param::Bytes(&bytes), Param::Text(&text), Param::Bytes(&bytes)]).unwrap();
    c.commit().unwrap();
    let mut cur = c.query(&format!("select c, b, nc, nb from {t}")).unwrap();
    let mut n = 0;
    cur.for_each(|r| {
        n += 1;
        for i in [0, 2] {
            match &r[i] {
                Value::Text(s) => assert!(**s == *text, "col {i}: starts {:?}", &s[..s.len().min(20)]),
                other => panic!("{other:?}"),
            }
        }
        for i in [1, 3] {
            match &r[i] {
                Value::Bytes(b) => assert!(*b == &bytes[..], "col {i}"),
                other => panic!("{other:?}"),
            }
        }
    })
    .unwrap();
    drop(cur);
    assert_eq!(n, 1);
    // a system catalog column that is NOT NULL and out of row
    let mut cur = c.query("select text from syscat.triggers fetch first 1 rows only").unwrap();
    cur.for_each(|r| eprintln!("catalog CLOB starts {:?}", r[0].to_string().chars().take(12).collect::<String>())).unwrap();
    drop(cur);
    drop_quietly(&mut c, t);
}

/// Throwaway logins with punctuation in their passwords (`TABLEX_TEST_DB2_EXTRA_LOGINS`, one
/// `user<TAB>password` per line): every security setting, with and without TLS, must get in.
#[test]
#[ignore]
fn punctuation_in_passwords_survives_every_security_setting() {
    let Ok(logins) = std::env::var("TABLEX_TEST_DB2_EXTRA_LOGINS") else { return };
    let tls = std::env::var("TABLEX_TEST_DB2_TLS_URI").ok().map(|_| tls_config());
    let encrypted_server = server_requires_encryption();
    for line in logins.lines().filter(|l| !l.is_empty()) {
        let (user, password) = line.split_once('\t').unwrap();
        for (setting, with_tls) in [(Security::Auto, false), (Security::Encrypted, false), (Security::Auto, true), (Security::Plain, false)] {
            let mut cfg = config();
            cfg.user = user.into();
            cfg.password = password.into();
            cfg.security = setting;
            if with_tls {
                let Some((t, ca, name)) = &tls else { continue };
                cfg.host = t.host.clone();
                cfg.port = t.port;
                cfg.tls = Some(TlsConfig { ca_file: Some(ca.clone()), server_name: Some(name.clone()) });
            }
            let r = Connection::connect(&cfg).map(|c| c.authentication());
            let expect_ok = match (setting, with_tls) {
                (Security::Plain, _) => !encrypted_server,
                (Security::Auto | Security::Encrypted, false) => encrypted_server,
                _ => true,
            };
            match r {
                Ok(a) => assert!(expect_ok, "{user} {setting:?} tls={with_tls}: connected as {a:?}"),
                Err(e) => assert!(!expect_ok, "{user} {setting:?} tls={with_tls}: {e}"),
            }
        }
    }
}
