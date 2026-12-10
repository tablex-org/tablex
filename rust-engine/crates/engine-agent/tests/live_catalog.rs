//! `get_ddl`, `object_dependencies` and `generate_code` against real servers, through the real
//! drivers. Ignored by default and gated on the environment (the same `TABLEX_TEST_*_URI`
//! variables as `live_server.rs`; each test creates objects named `tx_live_cat_*` and drops them
//! afterwards, even when it fails):
//!
//! ```text
//! cargo nextest run -p engine-agent --test live_catalog --run-ignored only --test-threads 1
//! ```

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::ports::RunRequest;
use engine_agent::schema::{spec, validate};
use engine_agent::testing::{connection, FakeCatalog};
use engine_agent::{
    AgentAccess, CancelToken, ConnectionKind, Language, Limits, Session, SessionProvider, ToolLayer, ToolName,
    ToolOutcome,
};
use serde_json::{json, Value};
use std::sync::Arc;

const ID: &str = "live";

struct Live {
    layer: ToolLayer,
    raw: Arc<dyn Session>,
    kind: ConnectionKind,
    cleanup: Vec<String>,
}

impl Live {
    fn new(kind: ConnectionKind, package: &'static str, features: &'static str, uri: &str) -> Self {
        let provider = DriverProvider::new(load_driver(package, features), &[(ID, uri)]);
        let raw = provider.open(&connection(ID, kind, None)).expect("a session for the set-up");
        let catalog = FakeCatalog::new(vec![connection(ID, kind, Some(AgentAccess::Read))]);
        let layer = ToolLayer::new(catalog, provider, "live-test").with_server_tools();
        let opened = layer.call("open_session", json!({"connection_id": ID}));
        assert!(!opened.is_error(), "{opened:?}");
        Self { layer, raw, kind, cleanup: Vec::new() }
    }

