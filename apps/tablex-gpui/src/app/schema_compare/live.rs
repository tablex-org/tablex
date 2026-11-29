//! Live convergence tests of Schema Compare against real servers, through the real driver dylibs. `#[ignore]`d: each needs its dedicated
//! test server and builds the driver in release mode (into `rust-engine/target/release`, delete it afterwards).
//!
//! ```text
//! TABLEX_TEST_PG_URI=postgres://tablex:tablex@127.0.0.1:55432/tablex \
//! TABLEX_TEST_MYSQL_URI=mysql://tablex:tablex@127.0.0.1:53306/tablex \
//! TABLEX_TEST_MARIADB_URI=mariadb://tablex:tablex@127.0.0.1:53307/tablex \
//!   cargo test -p tablex-gpui --bin tablex-gpui schema_compare::live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each test makes two scratch namespaces (a schema or a database each, dropped afterwards) with differences between them, reads both
//! with the reader a tab uses, diffs them, runs the script on the target and diffs again: nothing must be left.

use std::sync::atomic::AtomicBool;

use engine_driver_conformance::fixtures::MysqlFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_conformance::SqlFixture;

use super::super::data_transfer::Namespace;
use super::read::{describe_one, list_objects, read_side, session_supports_schemas, SchemaReader};
use crate::connections::ConnectionKind;
use crate::sql_ddl::apply::apply;
use crate::sql_ddl::compare::{assemble, diff, CompareOptions, SchemaDiff, Status};
use crate::sql_ddl::live::{dylib, Statements};
use crate::sql_ddl::{dialect_for, NameRules};

struct Flavour {
    kind: ConnectionKind,
    /// `bigint` primary key that counts up, and the same as an `integer`.
    big_key: &'static str,
    small_key: &'static str,
}

fn exec(conn: &mut Conn<'_>, statements: &[String]) {
    for sql in statements {
        conn.exec(sql).unwrap_or_else(|failure| match failure {
            Failure::Fail(message) | Failure::Skip(message) => panic!("`{sql}`: {message}"),
        });
    }
}

/// The reader of a tab (`DriverReader`) over the harness' connection: the same listing and describing, on another session.
struct LiveReader<'a, 'b> {
    conn: &'a mut Conn<'b>,
    namespace: Namespace,
    supports_schemas: bool,
}

impl SchemaReader for LiveReader<'_, '_> {
    fn list(&mut self) -> Result<Vec<(String, bool)>, String> {
        list_objects(&mut self.conn.session, &self.namespace, self.supports_schemas)
    }

    fn describe(&mut self, name: &str) -> Result<Option<engine_driver_api::sql::TableProperties>, String> {
        describe_one(&self.conn.session, &self.namespace, self.supports_schemas, name)
    }
}

fn read(ctx: &Ctx<'_>, kind: ConnectionKind, namespace: &Namespace, only: Option<&[&str]>, options: &CompareOptions) -> crate::sql_ddl::compare::SchemaSnapshot {
    let mut conn = ctx.connect().expect("connect");
    let supports_schemas = session_supports_schemas(&conn.session, kind);
    let mut reader = LiveReader { conn: &mut conn, namespace: namespace.clone(), supports_schemas };
    let rules = NameRules { ignore_case: options.ignore_case };
    read_side(&mut reader, kind, namespace, only.map(|names| (names, rules)), rules, options, &AtomicBool::new(false), &mut |_, _| {}).expect("read the schema")
}

type Snapshots = (crate::sql_ddl::compare::SchemaSnapshot, crate::sql_ddl::compare::SchemaSnapshot, SchemaDiff);

