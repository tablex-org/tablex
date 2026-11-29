//! Live tests of Find Data against real servers, through the real driver dylibs and the same `DriverFinder` a tab uses (its setup, its
//! one-read column catalog, its watchdog): the statements `sql::plan` writes are run and must find exactly the rows they say (case,
//! wildcards, quotes, a backslash, a word, a regex, a number, tables of other character sets). `#[ignore]`d: each needs its dedicated
//! test server and builds the driver in release mode (into `rust-engine/target/release`, delete it afterwards).
//!
//! ```text
//! TABLEX_TEST_PG_URI=postgres://tablex:tablex@127.0.0.1:55432/tablex \
//! TABLEX_TEST_MYSQL_URI=mysql://tablex:tablex@127.0.0.1:53306/tablex \
//! TABLEX_TEST_MARIADB_URI=mariadb://tablex:tablex@127.0.0.1:53307/tablex \
//!   cargo test -p tablex-gpui --bin tablex-gpui find_data::live -- --ignored --nocapture --test-threads=1
//! ```

// The tests sit in their own module (the scan that keeps driver sessions behind the connector skips what follows this line).
#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use engine_driver_conformance::fixtures::MysqlFixture;
    use engine_driver_conformance::harness::{Conn, Ctx, Failure};
    use engine_driver_conformance::SqlFixture;

    use crate::app::accounts::DriverCatalog;
    use crate::app::data_transfer::Namespace;
    use crate::app::structure_edit::apply::ApplyControl;
    use crate::app::find_data::run::{DriverFinder, FindSession, SearchFail, TABLE_TIMEOUT};
    use crate::app::find_data::sql::{plan, MatchMode, SearchOptions};
    use crate::connections::ConnectionKind;
    use crate::sql_ddl::compare::qualifier_of;
    use crate::sql_ddl::live::dylib;
    use crate::sql_filter::sql_string_literal;
    use crate::sql_table::SqlDialect;

    fn exec(conn: &mut Conn<'_>, statements: &[String]) {
        for sql in statements {
            conn.exec(sql).unwrap_or_else(|failure| match failure {
                Failure::Fail(message) | Failure::Skip(message) => panic!("`{sql}`: {message}"),
            });
        }
    }

    /// A finder on a session of its own, as a tab opens one.
    fn finder(ctx: &Ctx<'_>, namespace: &Namespace, kind: ConnectionKind) -> DriverFinder {
        let session = ctx.handle.connect(&serde_json::json!({ "uri": ctx.uri }).to_string()).expect("a session of its own");
        DriverFinder::from_catalog(DriverCatalog::of_session_on(session, Arc::clone(&ctx.handle)), namespace.clone(), kind).expect("the session is set up")
    }

    /// The ids (sorted) of the rows the search of `table` finds, the statement run by the finder.
    fn found(finder: &mut DriverFinder, kind: ConnectionKind, namespace: &Namespace, table: &str, options: SearchOptions) -> Vec<i64> {
        let control = ApplyControl::default();
        let columns = finder.all_columns(&control, TABLE_TIMEOUT).expect("the columns").expect("read in one query").remove(table).expect("the table is there");
        let options = SearchOptions { legacy_regex: finder.legacy_regex(), ..options };
        let planned = plan(kind, qualifier_of(kind, &namespace.database, &namespace.schema).as_deref(), table, &columns, &options).expect("a statement").expect("columns to search");
        assert_eq!(planned.key.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["id"], "the primary key is the row's key");
        eprintln!("{}", planned.sql);
        let rows = finder.search(table, &planned.sql, &control, TABLE_TIMEOUT).unwrap_or_else(|error| panic!("`{}`: {error:?}", planned.sql));
        let mut ids: Vec<i64> = rows.iter().map(|row| row[0].as_deref().expect("an id").parse().expect("a number")).collect();
        ids.sort();
        ids
    }

    fn searches(fixture: &dyn SqlFixture, uri: &str, dylib: std::path::PathBuf, kind: ConnectionKind) {
        let ctx = Ctx::load(&dylib, uri, fixture).expect("load the driver");
        let guard = ctx.scratch(false).expect("scratch");
        let namespace = match kind {
            ConnectionKind::Postgres => Namespace { connection: "live".into(), database: guard.scratch.database.clone(), schema: guard.scratch.name.clone() },
            _ => Namespace { connection: "live".into(), database: guard.scratch.name.clone(), schema: guard.scratch.name.clone() },
        };
        let mut conn = ctx.connect().expect("connect");
        let text = |value: &str| sql_string_literal(SqlDialect::for_kind(kind), value);
        let rows = [
            (1, "Acme 100% pure", Some("first"), 7),
            (2, "acme_corp", None, 8),
            (3, "ACME", Some("x"), 100),
            (4, "it's acme", Some("y"), 9),
            (5, "back\\slash", Some("z"), 10),
            (6, "the acme.", Some("q"), 11),
            (7, "Acmeville", Some("w"), 12),
            (8, "c:\\dir\\'s", None, 13),
        ];
        let mut statements = vec![format!("CREATE TABLE {} (id bigint PRIMARY KEY, name varchar(50), bio text, qty integer)", guard.table("people"))];
        for (id, name, bio, qty) in rows {
            let bio = bio.map_or("NULL".to_owned(), text);
            statements.push(format!("INSERT INTO {} (id, name, bio, qty) VALUES ({id}, {}, {bio}, {qty})", guard.table("people"), text(name)));
        }
        // Tables of other character sets: a collation named on such a column fails (error 1253) unless the column is converted first.
        let mysql_family = matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb);
        if mysql_family {
            for (table, charset) in [("people_latin1", "latin1"), ("people_utf8", "utf8")] {
                statements.push(format!("CREATE TABLE {} (id bigint PRIMARY KEY, name varchar(50), bio text) DEFAULT CHARSET={charset}", guard.table(table)));
                for (id, name) in [(1, "Caf\u{e9} Acme"), (2, "acme"), (3, "other")] {
                    statements.push(format!("INSERT INTO {} (id, name, bio) VALUES ({id}, {}, {})", guard.table(table), text(name), text("note")));
                }
            }
        }
        exec(&mut conn, &statements);
        let mut finder = finder(&ctx, &namespace, kind);
        // The tables are listed, and the columns read in one query say what `describe` says.
        let tables = finder.tables().expect("the tables");
        assert!(tables.iter().any(|name| name == "people"), "{tables:?}");
        let control = ApplyControl::default();
        let all = finder.all_columns(&control, TABLE_TIMEOUT).unwrap().unwrap();
        let described = finder.columns("people").unwrap().expect("described");
        let summary = |columns: &[engine_driver_api::sql::TableColumn]| columns.iter().map(|column| (column.name.clone(), column.primary_key)).collect::<Vec<_>>();
        assert_eq!(summary(&all["people"]), summary(&described), "one query and describe agree on the columns and the key");
        let mut find = |table: &str, needle: &str, mode, case_sensitive| found(&mut finder, kind, &namespace, table, SearchOptions { text: needle.into(), mode, case_sensitive, ..SearchOptions::default() });
        assert_eq!(find("people", "acme", MatchMode::Contains, false), [1, 2, 3, 4, 6, 7], "contains, any case");
        assert_eq!(find("people", "ACME", MatchMode::Contains, true), [3], "contains, case matters");
        assert_eq!(find("people", "Acme", MatchMode::Contains, true), [1, 7]);
        assert_eq!(find("people", "100%", MatchMode::Contains, false), [1], "a percent sign is a character");
        assert_eq!(find("people", "e_c", MatchMode::Contains, false), [2], "an underscore is a character");
        assert_eq!(find("people", "acme", MatchMode::StartsWith, false), [1, 2, 3, 7]);
        assert_eq!(find("people", "Acme", MatchMode::StartsWith, true), [1, 7]);
        assert_eq!(find("people", "acme", MatchMode::WholeWord, false), [1, 3, 4, 6], "acme_corp and Acmeville are other words");
        assert_eq!(find("people", "Acme", MatchMode::WholeWord, true), [1]);
        assert_eq!(find("people", "back\\slash", MatchMode::Contains, false), [5], "a backslash is a character");
        assert_eq!(find("people", "it's", MatchMode::Contains, false), [4], "a quote is a character");
        assert_eq!(find("people", "\\dir\\'s", MatchMode::Contains, false), [8], "a backslash and a quote together");
        assert_eq!(find("people", "^ac.e_", MatchMode::Regex, false), [2]);
        assert_eq!(find("people", "^ACME$", MatchMode::Regex, true), [3]);
        assert_eq!(find("people", "100", MatchMode::Contains, false), [1, 3], "text that holds it, and the number column that equals it");
        assert_eq!(find("people", "12", MatchMode::Contains, false), [7], "a number is found by its value");
        if mysql_family {
            for table in ["people_latin1", "people_utf8"] {
                assert_eq!(find(table, "acme", MatchMode::Contains, false), [1, 2], "{table}: any case");
                assert_eq!(find(table, "Acme", MatchMode::Contains, true), [1], "{table}: case matters");
                assert_eq!(find(table, "caf\u{e9}", MatchMode::StartsWith, false), [1], "{table}: a character of the set");
                assert_eq!(find(table, "acme", MatchMode::WholeWord, true), [2], "{table}: a word");
                assert_eq!(find(table, "^c.f", MatchMode::Regex, false), [1], "{table}: a regex");
            }
        }
        drop(find);
        // The session is read-only: nothing the search sends can change a row.
        let refused = finder.search("people", &format!("DELETE FROM {}", guard.table("people")), &control, TABLE_TIMEOUT);
        assert!(matches!(refused, Err(SearchFail::Failed(_))), "{refused:?}");
        assert_eq!(conn.rows(&format!("SELECT count(*) FROM {}", guard.table("people"))).unwrap()[0][0], "8", "nothing was deleted");
        // A statement that runs too long is cancelled: the watchdog goes first here (1 s + 1 s of grace, the server's own limit is 5 s).
        let sleep = if kind == ConnectionKind::Postgres { "SELECT pg_sleep(30)" } else { "SELECT SLEEP(30)" };
        let begun = Instant::now();
        let outcome = finder.search("people", sleep, &control, Duration::from_secs(1));
        assert!(begun.elapsed() < Duration::from_secs(8), "cut short: {:?}", begun.elapsed());
        if kind == ConnectionKind::Postgres {
            assert_eq!(outcome, Err(SearchFail::TimedOut));
        }
        // And the session is usable afterwards.
        assert_eq!(finder.search("people", "SELECT 1", &control, TABLE_TIMEOUT).unwrap()[0][0].as_deref(), Some("1"));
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
    fn postgres_finds_what_the_statements_say() {
        let Some(uri) = uri("TABLEX_TEST_PG_URI") else { return };
        searches(&engine_driver_conformance::fixtures::PostgresFixture, &uri, dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]), ConnectionKind::Postgres);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MYSQL_URI"]
    fn mysql_finds_what_the_statements_say() {
        let Some(uri) = uri("TABLEX_TEST_MYSQL_URI") else { return };
        searches(&MysqlFixture::MYSQL, &uri, dylib("dbengine-mysql", "dbengine_mysql", &["abi-v2"]), ConnectionKind::Mysql);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MARIADB_URI"]
    fn mariadb_finds_what_the_statements_say() {
        let Some(uri) = uri("TABLEX_TEST_MARIADB_URI") else { return };
        searches(&MysqlFixture::MARIADB, &uri, dylib("dbengine-mariadb", "dbengine_mariadb", &["abi-v2"]), ConnectionKind::Mariadb);
    }
}
