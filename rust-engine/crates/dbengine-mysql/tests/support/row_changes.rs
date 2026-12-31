//! `sql_row_changes`: the changes of a table read back from the binary log, and what undoes them.

use super::*;

/// Every session of these tests: the zone in which times are compared, and rows in the log whatever the server's default.
const SESSION: &[&str] = &["SET time_zone = '+00:00'", "SET SESSION binlog_format = 'ROW'"];

fn admin(statements: &[String]) {
    let all: Vec<&str> = SESSION.iter().copied().chain(statements.iter().map(String::as_str)).collect();
    admin_exec(&all);
}

fn logging() -> bool {
    admin_rows("SELECT IF(@@log_bin, 'yes', 'no')")[0][0].as_deref() == Some("yes")
}

fn now() -> i64 {
    admin_rows("SELECT CAST(UNIX_TIMESTAMP() AS CHAR)")[0][0].as_deref().unwrap().parse().unwrap()
}

#[derive(Debug, Clone)]
struct Seen {
    kind: String,
    transaction: String,
    before: Value,
    after: Value,
    changed: Value,
    undo: Option<String>,
    blocked: Option<String>,
}

fn changes_as(session: &mut DriverSession, table: &str, since: i64, limit: u64) -> Result<(Vec<Seen>, bool), LoaderError> {
    let operation = session.begin_operation()?;
    let request = json!({
        "kind": "sql_row_changes",
        "operation_id": operation.id().0,
        "database": database_name(),
        "object": null,
        "offset": 0,
        "limit": limit,
        "payload": { "table": table, "since": since },
    });
    let page = session.open_query(&request.to_string())?;
    let lease = session.acquire_arrow_page(page.page_id, 0, page.row_count).expect("arrow lease");
    // SAFETY: the lease comes from the driver's `dbengine_acquire_arrow_page`.
    let imported = unsafe { lease.into_record_batch() }.expect("import Arrow page");
    let batch = imported.batch.clone();
    drop(imported);
    session.release_page(page.page_id).expect("release page");
    let text = |name: &str, row: usize| {
        let column = batch.column_by_name(name).unwrap().as_string::<i32>();
        (!column.is_null(row)).then(|| column.value(row).to_owned())
    };
    let json = |name: &str, row: usize| text(name, row).map_or(Value::Null, |text| serde_json::from_str(&text).unwrap());
    let seen = (0..batch.num_rows())
        .map(|row| Seen {
            kind: text("kind", row).unwrap(),
            transaction: text("transaction", row).unwrap(),
            before: json("before", row),
            after: json("after", row),
            changed: json("changed", row),
            undo: text("undo", row),
            blocked: text("blocked", row),
        })
        .collect();
    Ok((seen, page.flags.truncated))
}

fn changes(table: &str, since: i64) -> Vec<Seen> {
    let mut session = connect_root();
    let (seen, truncated) = changes_as(&mut session, table, since, 0).unwrap_or_else(|error| panic!("row changes: {error}"));
    assert!(!truncated);
    session.disconnect().unwrap();
    seen
}

/// The rows of `table`, each value as the bytes of its text.
fn content(table: &str) -> Vec<Vec<Option<String>>> {
    let database = database_name();
    let columns = admin_rows(&format!(
        "SELECT CONCAT('HEX(CONCAT(`', COLUMN_NAME, '`))') FROM information_schema.COLUMNS \
         WHERE TABLE_SCHEMA = '{database}' AND TABLE_NAME = '{table}' ORDER BY ORDINAL_POSITION"
    ));
    let columns: Vec<String> = columns.into_iter().map(|row| row[0].clone().unwrap()).collect();
    let mut rows = admin_rows(&format!("SELECT {} FROM `{database}`.`{table}`", columns.join(", ")));
    rows.sort();
    rows
}