/// Reads both sides (each on its own server) and diffs them for the target's dialect.
fn compare_across(source: (&Ctx<'_>, ConnectionKind, &Namespace), target: (&Ctx<'_>, ConnectionKind, &Namespace), options: &CompareOptions) -> Snapshots {
    let source_snapshot = read(source.0, source.1, source.2, None, options);
    let names: Vec<&str> = source_snapshot.objects.keys().map(String::as_str).collect();
    let target_snapshot = read(target.0, target.1, target.2, Some(&names), options);
    let result = diff(&source_snapshot, &target_snapshot, dialect_for(target.1).unwrap(), options);
    (source_snapshot, target_snapshot, result)
}

fn compare(ctx: &Ctx<'_>, flavour: &Flavour, source: &Namespace, target: &Namespace, options: &CompareOptions) -> Snapshots {
    compare_across((ctx, flavour.kind, source), (ctx, flavour.kind, target), options)
}

fn namespace_of(kind: ConnectionKind, guard: &engine_driver_conformance::harness::ScratchGuard<'_>) -> Namespace {
    match kind {
        ConnectionKind::Postgres => Namespace { connection: "live".into(), database: guard.scratch.database.clone(), schema: guard.scratch.name.clone() },
        _ => Namespace { connection: "live".into(), database: guard.scratch.name.clone(), schema: guard.scratch.name.clone() },
    }
}

/// Runs the script of every checked object on `conn`, then compares again: nothing may be left.
fn script_and_converge(conn: &mut Conn<'_>, snapshots: &Snapshots, kind: ConnectionKind, again: impl FnOnce() -> Snapshots) {
    let (source_snapshot, target_snapshot, result) = snapshots;
    // Everything that differs, the changes that may lose data included (the tests' tables hold no rows).
    let included: Vec<bool> = result.objects.iter().map(|object| object.status != Status::Identical).collect();
    let dialect = dialect_for(kind).unwrap();
    let assembly = assemble(result, &included, source_snapshot, target_snapshot, dialect);
    let script = assembly.script(dialect, ("source", "target"));
    eprintln!("--- {} ---\n{}", dialect.label(), script.text);
    assert_eq!(script.not_generated, 0, "{}", script.text);
    let outcome = apply(&assembly.planned, &mut Statements(conn));
    assert!(outcome.succeeded(), "{}", outcome.report(&assembly.planned.steps()));
    let (_, _, left) = again();
    let left: Vec<_> = left.objects.iter().filter(|object| object.status != Status::Identical).map(|object| (&object.name, object.status, &object.items)).collect();
    assert!(left.is_empty(), "{left:#?}");
}

