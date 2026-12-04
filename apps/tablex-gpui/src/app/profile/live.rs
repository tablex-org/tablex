//! Live tests of Column Profile against real servers, through the real driver dylibs and the same session setup a tab uses (the
//! `DriverFinder`: read only where the server has it, the server's own statement limit, the watchdog): the numbers a profile reports
//! are checked against the data the test wrote (and a hand-written query), on a small table read whole and, where the server has the
//! rows for it, a table of 1.2 million rows that is sampled and then read whole. `#[ignore]`d: each needs its dedicated test server
//! and builds the driver in release mode (into `rust-engine/target/release`, delete it afterwards).
//!
//! ```text
//! TABLEX_TEST_PG_URI=postgres://tablex:tablex@127.0.0.1:55432/tablex \
//! TABLEX_TEST_MYSQL_URI=mysql://tablex:tablex@127.0.0.1:53306/tablex \
//! TABLEX_TEST_CLICKHOUSE_URI=clickhouse://tablex:tablex@127.0.0.1:58123/tablex \
//!   cargo test -p tablex-gpui --bin tablex-gpui profile::live -- --ignored --nocapture --test-threads=1
//! ```

// The tests sit in their own module (the scan that keeps driver sessions behind the connector skips what follows this line).
#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use engine_driver_conformance::fixtures::{ClickHouseFixture, DuckdbFixture, MysqlFixture, PostgresFixture, SqliteFixture};
    use engine_driver_conformance::harness::{Conn, Ctx, Failure};
    use engine_driver_conformance::SqlFixture;

    use crate::app::accounts::DriverCatalog;
    use crate::app::data_transfer::Namespace;
    use crate::app::find_data::run::{DriverFinder, FindSession, FindSource, SearchFail};
    use crate::app::profile::model::{ColumnProfile, Scope};
    use crate::app::profile::run::{run, run_histogram, Event, HistogramJob, Job};
    use crate::app::profile::sql::{Kind, Sample, STATEMENT_SECS};
    use crate::app::structure_edit::apply::ApplyControl;
    use crate::connections::ConnectionKind;
    use crate::sql_ddl::live::dylib;

    fn exec(conn: &mut Conn<'_>, statements: &[String]) {
        for sql in statements {
            conn.exec(sql).unwrap_or_else(|failure| match failure {
                Failure::Fail(message) | Failure::Skip(message) => panic!("`{sql}`: {message}"),
            });
        }
    }

    /// The rows of the small table: `(id, name, qty, price, born, flag, note)`.
    #[derive(Clone)]
    struct Row {
        id: i64,
        name: Option<String>,
        qty: Option<i64>,
        price: f64,
        born: String,
        flag: bool,
        note: Option<String>,
    }

    fn rows() -> Vec<Row> {
        (1..=100i64)
            .map(|id| Row {
                id,
                name: (id % 10 != 0).then(|| format!("n{}", id % 7)),
                qty: (id % 25 != 0).then_some(id),
                price: id as f64 * 1.5,
                born: (chrono::NaiveDate::from_ymd_opt(2020, 1, 1).unwrap() + chrono::Duration::days(id)).to_string(),
                flag: id % 3 == 0,
                note: (id % 4 != 0).then(|| "x".repeat((id % 5 + 1) as usize)),
            })
            .collect()
    }

    fn insert(kind: ConnectionKind, table: &str, rows: &[Row]) -> Vec<String> {
        let text = |value: &Option<String>| value.as_ref().map_or("NULL".to_owned(), |text| format!("'{text}'"));
        let flag = |on: bool| match (kind, on) {
            (ConnectionKind::Mysql | ConnectionKind::Mariadb, on) => if on { "1" } else { "0" }.to_owned(),
            (_, on) => on.to_string(),
        };
        rows.chunks(50)
            .map(|chunk| {
                let values: Vec<String> = chunk
                    .iter()
                    .map(|row| {
                        let qty = row.qty.map_or("NULL".to_owned(), |qty| qty.to_string());
                        format!("({}, {}, {qty}, {:.2}, '{}', {}, {})", row.id, text(&row.name), row.price, row.born, flag(row.flag), text(&row.note))
                    })
                    .collect();
                format!("INSERT INTO {table} (id, name, qty, price, born, flag, note) VALUES {}", values.join(", "))
            })
            .collect()
    }

    fn create(kind: ConnectionKind, table: &str) -> String {
        match kind {
            ConnectionKind::Postgres => format!("CREATE TABLE {table} (id bigint PRIMARY KEY, name varchar(40), qty integer, price numeric(10,2), born date, flag boolean, note text)"),
            ConnectionKind::Clickhouse => format!(
                "CREATE TABLE {table} (id Int64, name Nullable(String), qty Nullable(Int32), price Nullable(Decimal(10,2)), born Nullable(Date), flag Nullable(Bool), note Nullable(String)) ENGINE = MergeTree ORDER BY id"
            ),
            ConnectionKind::Duckdb => format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, name VARCHAR, qty INTEGER, price DECIMAL(10,2), born DATE, flag BOOLEAN, note VARCHAR)"),
            ConnectionKind::Sqlite => format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, name TEXT, qty INTEGER, price NUMERIC, born DATE, flag BOOLEAN, note TEXT)"),
            _ => format!("CREATE TABLE {table} (id bigint PRIMARY KEY, name varchar(40), qty integer, price decimal(10,2), born date, flag tinyint(1), note text)"),
        }
    }

    /// A source of sessions of their own, as a tab opens them (the driver's setup, the profile's statement limit).
    fn source(ctx: &Ctx<'_>, kind: ConnectionKind) -> FindSource {
        let (handle, uri) = (Arc::clone(&ctx.handle), ctx.uri.clone());
        FindSource::Injected(Arc::new(move |namespace: &Namespace| -> Result<Box<dyn FindSession>, String> {
            let session = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).map_err(|error| error.to_string())?;
            Ok(Box::new(DriverFinder::from_catalog_limited(DriverCatalog::of_session_on(session, Arc::clone(&handle)), namespace.clone(), kind, STATEMENT_SECS)?))
        }))
    }

    fn profile(ctx: &Ctx<'_>, kind: ConnectionKind, namespace: &Namespace, table: &str, only: Option<&str>, all_rows: bool) -> (Scope, HashMap<String, ColumnProfile>) {
        let job = Job { namespace: namespace.clone(), kind, table: table.to_owned(), is_table: true, only: only.map(str::to_owned), all_rows, source: source(ctx, kind), control: Arc::new(ApplyControl::default()) };
        let seen = std::sync::Mutex::new((None, HashMap::new(), Vec::new()));
        run(job, &|event| {
            let mut seen = seen.lock().unwrap();
            match event {
                Event::Scope(scope) => seen.0 = Some(scope),
                Event::Column(profile) => {
                    seen.1.insert(profile.name.clone(), *profile);
                }
                Event::Failed(message) => seen.2.push(message),
                Event::Columns(_) | Event::Finished => {}
            }
        });
        let (scope, columns, failed) = seen.into_inner().unwrap();
        assert!(failed.is_empty(), "{failed:?}");
        (scope.expect("the scope was sent"), columns)
    }

    fn number(text: &Option<String>) -> f64 {
        text.as_deref().unwrap_or_else(|| panic!("a number was expected")).trim().parse().unwrap_or_else(|_| panic!("{text:?} is not a number"))
    }

    fn near(actual: f64, expected: f64, what: &str) {
        assert!((actual - expected).abs() < 1e-3, "{what}: {actual} against {expected}");
    }

    fn finder(ctx: &Ctx<'_>, namespace: &Namespace, kind: ConnectionKind) -> DriverFinder {
        let session = ctx.handle.connect(&serde_json::json!({ "uri": ctx.uri }).to_string()).expect("a session of its own");
        DriverFinder::from_catalog_limited(DriverCatalog::of_session_on(session, Arc::clone(&ctx.handle)), namespace.clone(), kind, STATEMENT_SECS).expect("the session is set up")
    }

    fn profiles(fixture: &dyn SqlFixture, uri: &str, dylib: std::path::PathBuf, kind: ConnectionKind, big: bool) {
        let ctx = Ctx::load(&dylib, uri, fixture).expect("load the driver");
        let guard = ctx.scratch(false).expect("scratch");
        let namespace = match kind {
            ConnectionKind::Postgres | ConnectionKind::Duckdb => Namespace { connection: "live".into(), database: guard.scratch.database.clone(), schema: guard.scratch.name.clone() },
            ConnectionKind::Sqlite => Namespace { connection: "live".into(), database: "main".into(), schema: "main".into() },
            _ => Namespace { connection: "live".into(), database: guard.scratch.name.clone(), schema: guard.scratch.name.clone() },
        };
        let mut conn = ctx.connect().expect("connect");
        let data = rows();
        let qualified = guard.table("prof");
        exec(&mut conn, &[create(kind, &qualified)]);
        exec(&mut conn, &insert(kind, &qualified, &data));

        // ---- the small table is read whole, and every number is the data's ---------------------------------------------------
        let (scope, columns) = profile(&ctx, kind, &namespace, "prof", None, false);
        assert_eq!((scope.total, scope.sample, scope.approximate), (Some(100), None, false), "{scope:?}");
        assert_eq!(columns.len(), 7, "{:?}", columns.keys());
        let id = &columns["id"];
        assert_eq!((id.rows, id.non_null, id.distinct, id.approximate), (100, 100, Some(100), false));
        near(number(&id.min), 1.0, "id min");
        near(number(&id.max), 100.0, "id max");
        near(number(&id.avg), 50.5, "id avg");
        near(number(&id.median), 50.0, "id lower median of 1..=100");
        let qty: Vec<i64> = data.iter().filter_map(|row| row.qty).collect();
        let qty_profile = &columns["qty"];
        assert_eq!((qty_profile.rows, qty_profile.non_null, qty_profile.nulls(), qty_profile.distinct), (100, 96, 4, Some(96)));
        near(number(&qty_profile.min), 1.0, "qty min");
        near(number(&qty_profile.max), 99.0, "qty max");
        near(number(&qty_profile.avg), qty.iter().sum::<i64>() as f64 / 96.0, "qty avg");
        let mut sorted = qty.clone();
        sorted.sort();
        near(number(&qty_profile.median), sorted[(96 - 1) / 2] as f64, "qty lower median");
        // The same counts as a hand-written query says.
        let hand = conn.rows(&format!("SELECT COUNT(*), COUNT(qty), COUNT(DISTINCT qty), MIN(qty), MAX(qty) FROM {qualified}")).expect("the hand-written query");
        let ours = [qty_profile.rows.to_string(), qty_profile.non_null.to_string(), qty_profile.distinct.unwrap().to_string(), qty_profile.min.clone().unwrap(), qty_profile.max.clone().unwrap()];
        assert_eq!(hand[0].iter().map(|cell| cell.trim().to_owned()).collect::<Vec<_>>(), ours, "a profile and a query agree");
        let price = &columns["price"];
        near(number(&price.min), 1.5, "price min");
        near(number(&price.max), 150.0, "price max");
        near(number(&price.avg), 75.75, "price avg");
        // Text: the extremes, the lengths and the most frequent values (the most frequent first, then by value).
        let name = &columns["name"];
        let names: Vec<&String> = data.iter().filter_map(|row| row.name.as_ref()).collect();
        assert_eq!((name.nulls(), name.distinct, name.min.as_deref(), name.max.as_deref()), (10, Some(7), Some("n0"), Some("n6")));
        let mut counts: HashMap<&str, u64> = HashMap::new();
        names.iter().for_each(|name| *counts.entry(name.as_str()).or_default() += 1);
        let mut expected: Vec<(String, u64)> = counts.into_iter().map(|(value, count)| (value.to_owned(), count)).collect();
        expected.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        assert_eq!(name.top, expected, "the top values");
        let note = &columns["note"];
        let lengths: Vec<u64> = data.iter().filter_map(|row| row.note.as_ref()).map(|note| note.chars().count() as u64).collect();
        assert_eq!((note.nulls(), note.len_min, note.len_max), (25, lengths.iter().copied().min(), lengths.iter().copied().max()));
        near(note.len_avg.unwrap(), lengths.iter().sum::<u64>() as f64 / lengths.len() as f64, "note length avg");
        // Dates: the extremes, and an average that is a date.
        let born = &columns["born"];
        assert_eq!((born.distinct, born.min.as_deref().map(|text| &text[..10]), born.max.as_deref().map(|text| &text[..10])), (Some(100), Some("2020-01-02"), Some("2020-04-10")));
        assert!(born.avg.as_deref().is_some_and(|avg| avg.starts_with("2020-02-")), "{:?}", born.avg);
        assert!(born.median.as_deref().is_some_and(|median| median.starts_with("2020-02-")), "{:?}", born.median);
        let flag = &columns["flag"];
        assert_eq!((flag.distinct, flag.top.first().map(|(_, count)| *count), flag.top.get(1).map(|(_, count)| *count)), (Some(2), Some(67), Some(33)));
        // The histograms: one bar per integer, or twenty over the range; every row is in one bar.
        let histogram = |column: &ColumnProfile, sample: Sample| {
            run_histogram(HistogramJob {
                namespace: namespace.clone(),
                kind,
                table: "prof".into(),
                column: column.name.clone(),
                data_type: column.data_type.clone(),
                non_null: column.non_null,
                sample,
                source: source(&ctx, kind),
                control: Arc::new(ApplyControl::default()),
            })
            .unwrap_or_else(|error| panic!("{} histogram: {error}", column.name))
        };
        let bars = histogram(id, Sample::Whole);
        assert_eq!((bars.buckets.len(), bars.buckets.iter().map(|bar| bar.count).sum::<u64>()), (20, 100), "id: 1 to 100 in twenty bars of five");
        assert!(bars.buckets.iter().all(|bar| bar.count == 5), "{:?}", bars.buckets.iter().map(|bar| bar.count).collect::<Vec<_>>());
        let bars = histogram(qty_profile, Sample::Whole);
        assert_eq!(bars.buckets.iter().map(|bar| bar.count).sum::<u64>(), 96, "qty: the NULLs are in no bar");
        let bars = histogram(born, Sample::Whole);
        assert_eq!((bars.buckets.len(), bars.buckets.iter().map(|bar| bar.count).sum::<u64>()), (20, 100), "born: twenty bars over the dates");
        assert!(bars.buckets[0].count > 0 && bars.buckets[19].count > 0, "the first and the last day are in the first and the last bar");
        assert!(bars.buckets[0].label.starts_with("2020-01-02"), "{}", bars.buckets[0].label);
        assert_eq!(Kind::Date, crate::app::profile::sql::kind_of(kind, &born.data_type));

        // ---- the session is read only (where the server can), and a statement that runs too long is cancelled ----------------
        let mut session = finder(&ctx, &namespace, kind);
        let control = ApplyControl::default();
        if matches!(kind, ConnectionKind::Postgres | ConnectionKind::Mysql | ConnectionKind::Mariadb) {
            let refused = session.search("prof", &format!("DELETE FROM {qualified}"), &control, Duration::from_secs(10));
            assert!(matches!(refused, Err(SearchFail::Failed(_))), "{refused:?}");
            assert_eq!(conn.rows(&format!("SELECT COUNT(*) FROM {qualified}")).unwrap()[0][0].trim(), "100", "nothing was deleted");
        }
        let sleep = match kind {
            ConnectionKind::Postgres => "SELECT pg_sleep(30)",
            ConnectionKind::Clickhouse => "SELECT sleep(3)",
            // An embedded engine has nothing to wait on.
            ConnectionKind::Sqlite | ConnectionKind::Duckdb => "SELECT 1",
            _ => "SELECT SLEEP(30)",
        };
        let control = Arc::new(ApplyControl::default());
        let stop = Arc::clone(&control);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            stop.cancel();
        });
        let begun = Instant::now();
        let outcome = session.search("prof", sleep, &control, Duration::from_secs(60));
        canceller.join().unwrap();
        assert!(begun.elapsed() < Duration::from_secs(8), "cancelled, not finished: {:?}", begun.elapsed());
        let embedded = matches!(kind, ConnectionKind::Sqlite | ConnectionKind::Duckdb);
        assert!(embedded || matches!(outcome, Err(SearchFail::Cancelled) | Err(SearchFail::Failed(_))), "{outcome:?}");
        // The session is usable afterwards.
        let after = session.search("prof", "SELECT 1", &ApplyControl::default(), Duration::from_secs(10));
        assert!(after.is_ok() || kind == ConnectionKind::Clickhouse, "{after:?}");

        // ---- a table that is bigger than the threshold: a sample, then all the rows -------------------------------------------
        if !big {
            return;
        }
        let large = guard.table("big");
        let statements = match kind {
            ConnectionKind::Postgres => vec![format!("CREATE TABLE {large} (id bigint)"), format!("INSERT INTO {large} SELECT g FROM generate_series(1, 1200000) g"), format!("ANALYZE {large}")],
            ConnectionKind::Duckdb => vec![format!("CREATE TABLE {large} (id BIGINT)"), format!("INSERT INTO {large} SELECT range + 1 FROM range(1200000)")],
            _ => vec![format!("CREATE TABLE {large} (id Int64) ENGINE = MergeTree ORDER BY id"), format!("INSERT INTO {large} SELECT number + 1 FROM numbers(1200000)")],
        };
        exec(&mut conn, &statements);
        let (scope, columns) = profile(&ctx, kind, &namespace, "big", Some("id"), false);
        assert_eq!((scope.total, scope.sample), (None, Some(100_000)), "{scope:?}");
        let sampled = &columns["id"];
        if kind == ConnectionKind::Postgres {
            // Pages at random: about the sample, not exactly.
            assert!(scope.percent.is_some() && scope.estimate.is_some_and(|estimate| estimate > 1_000_000), "{scope:?}");
            assert!((50_000..=200_000).contains(&sampled.rows), "about 100,000 rows: {}", sampled.rows);
        } else {
            assert_eq!(sampled.rows, 100_000, "the first rows");
        }
        assert_eq!(sampled.distinct, Some(sampled.rows), "exact on the sample");
        let (scope, columns) = profile(&ctx, kind, &namespace, "big", Some("id"), true);
        assert_eq!((scope.total, scope.sample, scope.approximate), (None, None, true), "{scope:?}");
        let all = &columns["id"];
        assert_eq!((all.rows, all.non_null), (1_200_000, 1_200_000));
        if matches!(kind, ConnectionKind::Clickhouse | ConnectionKind::Duckdb) {
            assert!(all.approximate, "{kind:?} counts the distinct values of a big table approximately");
            let distinct = all.distinct.unwrap() as f64;
            assert!((distinct - 1_200_000.0).abs() / 1_200_000.0 < 0.05, "uniq is within 5%: {distinct}");
        } else {
            assert_eq!((all.approximate, all.distinct), (false, Some(1_200_000)), "PostgreSQL stays exact");
        }
        near(number(&all.min), 1.0, "min");
        near(number(&all.max), 1_200_000.0, "max");
    }

    fn uri(var: &str) -> Option<String> {
        let value = std::env::var(var).ok();
        if value.is_none() {
            eprintln!("skipped: {var} is not set");
        }
        value
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_PG_URI"]
    fn postgres_profiles_what_the_data_says() {
        let Some(uri) = uri("TABLEX_TEST_PG_URI") else { return };
        profiles(&PostgresFixture, &uri, dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]), ConnectionKind::Postgres, true);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MYSQL_URI"]
    fn mysql_profiles_what_the_data_says() {
        let Some(uri) = uri("TABLEX_TEST_MYSQL_URI") else { return };
        profiles(&MysqlFixture::MYSQL, &uri, dylib("dbengine-mysql", "dbengine_mysql", &["abi-v2"]), ConnectionKind::Mysql, false);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MARIADB_URI"]
    fn mariadb_profiles_what_the_data_says() {
        let Some(uri) = uri("TABLEX_TEST_MARIADB_URI") else { return };
        profiles(&MysqlFixture::MARIADB, &uri, dylib("dbengine-mariadb", "dbengine_mariadb", &["abi-v2"]), ConnectionKind::Mariadb, false);
    }

    #[test]
    #[ignore = "builds the SQLite driver"]
    fn sqlite_profiles_what_the_data_says() {
        let dir = tempfile::TempDir::new().unwrap();
        let uri = format!("sqlite://{}", dir.path().join("profile.db").display());
        profiles(&SqliteFixture, &uri, dylib("dbengine-sqlite", "dbengine_sqlite", &[]), ConnectionKind::Sqlite, false);
    }

    #[test]
    #[ignore = "builds the DuckDB driver (the engine is compiled in: minutes)"]
    fn duckdb_profiles_what_the_data_says() {
        let dir = tempfile::TempDir::new().unwrap();
        let uri = format!("duckdb://{}", dir.path().join("profile.duckdb").display());
        profiles(&DuckdbFixture, &uri, dylib("dbengine-duckdb", "dbengine_duckdb", &[]), ConnectionKind::Duckdb, true);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI"]
    fn clickhouse_profiles_what_the_data_says() {
        let Some(uri) = uri("TABLEX_TEST_CLICKHOUSE_URI") else { return };
        profiles(&ClickHouseFixture, &uri, dylib("dbengine-clickhouse", "dbengine_clickhouse", &[]), ConnectionKind::Clickhouse, true);
    }
}
