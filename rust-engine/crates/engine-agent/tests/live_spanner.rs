//! The agent tools on Spanner, through the tool layer and the real driver, against the Spanner emulator (never a real
//! project: the tests create and drop databases of their own, `agent-*`). Ignored by default:
//!
//! ```text
//! docker run -d --name tablex-spanner-emu -p 127.0.0.1:9010:9010 -p 127.0.0.1:9020:9020 gcr.io/cloud-spanner-emulator/emulator
//! # once: create instance `dev` of project `tablex-test`
//! cargo nextest run -p engine-agent --test live_spanner --run-ignored only
//! ```
//!
//! `TABLEX_SPANNER_ENDPOINT` says where it is (default `http://localhost:9020`).

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::testing::{connection, FakeCatalog, ScriptedApprover};
use engine_agent::{AgentAccess, ApprovalDecision, ApprovalLevel, CancelToken, ConnectionKind, Limits, ToolLayer, ToolOutcome};
use serde_json::{json, Value};
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::Arc;

const ID: &str = "live";
const INSTANCE: &str = "projects/tablex-test/instances/dev";

fn endpoint() -> String {
    std::env::var("TABLEX_SPANNER_ENDPOINT").unwrap_or_else(|_| "http://localhost:9020".into())
}

/// The REST API itself, past the driver, to make and drop a test's database (with `curl`).
fn api(method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
    let mut command = Command::new("curl");
    command.args(["--silent", "--show-error", "--fail-with-body", "--max-time", "60", "-X", method]);
    command.args(["-H", "content-type: application/json"]);
    if body.is_some() {
        command.args(["--data-binary", "@-"]);
    }
    command.arg(format!("{}/v1/{path}", endpoint())).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let sent = body.map(|body| body.to_string()).unwrap_or_default();
    child.stdin.take().expect("piped").write_all(sent.as_bytes()).map_err(|error| error.to_string())?;
    let output = child.wait_with_output().map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        return Err(format!("{text}{}", String::from_utf8_lossy(&output.stderr)));
    }
    Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// A database of one test, dropped when it goes.
struct Database(String);

impl Database {
    fn new(tag: &str, postgres: bool) -> Self {
        let name = format!("agent-{tag}-{}", std::process::id());
        let body = if postgres {
            json!({"createStatement": format!("CREATE DATABASE \"{name}\""), "databaseDialect": "POSTGRESQL"})
        } else {
            json!({"createStatement": format!("CREATE DATABASE `{name}`")})
        };
        api("POST", &format!("{INSTANCE}/databases"), Some(body)).unwrap_or_else(|error| panic!("create {name}: {error}"));
        Self(name)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = api("DELETE", &format!("{INSTANCE}/databases/{}", self.0), None);
    }
}

struct Rig {
    layer: ToolLayer,
    approver: Arc<ScriptedApprover>,
}

fn rig(database: &Database, access: AgentAccess, production: bool, limits: Limits) -> Rig {
    let uri = format!("spanner://tablex-test/dev/{}?endpoint={}", database.0, endpoint());
    let provider = DriverProvider::new(load_driver("dbengine-spanner", ""), &[(ID, &uri)]);
    let mut info = connection(ID, ConnectionKind::Spanner, Some(access));
    info.approval = ApprovalLevel::Dangerous;
    info.endpoint = Some(format!("tablex-test/dev/{}", database.0));
    if production {
        info.approval = ApprovalLevel::Every;
        info.production_databases = vec![database.0.clone()];
    }
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, true);
    let layer = ToolLayer::new(FakeCatalog::new(vec![info]), provider, "live-test")
        .with_server_tools()
        .with_transactions()
        .with_limits(limits)
        .with_approver(approver.clone());
    let opened = layer.call("open_session", json!({"connection_id": ID}));
    assert!(!opened.is_error(), "{opened:?}");
    Rig { layer, approver }
}

impl Rig {
    fn call(&self, tool: &str, mut arguments: Value) -> ToolOutcome {
        arguments["connection_id"] = json!(ID);
        self.layer.call(tool, arguments)
    }

    fn ok(&self, tool: &str, arguments: Value) -> Value {
        match self.call(tool, arguments.clone()) {
            ToolOutcome::Success(value) => value,
            ToolOutcome::Failure(error) => panic!("{tool} {arguments}: {} {}", error.code, error.message),
        }
    }