fn converges(fixture: &dyn SqlFixture, uri: &str, dylib: std::path::PathBuf, flavour: Flavour) {
    let ctx = Ctx::load(&dylib, uri, fixture).expect("load the driver");
    let (source_guard, target_guard) = (ctx.scratch(false).expect("source scratch"), ctx.scratch(false).expect("target scratch"));
    let namespace = |guard: &engine_driver_conformance::harness::ScratchGuard<'_>| match flavour.kind {
        ConnectionKind::Postgres => Namespace { connection: "live".into(), database: guard.scratch.database.clone(), schema: guard.scratch.name.clone() },
        _ => Namespace { connection: "live".into(), database: guard.scratch.name.clone(), schema: guard.scratch.name.clone() },
    };
    let (source, target) = (namespace(&source_guard), namespace(&target_guard));
    let (s, t) = (&source_guard, &target_guard);
    let mut conn = ctx.connect().expect("connect");
    let (big, small) = (flavour.big_key, flavour.small_key);
    exec(
        &mut conn,
        &[
            format!("CREATE TABLE {} (id {big}, name varchar(50) NOT NULL)", s.table("customers")),
            format!("CREATE TABLE {} (id {big}, customer_id bigint, note varchar(100), placed date, total decimal(10,2) DEFAULT 0)", s.table("orders")),
            format!("CREATE INDEX orders_note ON {} (note)", s.table("orders")),
            format!("ALTER TABLE {} ADD CONSTRAINT orders_customer_fk FOREIGN KEY (customer_id) REFERENCES {} (id) ON DELETE CASCADE", s.table("orders"), s.table("customers")),
            format!("CREATE TABLE {} (id integer PRIMARY KEY, label varchar(30))", s.table("only_source")),
            format!("CREATE TABLE {} (id {big}, name varchar(20))", t.table("customers")),
            format!("CREATE TABLE {} (id {small}, customer_id bigint, note varchar(10), legacy integer)", t.table("orders")),
            format!("CREATE INDEX orders_legacy ON {} (legacy)", t.table("orders")),
            format!("CREATE TABLE {} (id integer)", t.table("old_table")),
        ],
    );
    let options = CompareOptions { drop_target_only: true, ..CompareOptions::default() };
    let first = compare(&ctx, &flavour, &source, &target, &options);
    let status = |name: &str| first.2.objects.iter().find(|object| object.name == name).map(|object| object.status);
    assert_eq!(
        (status("only_source"), status("old_table"), status("orders"), status("customers")),
        (Some(Status::OnlySource), Some(Status::OnlyTarget), Some(Status::Different), Some(Status::Different)),
        "{:#?}",
        first.2.objects.iter().map(|o| (&o.name, o.status, &o.items)).collect::<Vec<_>>()
    );
    script_and_converge(&mut conn, &first, flavour.kind, || compare(&ctx, &flavour, &source, &target, &options));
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
fn postgres_schemas_converge_after_the_script() {
    let Some(uri) = uri("TABLEX_TEST_PG_URI") else { return };
    converges(
        &engine_driver_conformance::fixtures::PostgresFixture,
        &uri,
        dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]),
        Flavour { kind: ConnectionKind::Postgres, big_key: "bigserial PRIMARY KEY", small_key: "serial PRIMARY KEY" },
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI"]
fn mysql_databases_converge_after_the_script() {
    let Some(uri) = uri("TABLEX_TEST_MYSQL_URI") else { return };
    converges(
        &MysqlFixture::MYSQL,
        &uri,
        dylib("dbengine-mysql", "dbengine_mysql", &["abi-v2"]),
        Flavour { kind: ConnectionKind::Mysql, big_key: "bigint AUTO_INCREMENT PRIMARY KEY", small_key: "int AUTO_INCREMENT PRIMARY KEY" },
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI"]
fn mariadb_databases_converge_after_the_script() {
    let Some(uri) = uri("TABLEX_TEST_MARIADB_URI") else { return };
    converges(
        &MysqlFixture::MARIADB,
        &uri,
        dylib("dbengine-mariadb", "dbengine_mariadb", &["abi-v2"]),
        Flavour { kind: ConnectionKind::Mariadb, big_key: "bigint AUTO_INCREMENT PRIMARY KEY", small_key: "int AUTO_INCREMENT PRIMARY KEY" },
    );
}

#[test]
#[ignore = "needs TABLEX_TEST_PG_URI"]
fn postgres_user_types_outside_the_default_schema_converge() {
    let Some(uri) = uri("TABLEX_TEST_PG_URI") else { return };
    let ctx = Ctx::load(&dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]), &uri, &engine_driver_conformance::fixtures::PostgresFixture).expect("load the driver");
    let (source_guard, target_guard) = (ctx.scratch(false).expect("source scratch"), ctx.scratch(false).expect("target scratch"));
    let kind = ConnectionKind::Postgres;
    let (source, target) = (namespace_of(kind, &source_guard), namespace_of(kind, &target_guard));
    let (s, t) = (&source_guard, &target_guard);
    let mut conn = ctx.connect().expect("connect");
    exec(
        &mut conn,
        &[
            format!("CREATE TYPE {} AS ENUM ('calm', 'happy')", s.table("mood")),
            format!("CREATE TYPE {} AS ENUM ('calm', 'happy')", t.table("mood")),
            format!("CREATE TABLE {} (id integer PRIMARY KEY, feeling {} DEFAULT 'calm', note text)", s.table("people"), s.table("mood")),
            format!("CREATE TABLE {} (id integer PRIMARY KEY, note text)", t.table("people")),
            format!("CREATE TABLE {} (id integer PRIMARY KEY, feeling {})", s.table("fresh"), s.table("mood")),
        ],
    );
    let options = CompareOptions::default();
    let first = compare(&ctx, &Flavour { kind, big_key: "", small_key: "" }, &source, &target, &options);
    let status = |name: &str| first.2.objects.iter().find(|object| object.name == name).map(|object| object.status);
    assert_eq!((status("people"), status("fresh")), (Some(Status::Different), Some(Status::OnlySource)));
    script_and_converge(&mut conn, &first, kind, || compare(&ctx, &Flavour { kind, big_key: "", small_key: "" }, &source, &target, &options));
}