const TYPES: &str = r"
  id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
  ti TINYINT, tu TINYINT UNSIGNED, si SMALLINT UNSIGNED, mi MEDIUMINT UNSIGNED, ms MEDIUMINT, iu INT UNSIGNED,
  bu BIGINT UNSIGNED, bi BIGINT, f FLOAT, d DOUBLE, de DECIMAL(20,6), y YEAR, da DATE, dt DATETIME(6), d0 DATETIME,
  ts TIMESTAMP(3) NULL, t0 TIMESTAMP NULL, tm TIME(2), b BIT(12), b64 BIT(64),
  c CHAR(10), v VARCHAR(500), l VARCHAR(50) CHARACTER SET latin1, u2 VARCHAR(20) CHARACTER SET ucs2,
  bn BINARY(6), vb VARBINARY(20), bl BLOB, tx TEXT, lt LONGTEXT,
  e ENUM('a','b''c','d,e'), s SET('x','y','z'), j JSON, g POINT,
  gen INT GENERATED ALWAYS AS (ti + 1) VIRTUAL, st INT GENERATED ALWAYS AS (ti + 2) STORED";

fn typed_statements(table: &str) -> Vec<String> {
    let columns = "ti, tu, si, mi, ms, iu, bu, bi, f, d, de, y, da, dt, d0, ts, t0, tm, b, b64, c, v, l, u2, bn, vb, bl, tx, lt, e, s, j, g";
    vec![
        format!(
            r#"INSERT INTO {table} ({columns}) VALUES (-5, 200, 65000, 16000000, -8000000, 4000000000, 18446744073709551615, -9223372036854775808,
              0.1, 1.0e-200, -12345678901234.567891, 2026, '2026-12-31', '2026-12-31 23:59:58.123456', '2001-02-03 04:05:06',
              '2026-06-01 10:00:00.250', '1999-12-31 23:59:59', '-101:02:03.50', b'101010101010', 18446744073709551615, 'pad ',
              'it''s \\ a \n new line ☃ 😀', 'café', 'żółć', x'01020000', x'00FF10', x'00DEADBEEF00', 'text \\n', 'long', 'b''c', 'x,z',
              '{{"a": [1, 2.5, "x\\"y", null, true], "ü": -7}}', ST_GeomFromText('POINT(1.5 -2)'))"#
        ),
        format!("INSERT INTO {table} (id) VALUES (10)"),
        format!(r"INSERT INTO {table} (id, y, da, v, l, vb, tx, e, s, c, tm, f, d) VALUES (11, 0, '1000-01-01', '', '', '', 'nul \0 end', 'd,e', '', '', '00:00:00', -3.4e38, 12345678.9)"),
        format!("UPDATE {table} SET ti = 7, v = 'other', l = 'ÿ', j = '[]', g = NULL, ts = NULL, bu = 9223372036854775808 WHERE id = 1"),
        format!("UPDATE {table} SET f = 2.5, bn = x'0A', e = 'a', s = 'y', b = 1, tm = '10:00:00', g = ST_GeomFromText('POINT(0 0)') WHERE id = 10"),
        format!("UPDATE {table} SET id = 4000000001 WHERE id = 11"),
        format!("UPDATE {table} SET ts = '2030-01-01 00:00:00.001', dt = '2030-01-01 00:00:00.000001' WHERE id = 1"),
        format!("DELETE FROM {table} WHERE id = 4000000001"),
        format!("DELETE FROM {table} WHERE id = 1"),
        format!("DELETE FROM {table} WHERE id = 10"),
    ]
}

/// Runs the statements one by one, reads them back, undoes them from the last, and compares the table at each step.
fn round_trip(table: &str, statements: &[String], prepare: &[&str]) {
    let since = now();
    let mut contents = vec![content(table)];
    for statement in statements {
        let mut all: Vec<String> = prepare.iter().map(|text| (*text).to_owned()).collect();
        all.push(statement.clone());
        admin(&all);
        contents.push(content(table));
    }
    // The time is in whole seconds: what the test wrote right before may be in it too.
    let mut seen: Vec<Seen> = changes(table, since).into_iter().filter(|change| change.kind != "ddl").collect();
    assert!(seen.len() >= statements.len(), "one change per statement: {seen:#?}");
    let seen = seen.split_off(seen.len() - statements.len());
    let mut transactions: Vec<&str> = seen.iter().map(|change| change.transaction.as_str()).collect();
    transactions.dedup();
    assert_eq!(transactions.len(), statements.len(), "each statement is a transaction of its own: {transactions:?}");
    for (at, change) in seen.iter().enumerate().rev() {
        assert_eq!(content(table), contents[at + 1]);
        let undo = change.undo.as_deref().unwrap_or_else(|| panic!("no undo of `{}`: {change:#?}", statements[at]));
        admin(&[undo.to_owned()]);
        assert_eq!(content(table), contents[at], "after `{undo}` of `{}`", statements[at]);
    }
}