    fn refused(&self, tool: &str, arguments: Value) -> (String, String) {
        match self.call(tool, arguments.clone()) {
            ToolOutcome::Success(value) => panic!("{tool} {arguments}: not refused: {value}"),
            ToolOutcome::Failure(error) => (error.code, error.message),
        }
    }

    fn query(&self, statement: &str, extra: Value) -> Value {
        let mut arguments = json!({"statement": statement});
        if let Some(extra) = extra.as_object() {
            arguments.as_object_mut().expect("an object").extend(extra.clone());
        }
        self.ok("execute_query", arguments)
    }

    fn count(&self, table: &str) -> String {
        self.query(&format!("SELECT COUNT(*) AS n FROM {table}"), json!({}))["rows"][0][0].as_str().expect("a count").to_owned()
    }
}

struct Dialect {
    postgres: bool,
    schema: &'static str,
    ddl: &'static [&'static str],
    /// Two singers, the first one's name with a quote as the dialect writes it.
    insert: &'static str,
    /// A string that holds a `;` in a form only this dialect has.
    quoted: &'static str,
    returning: &'static str,
    sequence: &'static str,
}

const GOOGLE: Dialect = Dialect {
    postgres: false,
    schema: "",
    ddl: &[
        "CREATE TABLE singers (id INT64 NOT NULL, name STRING(50), tags ARRAY<STRING(10)>) PRIMARY KEY (id)",
        "CREATE TABLE albums (id INT64 NOT NULL, album INT64 NOT NULL, title STRING(MAX)) PRIMARY KEY (id, album), INTERLEAVE IN PARENT singers ON DELETE CASCADE",
        "CREATE INDEX singers_by_name ON singers (name)",
        "CREATE VIEW names SQL SECURITY INVOKER AS SELECT s.name FROM singers s",
    ],
    insert: "INSERT INTO singers (id, name) VALUES (1, 'O\\'Hara'), (2, NULL)",
    quoted: "SELECT '''a; DROP TABLE singers''' AS x # ; DROP TABLE singers",
    returning: "THEN RETURN id",
    sequence: "CREATE SEQUENCE seq OPTIONS (sequence_kind = 'bit_reversed_positive')",
};

const POSTGRES: Dialect = Dialect {
    postgres: true,
    schema: "public",
    ddl: &[
        "CREATE TABLE singers (id bigint NOT NULL PRIMARY KEY, name varchar(50), tags varchar[])",
        "CREATE TABLE albums (id bigint NOT NULL, album bigint NOT NULL, title text, PRIMARY KEY (id, album)) INTERLEAVE IN PARENT singers ON DELETE CASCADE",
        "CREATE INDEX singers_by_name ON singers (name)",
        "CREATE VIEW names SQL SECURITY INVOKER AS SELECT s.name FROM singers s",
    ],
    insert: "INSERT INTO singers (id, name) VALUES (1, 'O''Hara'), (2, NULL)",
    quoted: "SELECT $$a; DROP TABLE singers$$ AS x -- ; DROP TABLE singers",
    returning: "RETURNING id",
    sequence: "CREATE SEQUENCE seq BIT_REVERSED_POSITIVE",
};