#[test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI and TABLEX_TEST_MARIADB_URI"]
fn mysql_compared_with_mariadb_converges_after_the_script() {
    let (Some(mysql_uri), Some(mariadb_uri)) = (uri("TABLEX_TEST_MYSQL_URI"), uri("TABLEX_TEST_MARIADB_URI")) else { return };
    let mysql = Ctx::load(&dylib("dbengine-mysql", "dbengine_mysql", &["abi-v2"]), &mysql_uri, &MysqlFixture::MYSQL).expect("load the MySQL driver");
    let mariadb = Ctx::load(&dylib("dbengine-mariadb", "dbengine_mariadb", &["abi-v2"]), &mariadb_uri, &MysqlFixture::MARIADB).expect("load the MariaDB driver");
    let (source_guard, target_guard) = (mysql.scratch(false).expect("source scratch"), mariadb.scratch(false).expect("target scratch"));
    let (source, target) = (namespace_of(ConnectionKind::Mysql, &source_guard), namespace_of(ConnectionKind::Mariadb, &target_guard));
    let (mut source_conn, mut target_conn) = (mysql.connect().expect("connect"), mariadb.connect().expect("connect"));
    exec(
        &mut source_conn,
        &[
            format!("CREATE TABLE {} (id bigint AUTO_INCREMENT PRIMARY KEY, name varchar(50) NOT NULL, created timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP, price decimal(10,2) DEFAULT 0, qty int DEFAULT 1, flag tinyint(1) DEFAULT 0)", source_guard.table("items")),
            format!("CREATE TABLE {} (id int PRIMARY KEY, label varchar(30))", source_guard.table("fresh")),
            format!("CREATE TABLE {} (id bigint AUTO_INCREMENT PRIMARY KEY, name varchar(20))", source_guard.table("same_shape")),
        ],
    );
    exec(
        &mut target_conn,
        &[
            format!("CREATE TABLE {} (id bigint AUTO_INCREMENT PRIMARY KEY, name varchar(20), price decimal(10,2) DEFAULT 0, qty int DEFAULT 1, flag tinyint(1) DEFAULT 0)", target_guard.table("items")),
            format!("CREATE TABLE {} (id bigint AUTO_INCREMENT PRIMARY KEY, name varchar(20))", target_guard.table("same_shape")),
        ],
    );
    let options = CompareOptions::default();
    let across = || compare_across((&mysql, ConnectionKind::Mysql, &source), (&mariadb, ConnectionKind::Mariadb, &target), &options);
    let first = across();
    let status = |name: &str| first.2.objects.iter().find(|object| object.name == name).map(|object| object.status);
    // `int(11)` of MariaDB against `int`, `current_timestamp()` against `CURRENT_TIMESTAMP`: not differences.
    assert_eq!((status("items"), status("fresh"), status("same_shape")), (Some(Status::Different), Some(Status::OnlySource), Some(Status::Identical)), "{:#?}", first.2.objects);
    script_and_converge(&mut target_conn, &first, ConnectionKind::Mariadb, across);
}