#[test]
#[ignore = "needs a live server (see module docs)"]
fn row_changes_of_every_type_are_read_back_and_undone_one_by_one() {
    let (database, name) = (database_name(), unique("rowlog"));
    let table = format!("`{database}`.`{name}`");
    let _cleanup = Cleanup(vec![name.clone()]);
    admin(&[format!("CREATE TABLE {table} ({TYPES})")]);
    assert!(env().handle.capabilities().has(Capability::QueryRowChanges));
    if !logging() {
        let mut session = connect_root();
        let error = changes_as(&mut session, &name, 0, 0).expect_err("no binary log");
        assert_eq!(rejected(error).0, "row_changes.no_log");
        return;
    }
    // Several files: the reading starts in the one that holds `since`.
    admin(&["FLUSH BINARY LOGS".into(), "FLUSH BINARY LOGS".into(), "FLUSH BINARY LOGS".into()]);
    round_trip(&name, &typed_statements(&table), &[]);
    if CFG.driver == "mysql" {
        // The whole transaction as one compressed event. A table made anew: its ids start at 1.
        admin(&[format!("DROP TABLE {table}"), format!("CREATE TABLE {table} ({TYPES})")]);
        round_trip(&name, &typed_statements(&table), &["SET SESSION binlog_transaction_compression = ON"]);
    }
}

#[test]
#[ignore = "needs a live server (see module docs)"]
fn row_changes_show_the_values_and_the_columns_an_update_changed() {
    if !logging() {
        return;
    }
    let (database, name) = (database_name(), unique("rowshow"));
    let table = format!("`{database}`.`{name}`");
    let _cleanup = Cleanup(vec![name.clone()]);
    let since = now();
    admin(&[
        format!("CREATE TABLE {table} ({TYPES})"),
        format!("INSERT INTO {table} (id, tu, bu, de, e, s, ts, l, v) VALUES (1, 255, 18446744073709551615, 1.5, 'b''c', 'x,z', '2026-06-01 10:00:00.250', 'é', 'v')"),
        "BEGIN".into(),
        format!("UPDATE {table} SET v = 'w', ti = 1 WHERE id = 1"),
        format!("UPDATE {table} SET v = 'z' WHERE id = 1"),
        "COMMIT".into(),
    ]);
    let seen = changes(&name, since);
    assert_eq!(seen.iter().map(|change| change.kind.as_str()).collect::<Vec<_>>(), ["ddl", "insert", "update", "update"]);
    let row = &seen[1].after;
    assert_eq!(row["tu"], json!(255));
    assert_eq!(row["bu"], json!(18_446_744_073_709_551_615_u64));
    assert_eq!((&row["de"], &row["e"], &row["s"]), (&json!("1.500000"), &json!("b'c"), &json!("x,z")));
    assert_eq!(row["ts"], json!("2026-06-01 10:00:00.25 UTC"));
    assert_eq!(row["ti"], Value::Null);
    assert_eq!(seen[2].changed, json!(["ti", "v", "gen", "st"]));
    assert_eq!(row["l"], json!("é"));
    assert_eq!((&seen[2].before["v"], &seen[2].after["v"]), (&json!("v"), &json!("w")));
    assert_eq!(seen[2].transaction, seen[3].transaction, "one transaction");
    assert_ne!(seen[1].transaction, seen[2].transaction);
    // The newest are kept.
    let mut session = connect_root();
    let (newest, truncated) = changes_as(&mut session, &name, since, 1).unwrap();
    assert!(truncated && newest.len() == 1 && newest[0].after["v"] == "z", "{newest:?}");
    session.disconnect().unwrap();
    // The undo of a change that was changed since finds no row.
    admin(&[seen[2].undo.clone().unwrap()]);
    assert_eq!(admin_rows(&format!("SELECT v FROM {table}"))[0][0].as_deref(), Some("z"));
}

