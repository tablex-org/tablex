//! Tests against a live Db2 LUW server. All `#[ignore]`: run with
//! `TABLEX_TEST_DB2_URI=db2://user:password@host:port/DATABASE cargo test -p engine-drda -- --include-ignored --test-threads=1`.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use engine_drda::{Config, Connection, Error, SqlType, Value};

fn config() -> Config {
    let uri = std::env::var("TABLEX_TEST_DB2_URI").expect("set TABLEX_TEST_DB2_URI=db2://user:password@host:port/DATABASE");
    let url = url::Url::parse(&uri).expect("TABLEX_TEST_DB2_URI is not a URL");
    let decode = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8().unwrap().into_owned();
    Config::new(
        url.host_str().unwrap(),
        url.port().unwrap_or(50000),
        url.path().trim_start_matches('/'),
        decode(url.username()),
        decode(url.password().unwrap_or("")),
    )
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
    cfg.io_timeout = Some(Duration::from_millis(400));
    let mut c = Connection::connect(&cfg).unwrap();
    let started = Instant::now();
    let r = c.query(SLOW).map(|_| ());
    assert!(matches!(r, Err(Error::Timeout)), "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}