/// Schema, data, every tool that reads them, the guards of a change, a script, the plan, the limits and a timeout.
fn everything(dialect: &Dialect, database: &Database) {
    let rig = rig(database, AgentAccess::ReadWrite, false, Limits::default());
    for statement in dialect.ddl {
        rig.query(statement, json!({"timeout_secs": 120}));
    }
    // A plain schema change and data change are not asked about at the level `dangerous`.
    rig.query(dialect.insert, json!({}));
    if !dialect.postgres {
        rig.query("UPDATE singers SET tags = ['a', 'b'], name = 'back\\\\slash \\' quote' WHERE id = 2", json!({}));
    }
    let returned = rig.query(&format!("INSERT INTO albums (id, album, title) VALUES (1, 1, 'first') {}", dialect.returning), json!({}));
    assert_eq!(returned["rows"][0][0], "1", "{returned}");

    let databases = rig.ok("list_namespaces", json!({}));
    assert_eq!(databases["namespaces"][0]["name"], database.0, "{databases}");
    let schemas = rig.ok("list_namespaces", json!({"database": database.0}));
    assert_eq!(schemas["namespaces"][0]["name"], dialect.schema, "{schemas}");
    let tables = rig.ok("list_tables", json!({}));
    let names: Vec<&str> = tables["tables"].as_array().expect("tables").iter().filter_map(|table| table["name"].as_str()).collect();
    assert_eq!(names, ["albums", "names", "singers"], "{tables}");

    let described = rig.ok("describe_table", json!({"table": "albums"}));
    assert_eq!(described["primary_key"], json!(["id", "album"]), "{described}");
    assert!(described["ddl"].as_str().is_some_and(|ddl| ddl.contains("INTERLEAVE IN PARENT")), "{described}");
    let ddl = rig.ok("get_ddl", json!({"name": "singers"}));
    assert!(ddl["ddl"].as_str().is_some_and(|text| text.contains("CREATE TABLE")), "{ddl}");
    let view = rig.ok("get_ddl", json!({"name": "names", "kind": "view"}));
    assert!(view["ddl"].as_str().is_some_and(|text| text.contains("VIEW")), "{view}");
    let index = rig.ok("get_ddl", json!({"name": "singers_by_name", "kind": "index", "table": "singers"}));
    assert!(index["ddl"].as_str().is_some_and(|text| text.contains("INDEX")), "{index}");

    rig.query(dialect.sequence, json!({"timeout_secs": 120}));
    let sequence = rig.ok("get_ddl", json!({"name": "seq", "kind": "sequence"}));
    assert!(sequence["ddl"].as_str().is_some_and(|text| text.contains("CREATE SEQUENCE")), "{sequence}");
    let found = rig.ok("search_schema", json!({"keyword": "title"}));
    assert_eq!((found["total_matches"].as_u64(), found["matches"][0]["table"].as_str()), (Some(1), Some("albums")), "{found}");
    assert!(found["notes"].as_array().is_none_or(|notes| notes.is_empty()), "the one catalog read answered: {found}");
    let context = rig.ok("get_schema_context", json!({}));
    let text = context["text"].as_str().expect("a digest");
    assert!(text.contains(if dialect.postgres { "PostgreSQL dialect" } else { "GoogleSQL" }) && text.contains("albums INTERLEAVE IN PARENT singers ON DELETE CASCADE"), "{text}");
    let code = rig.ok("generate_code", json!({"table": "singers", "language": "rust"}));
    assert!(code["code"].as_str().is_some_and(|text| text.contains("Vec<String>") && text.contains("i64")), "{code}");

    let read = rig.query("SELECT id, name, tags FROM singers ORDER BY id", json!({}));
    assert_eq!((read["row_count"].as_u64(), read["read_only_enforced"].as_bool()), (Some(2), Some(true)), "{read}");
    assert_eq!(read["rows"][0][1], "O'Hara", "{read}");
    if !dialect.postgres {
        assert_eq!(read["rows"][1][1], "back\\slash ' quote", "{read}");
    }
    let hidden = rig.query(dialect.quoted, json!({}));
    assert_eq!(hidden["rows"][0][0], "a; DROP TABLE singers", "{hidden}");

    // A whole table is changed only when flagged, and the user is asked.
    for statement in ["DELETE FROM albums WHERE true", "UPDATE singers SET name = 'x' WHERE 1=1", "DROP VIEW names"] {
        assert_eq!(rig.refused("execute_query", json!({"statement": statement})).0, "agent.dangerous_refused", "{statement}");
    }
    assert_eq!(rig.count("albums"), "1");
    let deleted = rig.query("DELETE FROM albums WHERE true", json!({"dangerous": true}));
    assert_eq!(deleted["affected_rows"].as_u64(), Some(1), "{deleted}");
    assert_eq!(rig.count("albums"), "0");
    rig.query("DROP VIEW names", json!({"dangerous": true, "timeout_secs": 120}));
    assert_eq!(rig.approver.asked.lock().unwrap().iter().filter(|(_, danger)| danger.is_some()).count(), 2);

    let script = rig.ok("execute_batch", json!({"script": "INSERT INTO singers (id) VALUES (3); INSERT INTO singers (id) VALUES (4); SELECT COUNT(*) FROM singers"}));
    assert_eq!((script["ok"].as_bool(), script["changes"].as_u64()), (Some(true), Some(2)), "{script}");
    assert_eq!(script["statements"][2]["result"]["rows"][0][0], "4", "{script}");
    // A script with a statement that fails says what was applied: there is no transaction.
    let failed = rig.ok("execute_batch", json!({"script": "INSERT INTO singers (id) VALUES (5); INSERT INTO singers (id) VALUES (5)"}));
    assert_eq!((failed["ok"].as_bool(), failed["changes"].as_u64()), (Some(false), Some(1)), "{failed}");
    assert_eq!(rig.count("singers"), "5");

    let (code, message) = rig.refused("explain_query", json!({"statement": "SELECT * FROM singers"}));
    assert!(message.contains("no query plan"), "{code} {message}");

    let limited = rig.query("SELECT id FROM singers ORDER BY id", json!({"row_limit": 2}));
    assert_eq!((limited["row_count"].as_u64(), limited["truncated"].as_bool()), (Some(2), Some(true)), "{limited}");

    // Enough rows for a join that takes longer than a second.
    let rows: Vec<String> = (100..600).map(|id| format!("({id})")).collect();
    rig.query(&format!("INSERT INTO singers (id) VALUES {}", rows.join(", ")), json!({}));
    let slow = "SELECT COUNT(*) FROM singers a, singers b, singers c WHERE a.id + b.id + c.id = 7";
    let (code, message) = rig.refused("execute_query", json!({"statement": slow, "timeout_secs": 1}));
    assert!(code == "agent.limit" && message.contains("1 s statement timeout"), "{code} {message}");

    // A cancel ends the wait, and the session goes on working.
    let cancel = CancelToken::new();
    let later = cancel.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        later.cancel();
    });
    let started = std::time::Instant::now();
    let cancelled = rig.layer.call_cancellable("execute_query", json!({"connection_id": ID, "statement": slow}), &cancel);
    canceller.join().expect("the canceller");
    assert_eq!(cancelled.code(), Some("agent.cancelled"), "{cancelled:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!(rig.count("singers"), "505");
}

