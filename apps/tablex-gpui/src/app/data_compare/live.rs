//! Live round trips of Data Compare against real servers, through the real driver dylibs: the real `PageReader` pages both tables (a
//! snapshot each, read only, keyset paging), the compare runs as a tab runs it (`run::run`, Auto mode), the script it writes is planned as
//! the review dialog plans it (`sql_ddl::plan`, a `SyncRows` change) and applied by the same runner the Schema Compare live tests use, and
//! the compare runs again: nothing may be left. `#[ignore]`d: each needs its dedicated test server and builds the driver in release mode
//! (into `rust-engine/target/release`, delete it afterwards). On the Linux box the servers of the Mac are reached with a reverse tunnel
//! (`ssh -N -R 55432:127.0.0.1:55432 -R 53306:127.0.0.1:53306 -R 53307:127.0.0.1:53307 <box>`), and the driver is found under its
//! macOS name through a symlink (`ln -s libdbengine_postgres.so libdbengine_postgres.dylib`, and the same for mysql and mariadb).
//!
//! ```text
//! TABLEX_TEST_PG_URI=postgres://tablex:tablex@127.0.0.1:55432/tablex \
//! TABLEX_TEST_MYSQL_URI=mysql://tablex:tablex@127.0.0.1:53306/tablex \
//! TABLEX_TEST_MARIADB_URI=mariadb://tablex:tablex@127.0.0.1:53307/tablex \
//!   cargo test -p tablex-gpui --bin tablex-gpui data_compare::live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each test makes two scratch namespaces (a schema or a database each, dropped afterwards, the tables with them).