#[test]
#[ignore = "needs a live server (see module docs)"]
fn row_changes_that_cannot_be_undone_say_why() {
    if !logging() {
        return;
    }
    let (database, name) = (database_name(), unique("rowblock"));
    let table = format!("`{database}`.`{name}`");
    let _cleanup = Cleanup(vec![name.clone()]);
    let since = now();
    let blocked = |name: &str| {
        changes(name, since).into_iter().filter(|change| change.kind != "ddl").map(|change| (change.kind, change.blocked)).collect::<Vec<_>>()
    };
    let is = |kind: &str, blocked: Option<&str>| (kind.to_owned(), blocked.map(str::to_owned));
    admin(&[
        format!("CREATE TABLE {table} (id INT PRIMARY KEY, v VARCHAR(20), w INT)"),
        format!("INSERT INTO {table} VALUES (1, 'a', 1)"),
        format!("ALTER TABLE {table} ADD INDEX by_v (v)"),
    ]);
    assert_eq!(blocked(&name), [is("insert", None)], "an index leaves the columns as they are");
    admin(&["SET SESSION binlog_row_image = 'MINIMAL'".into(), format!("UPDATE {table} SET v = 'b' WHERE id = 1"), format!("DELETE FROM {table} WHERE id = 1")]);
    assert_eq!(blocked(&name), [is("insert", None), is("update", Some("image")), is("delete", Some("image"))]);
    admin(&["SET SESSION binlog_format = 'STATEMENT'".into(), format!("INSERT INTO {table} VALUES (2, 'a', 1)")]);
    admin(&[format!("TRUNCATE TABLE {table}")]);
    assert_eq!(blocked(&name)[3..], [is("statement", Some("statement")), is("truncate", Some("removed"))]);
    admin(&[format!("ALTER TABLE {table} ADD COLUMN x INT"), format!("INSERT INTO {table} VALUES (3, 'a', 1, 1)")]);
    let now = blocked(&name);
    assert_eq!((now[0].clone(), now.last().unwrap().clone()), (is("insert", Some("altered")), is("insert", None)), "{now:?}");
}

#[test]
#[ignore = "needs a live server (see module docs)"]
fn row_changes_of_a_table_without_a_key_touch_the_very_row() {
    if !logging() {
        return;
    }
    let (database, name) = (database_name(), unique("rownokey"));
    let table = format!("`{database}`.`{name}`");
    let _cleanup = Cleanup(vec![name.clone()]);
    admin(&[
        format!("CREATE TABLE {table} (v VARCHAR(20), l VARCHAR(20) CHARACTER SET latin1, n INT)"),
        format!("INSERT INTO {table} VALUES ('A', 'É', 1), ('a', 'é', 1), ('a ', 'é', 1), (NULL, NULL, NULL)"),
    ]);
    round_trip(
        &name,
        &[
            format!("INSERT INTO {table} VALUES ('a', 'é', 1)"),
            format!("UPDATE {table} SET n = 2 WHERE CAST(v AS BINARY) = 'A'"),
            format!("DELETE FROM {table} WHERE v IS NULL"),
            format!("INSERT INTO {table} VALUES ('A', 'é', 2)"),
        ],
        &[],
    );
}

#[test]
#[ignore = "needs a live server (see module docs)"]
fn row_changes_need_the_replication_privileges() {
    if !logging() {
        return;
    }
    let (database, name, user) = (database_name(), unique("rowpriv"), format!("rowlog_{}", std::process::id()));
    let _cleanup = Cleanup(vec![name.clone()]);
    admin(&[
        format!("CREATE TABLE `{database}`.`{name}` (id INT PRIMARY KEY)"),
        format!("CREATE USER '{user}'@'%' IDENTIFIED BY 'Test-pass-1'"),
        format!("GRANT SELECT ON `{database}`.* TO '{user}'@'%'"),
    ]);
    let root = root_uri();
    let (scheme, rest) = root.split_once("://").unwrap();
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    let session = connect_with(&format!("{scheme}://{user}:Test-pass-1@{host}"));
    let refused = session.map(|mut session| changes_as(&mut session, &name, 0, 0).map(|_| ()));
    admin(&[format!("DROP USER '{user}'@'%'")]);
    assert_eq!(rejected(refused.expect("connect").expect_err("no privilege")).0, "row_changes.denied");
}