fn guards(dialect: &Dialect, database: &Database) {
    let writer = rig(database, AgentAccess::ReadWrite, false, Limits::default());
    writer.query(dialect.ddl[0], json!({"timeout_secs": 120}));
    writer.query("INSERT INTO singers (id) VALUES (1)", json!({}));

    let reader = rig(database, AgentAccess::Read, false, Limits::default());
    for statement in ["INSERT INTO singers (id) VALUES (2)", "DELETE FROM singers WHERE id = 1", "DROP TABLE singers", "EXPLAIN ANALYZE DELETE FROM singers WHERE id = 1"] {
        let (code, message) = reader.refused("execute_query", json!({"statement": statement, "dangerous": true}));
        assert!(matches!(code.as_str(), "agent.write_refused" | "agent.unsupported"), "{statement}: {code} {message}");
    }
    assert_eq!(reader.count("singers"), "1");
    assert!(reader.approver.asked.lock().unwrap().is_empty());

    // The user marked this database as production: the approver is told so.
    let marked = rig(database, AgentAccess::ReadWrite, true, Limits::default());
    marked.query("INSERT INTO singers (id) VALUES (2)", json!({}));
    let asked = marked.approver.levels.lock().unwrap().clone();
    assert!(asked.len() == 1 && asked[0].production, "{asked:?}");

    let small = rig(database, AgentAccess::Read, false, Limits { max_result_bytes: 8, ..Limits::default() });
    let cut = small.query("SELECT 'a long enough text' AS t UNION ALL SELECT 'and another one'", json!({}));
    assert_eq!(cut["truncated"].as_bool(), Some(true), "{cut}");
}

#[test]
#[ignore = "needs the Spanner emulator (see the top of the file)"]
fn an_agent_works_on_a_googlesql_database() {
    everything(&GOOGLE, &Database::new("g", GOOGLE.postgres));
}

#[test]
#[ignore = "needs the Spanner emulator (see the top of the file)"]
fn an_agent_works_on_a_postgresql_dialect_database() {
    everything(&POSTGRES, &Database::new("p", POSTGRES.postgres));
}

#[test]
#[ignore = "needs the Spanner emulator (see the top of the file)"]
fn read_access_and_production_hold_in_both_dialects() {
    guards(&GOOGLE, &Database::new("gg", GOOGLE.postgres));
    guards(&POSTGRES, &Database::new("pg", POSTGRES.postgres));
}