// The tests sit in their own module (the scan that keeps driver sessions behind the connector skips what follows this line).
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use engine_driver_conformance::fixtures::{MysqlFixture, PostgresFixture};
    use engine_driver_conformance::harness::{describe, Conn, Ctx, Failure, ScratchGuard};
    use engine_driver_conformance::SqlFixture;

    use crate::app::data_compare::core::script::{script_statements, ScriptOptions, ScriptTarget};
    use crate::app::data_compare::core::{build_mapping, ColumnPlan, Mapping, Status};
    use crate::app::data_compare::read::{info_of, side_query, sql_target};
    use crate::app::data_compare::run::{self, Done, FeedSource, Job, Mode, SideJob};
    use crate::app::data_transfer::reader::{PageReader, Query};
    use crate::app::data_transfer::Namespace;
    use crate::app::schema_compare::read::{describe_one, session_supports_schemas};
    use crate::app::structure_edit::apply::ApplyControl;
    use crate::connections::ConnectionKind;
    use crate::sql_ddl::apply::{apply, Outcome, StatementRunner};
    use crate::sql_ddl::live::dylib;
    use crate::sql_ddl::{dialect_for, plan, Change, TableId};
    use crate::sql_table::SqlDialect;

    struct Flavour {
        kind: ConnectionKind,
        double: &'static str,
        /// A single-precision float: what a literal read back as text can never ask for exactly.
        single: &'static str,
        /// The collation of the text key: a case-insensitive one orders `a, B, c, D`, the bytes `B, D, a, c`.
        collate: &'static str,
        /// An integer key the server numbers itself (PostgreSQL: `GENERATED ALWAYS`, which refuses a value unless it is overridden).
        identity: &'static str,
        /// What an `INSERT` into it says to give the numbers.
        overriding: &'static str,
    }

    fn exec(conn: &mut Conn<'_>, statements: &[String]) {
        for sql in statements {
            conn.exec(sql).unwrap_or_else(|failure| match failure {
                Failure::Fail(message) | Failure::Skip(message) => panic!("`{sql}`: {message}"),
            });
        }
    }

    fn namespace_of(kind: ConnectionKind, guard: &ScratchGuard<'_>) -> Namespace {
        match kind {
            ConnectionKind::Postgres => Namespace { connection: "live".into(), database: guard.scratch.database.clone(), schema: guard.scratch.name.clone() },
            _ => Namespace { connection: "live".into(), database: guard.scratch.name.clone(), schema: guard.scratch.name.clone() },
        }
    }

    /// One side of a compare: a server, and a namespace of it.
    struct End<'a> {
        ctx: &'a Ctx<'a>,
        kind: ConnectionKind,
        namespace: Namespace,
    }

    /// What the tab's Compare button makes of the tables: the mapping, the two read statements and the script target.
    struct Prepared {
        mapping: Mapping,
        no_rollback: Option<String>,
        target: (Namespace, String),
        script_target: ScriptTarget,
        source_query: Query,
        target_query: Query,
    }

    fn prepare(source: (&End<'_>, &str), target: (&End<'_>, &str), key: &[&str], tolerance: f64) -> Prepared {
        let info = |end: &End<'_>, table: &str| {
            let conn = end.ctx.connect().expect("connect");
            let supports = session_supports_schemas(&conn.session, end.kind);
            info_of(describe_one(&conn.session, &end.namespace, supports, table).expect("describe").unwrap_or_else(|| panic!("{table} exists")))
        };
        let (source_info, target_info) = (info(source.0, source.1), info(target.0, target.1));
        let key: Vec<String> = key.iter().map(|name| (*name).to_owned()).collect();
        let mapping = build_mapping(source.0.kind, &source_info.columns, target.0.kind, &target_info.columns, &key, &Default::default(), tolerance).expect("a mapping");
        let (source_dialect, target_dialect) = (SqlDialect::for_kind(source.0.kind), SqlDialect::for_kind(target.0.kind));
        let plan = &mapping.plan;
        let names = |side: fn(&ColumnPlan) -> &str| plan.columns.iter().map(side).collect::<Vec<_>>();
        let key_of = |side: fn(&ColumnPlan) -> &str| plan.key.iter().map(|at| side(&plan.columns[*at])).collect::<Vec<_>>();
        let source_query = side_query(source.0.kind, source_dialect, &source.0.namespace, source.1, &source_info, &names(|column| column.source_name.as_str()), &key_of(|column| column.source_name.as_str())).expect("source query");
        let target_query = side_query(target.0.kind, target_dialect, &target.0.namespace, target.1, &target_info, &names(|column| column.name.as_str()), &key_of(|column| column.name.as_str())).expect("target query");
        let schema = Some(target.0.namespace.schema.as_str()).filter(|schema| !schema.is_empty());
        let table = crate::sql_table::qualified_table(target_dialect, schema, target.1).expect("a table name");
        Prepared {
            mapping,
            no_rollback: target_info.no_rollback.clone(),
            target: (target.0.namespace.clone(), target.1.to_owned()),
            script_target: ScriptTarget { sql: sql_target(target.0.kind, target_dialect), table, kind: target.0.kind },
            source_query,
            target_query,
        }
    }

    /// A reader of its own over a session of its own, as a run opens one.
    fn feed(end: &End<'_>, control: &Arc<ApplyControl>) -> FeedSource {
        let session = end.ctx.handle.connect(&serde_json::json!({ "uri": end.ctx.uri }).to_string()).expect("a session of its own");
        let (handle, control, kind) = (Arc::clone(&end.ctx.handle), Arc::clone(control), end.kind);
        let database = Some(end.namespace.database.clone());
        FeedSource::Injected(Box::new(move || Box::new(PageReader::from_session(session, handle, control, true, kind, database).expect("the reader opens"))))
    }

    fn job_of(source: &End<'_>, target: &End<'_>, prepared: &Prepared, mode: Mode) -> Job {
        let control = Arc::new(ApplyControl::default());
        Job {
            plan: prepared.mapping.plan.clone(),
            source: SideJob { source: feed(source, &control), query: prepared.source_query.clone() },
            target: SideJob { source: feed(target, &control), query: prepared.target_query.clone() },
            mode,
            control,
            spill_dir: crate::app::data_compare::core::spill::default_parent(),
            keep: crate::app::data_compare::core::KEEP_LIMIT,
        }
    }

    fn compare(source: &End<'_>, target: &End<'_>, prepared: &Prepared, mode: Mode) -> Done {
        run::run(job_of(source, target, prepared, mode), &|_| {}).unwrap_or_else(|error| panic!("the compare failed: {error}"))
    }

    /// A server that says how many rows each statement changed, as the apply's session does.
    struct Counting<'a, 'b>(&'a mut Conn<'b>);

    impl StatementRunner for Counting<'_, '_> {
        fn run(&mut self, sql: &str) -> Result<(), String> {
            self.0.exec(sql).map_err(|failure| match failure {
                Failure::Fail(message) | Failure::Skip(message) => message,
            })
        }

        fn run_counted(&mut self, sql: &str) -> Result<Option<u64>, String> {
            let page = self.0.run(sql).map_err(|error| describe(&error))?;
            Ok(page.total_count.filter(|_| page.total_is_exact && page.columns.is_empty()))
        }
    }

    /// The script of every difference, planned as the review dialog plans it and run as the apply runs it. Returns the script and what the
    /// apply says; the run itself must have succeeded.
    fn apply_script(conn: &mut Conn<'_>, prepared: &Prepared, done: &Done) -> (String, crate::sql_ddl::Planned, Outcome) {
        let kind = prepared.script_target.kind;
        // As Execute makes it: updates guarded by the old values.
        let (_, counts) = script_statements(&prepared.mapping.plan, &prepared.script_target, ScriptOptions { guard_updates: true }, done.store.rows.iter()).expect("a script");
        assert_eq!(counts.skipped, 0, "{:?}", counts.reasons);
        let change = change_of(prepared, done);
        let dialect = dialect_for(kind).unwrap();
        let planned = plan(dialect, std::slice::from_ref(&change));
        assert!(planned.executable(), "{:?}", planned.first_error());
        // The rows go in one transaction on every server, MySQL and MariaDB included, unless the table's engine cannot take it back.
        assert_eq!(planned.transactional, prepared.no_rollback.is_none(), "{} plans the rows without a transaction", dialect.label());
        let script = planned.script();
        eprintln!("--- {} ---\n{script}", dialect.label());
        let outcome = apply(&planned, &mut Counting(conn));
        assert_eq!(outcome.transactional, prepared.no_rollback.is_none());
        (script, planned, outcome)
    }

    fn assert_tally(done: &Done, expected: (u64, u64, u64, u64)) {
        let tally = done.tally;
        assert_eq!((tally.same, tally.different, tally.only_source, tally.only_target), expected, "{:?}", done.store.rows);
    }

    /// Applies the script of the difference between two tables of one server and checks that the same compare finds none after it.
    fn converge(source: &End<'_>, target: &End<'_>, conn: &mut Conn<'_>, prepared: &Prepared, first: &Done, same_after: u64) -> String {
        let (script, planned, outcome) = apply_script(conn, prepared, first);
        assert!(outcome.succeeded() && !outcome.rolled_back, "{}", outcome.report(&planned.steps()));
        assert!(outcome.short.is_empty(), "every statement changed the rows it must: {:?}", outcome.short);
        assert_tally(&compare(source, target, prepared, Mode::Auto), (same_after, 0, 0, 0));
        script
    }

    fn round_trip(fixture: &dyn SqlFixture, uri: &str, dylib: std::path::PathBuf, flavour: Flavour) {
        let kind = flavour.kind;
        let ctx = Ctx::load(&dylib, uri, fixture).expect("load the driver");
        let (source_guard, target_guard) = (ctx.scratch(false).expect("source scratch"), ctx.scratch(false).expect("target scratch"));
        let (source_end, target_end) = (End { ctx: &ctx, kind, namespace: namespace_of(kind, &source_guard) }, End { ctx: &ctx, kind, namespace: namespace_of(kind, &target_guard) });
        let (s, t) = (&source_guard, &target_guard);
        let mut conn = ctx.connect().expect("connect");
        let Flavour { double, single, collate, identity, overriding, .. } = flavour;
        exec(
            &mut conn,
            &[
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, name varchar(50), qty int, price decimal(10,2), ratio {double}, f4 {single}, doc json)", s.table("items")),
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, name varchar(50), qty int, price decimal(12,3), ratio {double}, f4 {single}, doc json)", t.table("items")),
                // A text key a case-insensitive collation orders differently from its bytes.
                format!("CREATE TABLE {} (name varchar(20) {collate} PRIMARY KEY, label varchar(20))", s.table("words")),
                format!("CREATE TABLE {} (name varchar(20) {collate} PRIMARY KEY, label varchar(20))", t.table("words")),
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, email varchar(40) UNIQUE)", s.table("emails")),
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, email varchar(40) UNIQUE)", t.table("emails")),
                format!("CREATE TABLE {} (id int {identity} PRIMARY KEY, name varchar(20))", s.table("numbered")),
                format!("CREATE TABLE {} (id int {identity} PRIMARY KEY, name varchar(20))", t.table("numbered")),
                format!("CREATE TABLE {} (id int PRIMARY KEY, body varchar(20))", s.table("notes")),
                format!("CREATE TABLE {} (id int PRIMARY KEY, body varchar(20))", t.table("notes")),
                format!("INSERT INTO {} VALUES (1, 'same', 10, 1.50, 0.1, 0.5, '{{\"a\": 1}}'), (2, 'it''s changed', NULL, 2.25, 1.0, 0.1, '{{\"a\": 2}}'), (3, 'only in source', 3, 3.00, 2.0, 1.5, '{{\"b\": 3}}'), (5, 'close', 1, 5.00, 0.30000000000000004, 2.5, '{{\"k\": 5}}')", s.table("items")),
                format!("INSERT INTO {} VALUES (1, 'same', 10, 1.500, 0.1, 0.5, '{{\"a\": 1}}'), (2, 'changed', 5, 2.250, 1.0, 0.2, '{{\"a\": 3}}'), (4, 'only in target', 4, 4.000, 4.0, 4.5, '{{\"c\": 4}}'), (5, 'close', 1, 5.000, 0.3, 2.5, '{{\"k\": 5}}')", t.table("items")),
                format!("INSERT INTO {} VALUES ('a', '1'), ('B', '2'), ('c', '3'), ('D', '4')", s.table("words")),
                format!("INSERT INTO {} VALUES ('a', '1'), ('B', 'x'), ('D', '4'), ('e', '5')", t.table("words")),
                // Key 1 is inserted with the address key 5 holds now (and deleted), key 7 is updated to the address key 8 holds (and deleted).
                format!("INSERT INTO {} VALUES (1, 'a@e'), (2, 'b@e'), (7, 'c@e')", s.table("emails")),
                format!("INSERT INTO {} VALUES (2, 'b@e'), (5, 'a@e'), (7, 'x@e'), (8, 'c@e')", t.table("emails")),
                format!("INSERT INTO {}{overriding} VALUES (10, 'ten'), (11, 'eleven'), (12, 'twelve')", s.table("numbered")),
                format!("INSERT INTO {}{overriding} VALUES (10, 'ten'), (12, 'old')", t.table("numbered")),
                format!("INSERT INTO {} VALUES (1, 'new'), (2, 'new2')", s.table("notes")),
                format!("INSERT INTO {} VALUES (1, 'old'), (2, 'old2')", t.table("notes")),
            ],
        );

        // ---- items: a NULL against a value, a decimal of another scale, a float within a tolerance, a single-precision float and a
        // JSON that differ (neither can be asked back through a literal), one row on each side only ----
        let exact = prepare((&source_end, "items"), (&target_end, "items"), &["id"], 0.0);
        let before = compare(&source_end, &target_end, &exact, Mode::Auto);
        assert_eq!(before.mode, Mode::Merge, "a numeric key is in the order of its bytes");
        // 1 and 1.500 are the same decimal; the float that differs in its last digit is a difference without a tolerance.
        assert_tally(&before, (1, 2, 1, 1));
        let tolerant = prepare((&source_end, "items"), (&target_end, "items"), &["id"], 1e-9);
        let first = compare(&source_end, &target_end, &tolerant, Mode::Auto);
        assert_tally(&first, (2, 1, 1, 1));
        let changed = first.store.rows.iter().find(|row| row.status == Status::Different).unwrap();
        assert_eq!(changed.changed.iter().map(|at| tolerant.mapping.plan.columns[*at as usize].name.as_str()).collect::<Vec<_>>(), ["name", "qty", "f4", "doc"], "{changed:?}");
        assert!(!tolerant.mapping.plan.columns.iter().any(|column| column.name == "f4" && column.guard), "a single-precision float is not asked back");
        let script = converge(&source_end, &target_end, &mut conn, &tolerant, &first, 4);
        assert!(script.contains("it''s changed") && script.contains("DELETE") && script.contains("INSERT"), "{script}");
        // The update asks the old name and quantity (they compare exactly), not the float or the JSON.
        // (MariaDB's `json` is a long text: an exact value that can be asked back.)
        for column in ["f4", "doc"].into_iter().filter(|column| *column != "doc" || kind != ConnectionKind::Mariadb) {
            assert!(!script.contains(&format!("AND \"{column}\"")) && !script.contains(&format!("AND `{column}`")), "{column} is in the guard: {script}");
        }
        assert!(script.contains("AND \"name\" = 'changed'") || script.contains("AND `name` = 'changed'"), "{script}");

        // ---- words: the text key; MySQL and MariaDB order it by a collation, so Merge cannot be used and Auto goes on by partition ----
        let words = prepare((&source_end, "words"), (&target_end, "words"), &["name"], 0.0);
        let first = compare(&source_end, &target_end, &words, Mode::Auto);
        if matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb) {
            assert_eq!((first.mode, first.fell_back), (Mode::Partition, true), "the collation orders the key differently from its bytes");
            assert!(matches!(run::run(job_of(&source_end, &target_end, &words, Mode::Merge), &|_| {}), Err(crate::app::data_compare::core::CompareError::OrderMismatch(_))));
        }
        assert_tally(&first, (2, 1, 1, 1));
        converge(&source_end, &target_end, &mut conn, &words, &first, 4);
        // Both ways of walking agree on the converged tables.
        assert_tally(&compare(&source_end, &target_end, &words, Mode::Partition), (4, 0, 0, 0));

        // ---- emails: an insert takes the address a later delete frees, an update the address of another delete ----
        let emails = prepare((&source_end, "emails"), (&target_end, "emails"), &["id"], 0.0);
        let first = compare(&source_end, &target_end, &emails, Mode::Auto);
        assert_tally(&first, (1, 1, 1, 2));
        let script = converge(&source_end, &target_end, &mut conn, &emails, &first, 3);
        let at = |needle: &str| script.find(needle).unwrap_or_else(|| panic!("{needle} in {script}"));
        assert!(at("DELETE") < at("UPDATE") && at("UPDATE") < at("INSERT"), "{script}");

        // ---- numbered: an identity column (PostgreSQL's GENERATED ALWAYS refuses a number unless the insert overrides it) ----
        let numbered = prepare((&source_end, "numbered"), (&target_end, "numbered"), &["id"], 0.0);
        let first = compare(&source_end, &target_end, &numbered, Mode::Auto);
        assert_tally(&first, (1, 1, 1, 0));
        let script = converge(&source_end, &target_end, &mut conn, &numbered, &first, 3);
        assert_eq!(script.contains("OVERRIDING SYSTEM VALUE"), kind == ConnectionKind::Postgres, "{script}");

        // ---- notes: a row somebody changed after the compare makes the whole sync roll back, and the target is as it was ----
        let notes = prepare((&source_end, "notes"), (&target_end, "notes"), &["id"], 0.0);
        let first = compare(&source_end, &target_end, &notes, Mode::Auto);
        assert_tally(&first, (0, 2, 0, 0));
        exec(&mut conn, &[format!("UPDATE {} SET body = 'moved' WHERE id = 1", t.table("notes"))]);
        let (script, planned, outcome) = apply_script(&mut conn, &notes, &first);
        assert!(!outcome.succeeded() && outcome.rolled_back && outcome.applied.is_empty(), "{script}");
        assert_eq!(outcome.short.iter().map(|short| (short.expected, short.changed)).collect::<Vec<_>>(), [(1, 0)], "{script}");
        let report = outcome.report(&planned.steps());
        assert!(report.starts_with("1 statement changed a different number of rows than it should have") && report.contains("changed 0 of 1 row") && report.contains("rolled back") && report.contains("Compare again"), "{report}");
        // Neither row was written: the one that moved is as the other session left it, and the one that did not is as it was.
        assert_eq!(conn.scalar(&format!("SELECT body FROM {} WHERE id = 1", t.table("notes"))).unwrap(), "moved", "the row that changed is as it was");
        assert_eq!(conn.scalar(&format!("SELECT body FROM {} WHERE id = 2", t.table("notes"))).unwrap(), "old2", "the other row was not written either");
        // Compared again, the sync goes through.
        let again = compare(&source_end, &target_end, &notes, Mode::Auto);
        assert_tally(&again, (0, 2, 0, 0));
        converge(&source_end, &target_end, &mut conn, &notes, &again, 2);
    }

    /// A MyISAM table cannot roll back: the review is told so, the rows run without a transaction, and a stale row keeps what ran.
    fn myisam(fixture: &dyn SqlFixture, uri: &str, dylib: std::path::PathBuf, kind: ConnectionKind) {
        let ctx = Ctx::load(&dylib, uri, fixture).expect("load the driver");
        let (source_guard, target_guard) = (ctx.scratch(false).expect("source scratch"), ctx.scratch(false).expect("target scratch"));
        let (source_end, target_end) = (End { ctx: &ctx, kind, namespace: namespace_of(kind, &source_guard) }, End { ctx: &ctx, kind, namespace: namespace_of(kind, &target_guard) });
        let (s, t) = (&source_guard, &target_guard);
        let mut conn = ctx.connect().expect("connect");
        exec(
            &mut conn,
            &[
                format!("CREATE TABLE {} (id int PRIMARY KEY, body varchar(20)) ENGINE=MyISAM", s.table("legacy")),
                format!("CREATE TABLE {} (id int PRIMARY KEY, body varchar(20)) ENGINE=MyISAM", t.table("legacy")),
                format!("CREATE TABLE {} (id int PRIMARY KEY, body varchar(20)) ENGINE=InnoDB", t.table("modern")),
                format!("CREATE TABLE {} (id int PRIMARY KEY, body varchar(20)) ENGINE=InnoDB", s.table("modern")),
                format!("INSERT INTO {} VALUES (1, 'new'), (2, 'new2')", s.table("legacy")),
                format!("INSERT INTO {} VALUES (1, 'old'), (2, 'old2')", t.table("legacy")),
            ],
        );
        let legacy = prepare((&source_end, "legacy"), (&target_end, "legacy"), &["id"], 0.0);
        assert_eq!(legacy.no_rollback.as_deref(), Some("MyISAM"), "the engine is read with the catalog of the target");
        let modern = prepare((&source_end, "modern"), (&target_end, "modern"), &["id"], 0.0);
        assert_eq!(modern.no_rollback, None, "InnoDB can roll back");
        let first = compare(&source_end, &target_end, &legacy, Mode::Auto);
        assert_tally(&first, (0, 2, 0, 0));
        exec(&mut conn, &[format!("UPDATE {} SET body = 'moved' WHERE id = 1", t.table("legacy"))]);
        let (script, planned, outcome) = apply_script(&mut conn, &legacy, &first);
        let dialect = dialect_for(kind).unwrap();
        let warned = crate::sql_ddl::warnings(dialect, &[change_of(&legacy, &first)]);
        assert!(warned.iter().any(|warning| warning.message.contains("MyISAM") && warning.message.contains("cannot roll back")), "{warned:?}");
        assert!(!planned.transactional && !outcome.transactional, "the rows run without a BEGIN that could not be honoured");
        assert!(!outcome.succeeded() && !outcome.rolled_back, "{script}");
        // The stale row (1) was left alone by its guard; nothing can be taken back, so the apply stopped there: the other row (2) was not
        // written either, and the report says what ran stays applied.
        assert_eq!(conn.scalar(&format!("SELECT body FROM {} WHERE id = 1", t.table("legacy"))).unwrap(), "moved");
        assert_eq!(conn.scalar(&format!("SELECT body FROM {} WHERE id = 2", t.table("legacy"))).unwrap(), "old2", "the apply stops at the first stale row");
        let report = outcome.report(&planned.steps());
        assert!(report.contains("This table cannot roll back: the 1 statement(s) that ran stay applied.") && report.contains("changed 0 of 1 row") && !report.contains("was rolled back"), "{report}");
        // A statement that did change its row stays when a later one is stale (nothing can be taken back): the first update is written.
        exec(&mut conn, &[format!("UPDATE {} SET body = 'old' WHERE id = 1", t.table("legacy"))]);
        let second = compare(&source_end, &target_end, &legacy, Mode::Auto);
        exec(&mut conn, &[format!("UPDATE {} SET body = 'moved again' WHERE id = 2", t.table("legacy"))]);
        let (_, planned, outcome) = apply_script(&mut conn, &legacy, &second);
        assert!(!outcome.succeeded() && !outcome.rolled_back);
        assert_eq!(conn.scalar(&format!("SELECT body FROM {} WHERE id = 1", t.table("legacy"))).unwrap(), "new", "the update that found its row stays written");
        assert!(outcome.report(&planned.steps()).contains("the 2 statement(s) that ran stay applied."));
        // InnoDB, the same stale row: the whole sync is taken back.
        exec(&mut conn, &[format!("INSERT INTO {} VALUES (1, 'new'), (2, 'new2')", s.table("modern")), format!("INSERT INTO {} VALUES (1, 'old'), (2, 'old2')", t.table("modern"))]);
        let first = compare(&source_end, &target_end, &modern, Mode::Auto);
        exec(&mut conn, &[format!("UPDATE {} SET body = 'moved' WHERE id = 1", t.table("modern"))]);
        let (_, planned, outcome) = apply_script(&mut conn, &modern, &first);
        assert!(planned.transactional && outcome.rolled_back);
        assert_eq!(conn.scalar(&format!("SELECT body FROM {} WHERE id = 2", t.table("modern"))).unwrap(), "old2");
        // Aria, even with TRANSACTIONAL=1, is crash-safe and not transactional: the rows an insert gave it stay after a ROLLBACK.
        if kind == ConnectionKind::Mariadb {
            let aria = t.table("aria");
            exec(&mut conn, &[format!("CREATE TABLE {aria} (id int PRIMARY KEY, v int) ENGINE=Aria TRANSACTIONAL=1"), "BEGIN".to_owned(), format!("INSERT INTO {aria} VALUES (1, 1)"), "ROLLBACK".to_owned()]);
            let kept = conn.scalar(&format!("SELECT COUNT(*) FROM {aria}")).unwrap();
            eprintln!("Aria TRANSACTIONAL=1: rows after BEGIN; INSERT; ROLLBACK = {kept}");
            assert_eq!(kept, "1", "a transactional Aria table keeps its rows after a ROLLBACK");
            exec(&mut conn, &[format!("CREATE TABLE {} (id int PRIMARY KEY, v int) ENGINE=Aria TRANSACTIONAL=1", s.table("aria"))]);
            let aria_plan = prepare((&source_end, "aria"), (&target_end, "aria"), &["id"], 0.0);
            assert_eq!(aria_plan.no_rollback.as_deref(), Some("Aria"), "every Aria table is one that cannot roll back");
        }
    }

    /// The change `apply_script` plans for the differences in `done`, for the review's warnings.
    fn change_of(prepared: &Prepared, done: &Done) -> Change {
        let (statements, counts) = script_statements(&prepared.mapping.plan, &prepared.script_target, ScriptOptions { guard_updates: true }, done.store.rows.iter()).expect("a script");
        Change::SyncRows {
            table: TableId { schema: Some(prepared.target.0.schema.clone()).filter(|schema| !schema.is_empty()), name: prepared.target.1.clone() },
            statements: statements.iter().map(|statement| statement.sql.clone()).collect(),
            expected: statements.iter().map(|statement| statement.rows).collect(),
            deletes: counts.deletes,
            updates: counts.updates,
            inserts: counts.inserts,
            overrides_identity: counts.overrides_identity,
            no_rollback: prepared.no_rollback.clone(),
        }
    }

    /// A boolean of one server written to another: MySQL's `tinyint(1)` sends 1 and 0, PostgreSQL's boolean takes only TRUE and FALSE.
    fn booleans_cross(mysql_uri: &str, pg_uri: &str) {
        let mysql = Ctx::load(&dylib("dbengine-mysql", "dbengine_mysql", &["abi-v2"]), mysql_uri, &MysqlFixture::MYSQL).expect("load the MySQL driver");
        let pg = Ctx::load(&dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]), pg_uri, &PostgresFixture).expect("load the PostgreSQL driver");
        let (mysql_guard, pg_guard) = (mysql.scratch(false).expect("MySQL scratch"), pg.scratch(false).expect("PostgreSQL scratch"));
        let (mysql_end, pg_end) = (End { ctx: &mysql, kind: ConnectionKind::Mysql, namespace: namespace_of(ConnectionKind::Mysql, &mysql_guard) }, End { ctx: &pg, kind: ConnectionKind::Postgres, namespace: namespace_of(ConnectionKind::Postgres, &pg_guard) });
        let (mut mysql_conn, mut pg_conn) = (mysql.connect().expect("connect"), pg.connect().expect("connect"));
        exec(
            &mut mysql_conn,
            &[
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, flag tinyint(1), label varchar(10))", mysql_guard.table("flags")),
                format!("INSERT INTO {} VALUES (1, 1, 'a'), (2, 0, 'b'), (3, 1, 'c')", mysql_guard.table("flags")),
            ],
        );
        exec(
            &mut pg_conn,
            &[
                format!("CREATE TABLE {} (id bigint PRIMARY KEY, flag boolean, label varchar(10))", pg_guard.table("flags")),
                format!("INSERT INTO {} VALUES (1, true, 'a'), (2, true, 'b'), (4, false, 'd')", pg_guard.table("flags")),
            ],
        );
        // MySQL to PostgreSQL: the flag 0 of row 2 becomes FALSE, the new row 3 TRUE.
        let across = prepare((&mysql_end, "flags"), (&pg_end, "flags"), &["id"], 0.0);
        let first = compare(&mysql_end, &pg_end, &across, Mode::Auto);
        assert_tally(&first, (1, 1, 1, 1));
        let (script, planned, outcome) = apply_script(&mut pg_conn, &across, &first);
        assert!(outcome.succeeded(), "{}", outcome.report(&planned.steps()));
        assert!(script.contains("FALSE") && script.contains("TRUE") && outcome.short.is_empty(), "{script}");
        assert_tally(&compare(&mysql_end, &pg_end, &across, Mode::Auto), (3, 0, 0, 0));
        // PostgreSQL to MySQL: `true` and `false` become 1 and 0.
        exec(&mut pg_conn, &[format!("UPDATE {} SET flag = NOT flag WHERE id IN (1, 3)", pg_guard.table("flags")), format!("INSERT INTO {} VALUES (9, true, 'z')", pg_guard.table("flags"))]);
        let back = prepare((&pg_end, "flags"), (&mysql_end, "flags"), &["id"], 0.0);
        let first = compare(&pg_end, &mysql_end, &back, Mode::Auto);
        assert_tally(&first, (1, 2, 1, 0));
        let (script, planned, outcome) = apply_script(&mut mysql_conn, &back, &first);
        assert!(outcome.succeeded(), "{}", outcome.report(&planned.steps()));
        assert!(!script.contains("TRUE") && !script.contains("'true'") && outcome.short.is_empty(), "{script}");
        assert_tally(&compare(&pg_end, &mysql_end, &back, Mode::Auto), (4, 0, 0, 0));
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
    fn postgres_tables_converge_after_the_script() {
        let Some(uri) = uri("TABLEX_TEST_PG_URI") else { return };
        round_trip(
            &PostgresFixture,
            &uri,
            dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]),
            Flavour { kind: ConnectionKind::Postgres, double: "double precision", single: "real", collate: "", identity: "GENERATED ALWAYS AS IDENTITY", overriding: " OVERRIDING SYSTEM VALUE" },
        );
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MYSQL_URI"]
    fn mysql_tables_converge_after_the_script() {
        let Some(uri) = uri("TABLEX_TEST_MYSQL_URI") else { return };
        round_trip(
            &MysqlFixture::MYSQL,
            &uri,
            dylib("dbengine-mysql", "dbengine_mysql", &["abi-v2"]),
            Flavour { kind: ConnectionKind::Mysql, double: "double", single: "float", collate: "COLLATE utf8mb4_general_ci", identity: "AUTO_INCREMENT", overriding: "" },
        );
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MARIADB_URI"]
    fn mariadb_tables_converge_after_the_script() {
        let Some(uri) = uri("TABLEX_TEST_MARIADB_URI") else { return };
        round_trip(
            &MysqlFixture::MARIADB,
            &uri,
            dylib("dbengine-mariadb", "dbengine_mariadb", &["abi-v2"]),
            Flavour { kind: ConnectionKind::Mariadb, double: "double", single: "float", collate: "COLLATE utf8mb4_general_ci", identity: "AUTO_INCREMENT", overriding: "" },
        );
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MYSQL_URI"]
    fn a_mysql_myisam_table_runs_without_a_transaction_and_says_so() {
        let Some(uri) = uri("TABLEX_TEST_MYSQL_URI") else { return };
        myisam(&MysqlFixture::MYSQL, &uri, dylib("dbengine-mysql", "dbengine_mysql", &["abi-v2"]), ConnectionKind::Mysql);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MARIADB_URI"]
    fn a_mariadb_myisam_table_runs_without_a_transaction_and_says_so() {
        let Some(uri) = uri("TABLEX_TEST_MARIADB_URI") else { return };
        myisam(&MysqlFixture::MARIADB, &uri, dylib("dbengine-mariadb", "dbengine_mariadb", &["abi-v2"]), ConnectionKind::Mariadb);
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_MYSQL_URI and TABLEX_TEST_PG_URI"]
    fn a_mysql_flag_and_a_postgresql_boolean_are_written_to_each_other_as_the_target_takes_them() {
        let (Some(mysql), Some(pg)) = (uri("TABLEX_TEST_MYSQL_URI"), uri("TABLEX_TEST_PG_URI")) else { return };
        booleans_cross(&mysql, &pg);
    }
}