#[test]
#[ignore = "needs a live server (see module docs)"]
fn compressed_row_changes_are_listed_as_such() {
    if CFG.driver != "mariadb" || !logging() {
        return;
    }
    let (database, name) = (database_name(), unique("rowzip"));
    let table = format!("`{database}`.`{name}`");
    let _cleanup = Cleanup(vec![name.clone()]);
    let since = now();
    admin(&["SET GLOBAL log_bin_compress = ON".into()]);
    admin(&[format!("CREATE TABLE {table} (id INT PRIMARY KEY, v TEXT)"), format!("INSERT INTO {table} VALUES (1, REPEAT('a', 5000))")]);
    admin(&["SET GLOBAL log_bin_compress = OFF".into()]);
    let seen: Vec<Seen> = changes(&name, since).into_iter().filter(|change| change.kind != "ddl").collect();
    assert!(seen.len() == 1 && seen[0].kind == "insert", "{seen:?}");
    // Compressed, or already uncompressed by the server for a reader that did not ask for it.
    assert!(seen[0].blocked.as_deref() == Some("compressed") || seen[0].undo.is_some(), "{seen:?}");
    println!("compressed: {:?}", seen[0].blocked);
}

/// A log of `TABLEX_ROW_LOG_DOUBLINGS` doublings of 1,000 rows (the default: 128,000 rows): how long it takes to read for the table that
/// was written and for one that was not, and that a cancel in the middle ends the read and leaves the session usable.
#[test]
#[ignore = "needs a live server (see module docs)"]
fn a_big_log_is_read_and_a_cancel_stops_it() {
    if !logging() {
        return;
    }
    let database = database_name();
    let (name, quiet) = (unique("rowbig"), unique("rowquiet"));
    let _cleanup = Cleanup(vec![name.clone(), quiet.clone()]);
    let since = now();
    let table = format!("`{database}`.`{name}`");
    let doublings = env_number("TABLEX_ROW_LOG_DOUBLINGS", 6) as u32;
    let mut statements = vec![
        format!("CREATE TABLE {table} (id INT AUTO_INCREMENT PRIMARY KEY, v VARCHAR(200))"),
        format!("CREATE TABLE `{database}`.`{quiet}` (id INT PRIMARY KEY)"),
        format!("INSERT INTO {table} (v) VALUES {}", vec!["(REPEAT('x', 100))"; 1000].join(", ")),
    ];
    statements.extend((0..doublings).map(|_| format!("INSERT INTO {table} (v) SELECT v FROM {table}")));
    statements.push(format!("UPDATE {table} SET v = 'changed'"));
    statements.push(format!("INSERT INTO `{database}`.`{quiet}` VALUES (1)"));
    admin(&statements);
    let mut session = connect_root();
    let started = Instant::now();
    let (seen, truncated) = changes_as(&mut session, &name, since, 2000).unwrap();
    let whole = started.elapsed();
    assert!(truncated && seen.len() == 2000 && seen.iter().all(|change| change.kind == "update"), "the newest are kept: {}", seen.len());
    let started = Instant::now();
    assert_eq!(changes_as(&mut session, &quiet, since, 2000).unwrap().0.len(), 2);
    println!("{} rows written: read in {whole:?}, for another table in {:?}", 2000 << doublings, started.elapsed());
    let connection_id = session.connection_id();
    for delay in [Duration::ZERO, whole / 4, whole / 2] {
        let operation = session.begin_operation().unwrap();
        let id = operation.id();
        let request = json!({"kind": "sql_row_changes", "operation_id": id.0, "database": database, "object": null, "offset": 0, "limit": 2000, "payload": {"table": name, "since": since}});
        let round = cancel_after(connection_id, id, delay, || session.open_query(&request.to_string()));
        assert!(round.outcome.contains("cancel") && !round.lost, "{delay:?}: {round:?}");
    }
    assert_eq!(changes_as(&mut session, &quiet, since, 2000).unwrap().0.len(), 2, "the session still reads");
    session.disconnect().unwrap();
}