    /// Runs `text` outside the policy (set-up and clean-up only).
    fn raw(&self, text: &str) -> Result<(), String> {
        let limits = Limits::default();
        self.raw
            .run(
                &RunRequest { language: Language::Sql, text, database: None, limits: &limits, row_limit: 10, confirmed: true, read_only: false },
                &CancelToken::new(),
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn setup(&self, statements: &[&str]) {
        for statement in statements {
            self.raw(statement).unwrap_or_else(|error| panic!("set-up `{statement}`: {error}"));
        }
    }

    fn call(&self, tool: &str, args: Value) -> ToolOutcome {
        let outcome = self.layer.call(tool, args);
        if let (ToolOutcome::Success(value), Some(tool)) = (&outcome, ToolName::parse(tool)) {
            validate(&spec(tool).output_schema, value)
                .unwrap_or_else(|error| panic!("{tool:?} output breaks its schema: {error}\n{value}"));
        }
        outcome
    }

    fn ok(&self, tool: &str, args: Value) -> Value {
        let shown = args.to_string();
        match self.call(tool, args) {
            ToolOutcome::Success(value) => value,
            ToolOutcome::Failure(error) => panic!("{tool} {shown} failed: {error:?}"),
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        for statement in &self.cleanup {
            let _ = self.raw(statement);
        }
    }
}

fn uri(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// One object the case expects `get_ddl` to print, and a word the text must hold (any case).
struct Expect {
    kind: &'static str,
    name: &'static str,
    table: Option<&'static str>,
    word: &'static str,
}

struct Case {
    kind: ConnectionKind,
    package: &'static str,
    features: &'static str,
    env: &'static str,
    /// `database` and `schema` of every call.
    namespace: Value,
    setup: Vec<&'static str>,
    cleanup: Vec<&'static str>,
    expect: Vec<Expect>,
    /// `(object, direction, kind, name)`: `object_dependencies` of `object` lists `name` so.
    deps: Vec<(&'static str, &'static str, &'static str, &'static str)>,
}

fn ddl_case(case: Case) {
    let Some(uri) = uri(case.env) else { return };
    let mut live = Live::new(case.kind, case.package, case.features, &uri);
    live.cleanup = case.cleanup.iter().map(|text| (*text).to_owned()).collect();
    // A clean slate if an earlier run died half way.
    for statement in &case.cleanup {
        let _ = live.raw(statement);
    }
    live.setup(&case.setup);
    for expect in &case.expect {
        let mut args = json!({"connection_id": ID, "name": expect.name, "kind": expect.kind});
        for (key, value) in case.namespace.as_object().into_iter().flatten() {
            args[key] = value.clone();
        }
        if let Some(table) = expect.table {
            args["table"] = json!(table);
        }
        match live.call("get_ddl", args) {
            ToolOutcome::Success(value) => {
                let ddl = value["ddl"].as_str().unwrap().to_owned();
                eprintln!("{:?} {} {}: {} bytes, note={}\n{}", live.kind, expect.kind, expect.name, ddl.len(), value["note"], ddl.lines().take(6).collect::<Vec<_>>().join("\n"));
                assert!(ddl.to_lowercase().contains(expect.word), "{:?} {} {}: no `{}` in {ddl}", live.kind, expect.kind, expect.name, expect.word);
                assert_eq!(value["truncated"], false);
            }
            ToolOutcome::Failure(error) => panic!("{:?} {} {}: {error:?}", live.kind, expect.kind, expect.name),
        }
    }
    // The first object is a table: written as a Rust struct and as a Go one.
    for language in ["rust", "go"] {
        let mut args = json!({"connection_id": ID, "table": case.expect[0].name, "language": language});
        for (key, value) in case.namespace.as_object().into_iter().flatten() {
            args[key] = value.clone();
        }
        let written = live.ok("generate_code", args);
        let code = written["code"].as_str().unwrap();
        eprintln!("{:?} generate_code {language}: {} columns\n{}", live.kind, written["columns"], code.lines().take(8).collect::<Vec<_>>().join("\n"));
        assert!(code.contains("struct"), "{:?} {language}: {code}", live.kind);
        assert_eq!(written["columns"], 2, "{:?}", live.kind);
    }
    for (object, direction, kind, name) in &case.deps {
        let mut args = json!({"connection_id": ID, "name": object});
        for (key, value) in case.namespace.as_object().into_iter().flatten() {
            args[key] = value.clone();
        }
        let found = live.ok("object_dependencies", args);
        let shown: Vec<String> = found["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| format!("{} {} {} {}", item["direction"].as_str().unwrap(), item["kind"].as_str().unwrap(), item["name"].as_str().unwrap(), item["grade"].as_str().unwrap()))
            .collect();
        eprintln!("{:?} dependencies of {object} ({}): {shown:?} notes={}", live.kind, found["object_kind"], found["notes"]);
        assert!(
            found["items"].as_array().unwrap().iter().any(|item| item["direction"] == *direction && item["kind"] == *kind && item["name"].as_str().unwrap().eq_ignore_ascii_case(name)),
            "{:?}: {object} has no {direction} {kind} {name}: {shown:?}",
            live.kind
        );
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_PG_URI"]
fn postgresql_ddl() {
    ddl_case(Case {
        kind: ConnectionKind::PostgreSql,
        package: "dbengine-postgres",
        features: "abi-v2",
        env: "TABLEX_TEST_PG_URI",
        namespace: json!({"database": "tablex", "schema": "public"}),
        setup: vec![
            "CREATE TABLE tx_live_cat_t (id integer PRIMARY KEY, note text NOT NULL)",
            "CREATE INDEX tx_live_cat_i ON tx_live_cat_t (note)",
            "CREATE VIEW tx_live_cat_v AS SELECT id FROM tx_live_cat_t",
            "CREATE SEQUENCE tx_live_cat_s",
            "CREATE FUNCTION tx_live_cat_f() RETURNS integer LANGUAGE sql AS 'SELECT 1'",
            "CREATE TABLE tx_live_cat_c (id integer PRIMARY KEY, t_id integer REFERENCES tx_live_cat_t(id))",
            "CREATE FUNCTION tx_live_cat_g() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM tx_live_cat_t'",
        ],
        cleanup: vec![
            "DROP FUNCTION IF EXISTS tx_live_cat_g()",
            "DROP TABLE IF EXISTS tx_live_cat_c",
            "DROP VIEW IF EXISTS tx_live_cat_v",
            "DROP FUNCTION IF EXISTS tx_live_cat_f()",
            "DROP SEQUENCE IF EXISTS tx_live_cat_s",
            "DROP TABLE IF EXISTS tx_live_cat_t",
        ],
        expect: vec![
            Expect { kind: "table", name: "tx_live_cat_t", table: None, word: "create table" },
            Expect { kind: "view", name: "tx_live_cat_v", table: None, word: "select" },
            Expect { kind: "index", name: "tx_live_cat_i", table: Some("tx_live_cat_t"), word: "create index" },
            Expect { kind: "sequence", name: "tx_live_cat_s", table: None, word: "sequence" },
            Expect { kind: "function", name: "tx_live_cat_f", table: None, word: "create or replace function" },
        ],
        deps: vec![
            ("tx_live_cat_t", "used_by", "view", "tx_live_cat_v"),
            ("tx_live_cat_t", "used_by", "foreign_key", "tx_live_cat_c"),
            ("tx_live_cat_t", "used_by", "routine", "tx_live_cat_g()"),
            ("tx_live_cat_c", "uses", "foreign_key", "tx_live_cat_t"),
            ("tx_live_cat_v", "uses", "table", "tx_live_cat_t"),
        ],
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI"]
fn mysql_ddl() {
    mysql_family(ConnectionKind::MySql, "dbengine-mysql", "TABLEX_TEST_MYSQL_URI");
}

#[test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI"]
fn mariadb_ddl() {
    mysql_family(ConnectionKind::MariaDb, "dbengine-mariadb", "TABLEX_TEST_MARIADB_URI");
}

fn mysql_family(kind: ConnectionKind, package: &'static str, env: &'static str) {
    ddl_case(Case {
        kind,
        package,
        features: "abi-v2",
        env,
        namespace: json!({"database": "tablex"}),
        setup: vec![
            "CREATE TABLE tx_live_cat_t (id int PRIMARY KEY, note varchar(40) NOT NULL)",
            "CREATE INDEX tx_live_cat_i ON tx_live_cat_t (note)",
            "CREATE VIEW tx_live_cat_v AS SELECT id FROM tx_live_cat_t",
            "CREATE FUNCTION tx_live_cat_f() RETURNS int DETERMINISTIC RETURN 1",
            "CREATE TRIGGER tx_live_cat_tr BEFORE INSERT ON tx_live_cat_t FOR EACH ROW SET NEW.note = UPPER(NEW.note)",
            "CREATE TABLE tx_live_cat_c (id int PRIMARY KEY, t_id int, FOREIGN KEY (t_id) REFERENCES tx_live_cat_t(id))",
        ],
        cleanup: vec![
            "DROP TABLE IF EXISTS tx_live_cat_c",
            "DROP TRIGGER IF EXISTS tx_live_cat_tr",
            "DROP VIEW IF EXISTS tx_live_cat_v",
            "DROP FUNCTION IF EXISTS tx_live_cat_f",
            "DROP TABLE IF EXISTS tx_live_cat_t",
        ],
        expect: vec![
            Expect { kind: "table", name: "tx_live_cat_t", table: None, word: "create table" },
            Expect { kind: "view", name: "tx_live_cat_v", table: None, word: "view" },
            Expect { kind: "index", name: "tx_live_cat_i", table: Some("tx_live_cat_t"), word: "index" },
            Expect { kind: "function", name: "tx_live_cat_f", table: None, word: "function" },
            Expect { kind: "trigger", name: "tx_live_cat_tr", table: Some("tx_live_cat_t"), word: "trigger" },
        ],
        deps: vec![
            ("tx_live_cat_t", "used_by", "view", "tx_live_cat_v"),
            ("tx_live_cat_t", "used_by", "trigger", "tx_live_cat_tr"),
            ("tx_live_cat_t", "used_by", "foreign_key", "tx_live_cat_c"),
            ("tx_live_cat_c", "uses", "foreign_key", "tx_live_cat_t"),
            ("tx_live_cat_v", "uses", "table", "tx_live_cat_t"),
        ],
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_CLICKHOUSE_URI"]
fn clickhouse_ddl() {
    ddl_case(Case {
        kind: ConnectionKind::ClickHouse,
        package: "dbengine-clickhouse",
        features: "",
        env: "TABLEX_TEST_CLICKHOUSE_URI",
        namespace: json!({"database": "tablex"}),
        setup: vec![
            "CREATE TABLE tx_live_cat_t (id UInt32, note String) ENGINE = MergeTree ORDER BY id",
            "CREATE VIEW tx_live_cat_v AS SELECT id FROM tx_live_cat_t",
        ],
        cleanup: vec!["DROP VIEW IF EXISTS tx_live_cat_v", "DROP TABLE IF EXISTS tx_live_cat_t"],
        expect: vec![
            Expect { kind: "table", name: "tx_live_cat_t", table: None, word: "mergetree" },
            Expect { kind: "view", name: "tx_live_cat_v", table: None, word: "view" },
        ],
        deps: vec![("tx_live_cat_t", "used_by", "view", "tx_live_cat_v"), ("tx_live_cat_v", "uses", "table", "tx_live_cat_t")],
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_MSSQL_URI"]
fn sql_server_ddl() {
    ddl_case(Case {
        kind: ConnectionKind::Mssql,
        package: "dbengine-mssql",
        features: "",
        env: "TABLEX_TEST_MSSQL_URI",
        namespace: json!({"database": "master", "schema": "dbo"}),
        setup: vec![
            "CREATE TABLE dbo.tx_live_cat_t (id int PRIMARY KEY, note nvarchar(40) NOT NULL)",
            "CREATE INDEX tx_live_cat_i ON dbo.tx_live_cat_t (note)",
            "CREATE VIEW dbo.tx_live_cat_v AS SELECT id FROM dbo.tx_live_cat_t",
            "CREATE FUNCTION dbo.tx_live_cat_f() RETURNS int AS BEGIN RETURN 1 END",
            "CREATE SEQUENCE dbo.tx_live_cat_s",
            "CREATE TABLE dbo.tx_live_cat_c (id int PRIMARY KEY, t_id int REFERENCES dbo.tx_live_cat_t(id))",
        ],
        cleanup: vec![
            "DROP TABLE IF EXISTS dbo.tx_live_cat_c",
            "DROP SEQUENCE IF EXISTS dbo.tx_live_cat_s",
            "DROP FUNCTION IF EXISTS dbo.tx_live_cat_f",
            "DROP VIEW IF EXISTS dbo.tx_live_cat_v",
            "DROP TABLE IF EXISTS dbo.tx_live_cat_t",
        ],
        expect: vec![
            Expect { kind: "table", name: "tx_live_cat_t", table: None, word: "create table" },
            Expect { kind: "view", name: "tx_live_cat_v", table: None, word: "view" },
            Expect { kind: "index", name: "tx_live_cat_i", table: Some("tx_live_cat_t"), word: "index" },
            Expect { kind: "function", name: "tx_live_cat_f", table: None, word: "function" },
            Expect { kind: "sequence", name: "tx_live_cat_s", table: None, word: "sequence" },
        ],
        deps: vec![
            ("tx_live_cat_t", "used_by", "view", "tx_live_cat_v"),
            ("tx_live_cat_t", "used_by", "foreign_key", "tx_live_cat_c"),
            ("tx_live_cat_v", "uses", "table", "tx_live_cat_t"),
        ],
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI"]
fn oracle_ddl() {
    ddl_case(Case {
        kind: ConnectionKind::Oracle,
        package: "dbengine-oracle",
        features: "",
        env: "TABLEX_TEST_ORACLE_URI",
        namespace: json!({"schema": "SYSTEM"}),
        setup: vec![
            "CREATE TABLE tx_live_cat_t (id number PRIMARY KEY, note varchar2(40) NOT NULL)",
            "CREATE INDEX tx_live_cat_i ON tx_live_cat_t (note)",
            "CREATE VIEW tx_live_cat_v AS SELECT id FROM tx_live_cat_t",
            "CREATE SEQUENCE tx_live_cat_s",
            "CREATE FUNCTION tx_live_cat_f RETURN number IS BEGIN RETURN 1; END;",
            "CREATE TABLE tx_live_cat_c (id number PRIMARY KEY, t_id number REFERENCES tx_live_cat_t(id))",
        ],
        cleanup: vec![
            "DROP TABLE tx_live_cat_c",
            "DROP FUNCTION tx_live_cat_f",
            "DROP SEQUENCE tx_live_cat_s",
            "DROP VIEW tx_live_cat_v",
            "DROP TABLE tx_live_cat_t",
        ],
        expect: vec![
            Expect { kind: "table", name: "TX_LIVE_CAT_T", table: None, word: "create table" },
            Expect { kind: "view", name: "TX_LIVE_CAT_V", table: None, word: "view" },
            Expect { kind: "index", name: "TX_LIVE_CAT_I", table: Some("TX_LIVE_CAT_T"), word: "index" },
            Expect { kind: "sequence", name: "TX_LIVE_CAT_S", table: None, word: "sequence" },
            Expect { kind: "function", name: "TX_LIVE_CAT_F", table: None, word: "function" },
        ],
        deps: vec![
            ("TX_LIVE_CAT_T", "used_by", "view", "TX_LIVE_CAT_V"),
            ("TX_LIVE_CAT_T", "used_by", "foreign_key", "TX_LIVE_CAT_C"),
            ("TX_LIVE_CAT_V", "uses", "table", "TX_LIVE_CAT_T"),
        ],
    });
}

/// Firebird: no schemas, so the namespace is empty. The routine goes in as one statement (the driver runs a block whole); the
/// dependencies come from `RDB$DEPENDENCIES` (a view and a procedure that read the table) and `RDB$TRIGGERS`.
#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
fn firebird_ddl() {
    ddl_case(Case {
        kind: ConnectionKind::Firebird,
        package: "dbengine-firebird",
        features: "",
        env: "TABLEX_TEST_FIREBIRD_URI",
        namespace: json!({}),
        setup: vec![
            "CREATE TABLE TX_LIVE_CAT_T (ID BIGINT NOT NULL PRIMARY KEY, NOTE VARCHAR(40) NOT NULL)",
            "CREATE INDEX TX_LIVE_CAT_I ON TX_LIVE_CAT_T (NOTE)",
            "CREATE VIEW TX_LIVE_CAT_V AS SELECT ID FROM TX_LIVE_CAT_T",
            "CREATE SEQUENCE TX_LIVE_CAT_S",
            "CREATE FUNCTION TX_LIVE_CAT_F RETURNS INTEGER AS BEGIN RETURN 1; END",
            "CREATE TABLE TX_LIVE_CAT_C (ID BIGINT NOT NULL PRIMARY KEY, T_ID BIGINT REFERENCES TX_LIVE_CAT_T (ID))",
            "CREATE PROCEDURE TX_LIVE_CAT_P RETURNS (N BIGINT) AS BEGIN SELECT COUNT(*) FROM TX_LIVE_CAT_T INTO :N; SUSPEND; END",
            "CREATE TRIGGER TX_LIVE_CAT_G FOR TX_LIVE_CAT_T ACTIVE BEFORE INSERT POSITION 0 AS BEGIN NEW.NOTE = UPPER(NEW.NOTE); END",
        ],
        cleanup: vec![
            "DROP TRIGGER TX_LIVE_CAT_G",
            "DROP PROCEDURE TX_LIVE_CAT_P",
            "DROP TABLE TX_LIVE_CAT_C",
            "DROP FUNCTION TX_LIVE_CAT_F",
            "DROP SEQUENCE TX_LIVE_CAT_S",
            "DROP VIEW TX_LIVE_CAT_V",
            "DROP TABLE TX_LIVE_CAT_T",
        ],
        expect: vec![
            Expect { kind: "table", name: "TX_LIVE_CAT_T", table: None, word: "create table" },
            Expect { kind: "view", name: "TX_LIVE_CAT_V", table: None, word: "select" },
            Expect { kind: "index", name: "TX_LIVE_CAT_I", table: Some("TX_LIVE_CAT_T"), word: "create index" },
            Expect { kind: "sequence", name: "TX_LIVE_CAT_S", table: None, word: "sequence" },
            Expect { kind: "function", name: "TX_LIVE_CAT_F", table: None, word: "function" },
            Expect { kind: "procedure", name: "TX_LIVE_CAT_P", table: None, word: "procedure" },
            Expect { kind: "trigger", name: "TX_LIVE_CAT_G", table: Some("TX_LIVE_CAT_T"), word: "trigger" },
        ],
        deps: vec![
            ("TX_LIVE_CAT_T", "used_by", "view", "TX_LIVE_CAT_V"),
            ("TX_LIVE_CAT_T", "used_by", "routine", "TX_LIVE_CAT_P"),
            ("TX_LIVE_CAT_T", "used_by", "trigger", "TX_LIVE_CAT_G"),
            ("TX_LIVE_CAT_T", "used_by", "foreign_key", "TX_LIVE_CAT_C"),
            ("TX_LIVE_CAT_V", "uses", "table", "TX_LIVE_CAT_T"),
        ],
    });
}

/// Db2: reads only. A catalog view of the server is read, nothing is created.
#[test]
#[ignore = "needs TABLEX_TEST_DB2_URI"]
fn db2_ddl_read_only() {
    let Some(uri) = uri("TABLEX_TEST_DB2_URI") else { return };
    let live = Live::new(ConnectionKind::Db2, "dbengine-db2", "", &uri);
    let found = live.call("get_ddl", json!({"connection_id": ID, "name": "TABLES", "kind": "view", "schema": "SYSCAT"}));
    match &found {
        ToolOutcome::Success(value) => eprintln!("Db2 view SYSCAT.TABLES: {} bytes", value["ddl"].as_str().unwrap().len()),
        ToolOutcome::Failure(error) => eprintln!("Db2 view SYSCAT.TABLES: {} {}", error.code, error.message),
    }
    // The dependency catalogs (`SYSCAT.TABDEP`, `ROUTINEDEP`, `TRIGGERS`) are read, nothing is changed.
    let deps = live.call("object_dependencies", json!({"connection_id": ID, "name": "TABLES", "schema": "SYSCAT"}));
    match &deps {
        ToolOutcome::Success(value) => eprintln!("Db2 dependencies of SYSCAT.TABLES: {} items, notes={}", value["count"], value["notes"]),
        ToolOutcome::Failure(error) => panic!("Db2 dependencies: {} {}", error.code, error.message),
    }
    let written = live.ok("generate_code", json!({"connection_id": ID, "table": "TABLES", "schema": "SYSCAT", "language": "kotlin"}));
    eprintln!("Db2 generate_code of SYSCAT.TABLES: {} columns", written["columns"]);
}

#[test]
#[ignore = "needs TABLEX_TEST_MONGO_URI"]
fn mongodb_ddl() {
    let Some(uri) = uri("TABLEX_TEST_MONGO_URI") else { return };
    let live = Live::new(ConnectionKind::MongoDb, "dbengine-mongo", "abi-v2", &uri);
    // With `TABLEX_TEST_MONGO_SHELL_SETUP` the database `tx_live_cat` was made with the shell (the
    // driver's write guard has no `create`): a collection `c` with a `$jsonSchema` validator and a
    // unique index `a_1`, and a view `v` on it:
    //   mongosh --eval 'db = db.getSiblingDB("tx_live_cat"); db.dropDatabase();
    //     db.createCollection("c", {validator: {$jsonSchema: {bsonType: "object", required: ["a"]}}});
    //     db.c.createIndex({a: 1}, {name: "a_1", unique: true}); db.createView("v", "c", [{$match: {a: 1}}])'
    let shell = std::env::var("TABLEX_TEST_MONGO_SHELL_SETUP").is_ok();
    let outcome = live.call("generate_code", json!({"connection_id": ID, "table": "c", "language": "rust", "database": "tx_live_cat"}));
    assert_eq!(outcome.code(), Some("agent.unsupported"), "{outcome:?}");
    let write = |command: Value| {
        live.raw.mongo_write("tx_live_cat", &command, std::time::Duration::from_secs(30), &CancelToken::new()).expect("a write for the set-up")
    };
    if !shell {
        write(json!({"insert": "c", "documents": [{"a": 1}]}));
        write(json!({"createIndexes": "c", "indexes": [{"key": {"a": 1}, "name": "a_1", "unique": true}]}));
    }
    let collection = live.ok("get_ddl", json!({"connection_id": ID, "name": "c", "database": "tx_live_cat"}));
    let parsed: Value = serde_json::from_str(collection["ddl"].as_str().unwrap()).unwrap();
    eprintln!("Mongo collection: {parsed}");
    assert!(parsed["indexes"].as_array().unwrap().iter().any(|index| index["name"] == "a_1" && index["unique"] == true));
    if shell {
        assert_eq!(parsed["validator"]["$jsonSchema"]["required"][0], "a");
        let view = live.ok("get_ddl", json!({"connection_id": ID, "name": "v", "database": "tx_live_cat"}));
        let parsed: Value = serde_json::from_str(view["ddl"].as_str().unwrap()).unwrap();
        eprintln!("Mongo view: {parsed}");
        assert_eq!((parsed["type"].as_str(), parsed["options"]["viewOn"].as_str()), (Some("view"), Some("c")));
        assert_eq!(parsed["indexes"], json!([]));
        // A view is found by its source, and a view reads its source.
        let used = live.ok("object_dependencies", json!({"connection_id": ID, "name": "c", "database": "tx_live_cat"}));
        eprintln!("Mongo dependencies of c: {}", used["items"]);
        assert!(used["items"].as_array().unwrap().iter().any(|item| item["direction"] == "used_by" && item["kind"] == "view" && item["name"] == "v" && item["grade"] == "certain"));
        let reads = live.ok("object_dependencies", json!({"connection_id": ID, "name": "v", "database": "tx_live_cat"}));
        eprintln!("Mongo dependencies of v: {}", reads["items"]);
        assert!(reads["items"].as_array().unwrap().iter().any(|item| item["direction"] == "uses" && item["name"] == "c"));
    } else {
        write(json!({"drop": "c"}));
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_URI"]
fn redis_has_no_ddl() {
    let Some(uri) = uri("TABLEX_TEST_REDIS_URI") else { return };
    let live = Live::new(ConnectionKind::Redis, "dbengine-redis", "abi-v2", &uri);
    let outcome = live.call("get_ddl", json!({"connection_id": ID, "name": "k"}));
    assert_eq!(outcome.code(), Some("agent.unsupported"), "{outcome:?}");
    let outcome = live.call("object_dependencies", json!({"connection_id": ID, "name": "k"}));
    assert_eq!(outcome.code(), Some("agent.unsupported"), "{outcome:?}");
    let outcome = live.call("generate_code", json!({"connection_id": ID, "table": "k", "language": "rust"}));
    assert_eq!(outcome.code(), Some("agent.unsupported"), "{outcome:?}");
}
