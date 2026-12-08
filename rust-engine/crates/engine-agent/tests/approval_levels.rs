//! "Ask before agent changes": what the tool layer hands the approver for each level, kind of change
//! and target, and what the audit line says of a change that ran without a question.

use engine_agent::testing::{connection, Behavior, FakeCatalog, FakeProvider, FakeSession};
use engine_agent::{
    read_entries, AgentAccess, ApprovalDecision, ApprovalLevel, AuditConfig, AuditLog, CancelToken, ChangeKind,
    ConnectionKind, ToolLayer, ToolOutcome, WriteApproval, WriteApprover,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const SQL: &str = "sql1";
const MONGO: &str = "mongo1";

/// The level, the kind of change, whether it asks, whether it counts as production, and the statement.
type Seen = (ApprovalLevel, ChangeKind, bool, bool, String);

/// Asks (answers yes) exactly where the request says the user's level asks, as the MCP server does,
/// and writes down what it saw.
#[derive(Default)]
struct Levelled {
    seen: Mutex<Vec<Seen>>,
}

impl WriteApprover for Levelled {
    fn approve(&self, request: &WriteApproval<'_>, _cancel: &CancelToken) -> ApprovalDecision {
        self.seen.lock().unwrap().push((
            request.approval,
            request.change,
            request.asks(),
            request.production,
            request.statement.to_owned(),
        ));
        if request.asks() {
            ApprovalDecision::Approve
        } else {
            ApprovalDecision::NotAsked
        }
    }

    fn allows_dangerous(&self, connection: &engine_agent::ConnectionInfo) -> bool {
        !connection.connection_type.production
    }
}

struct Rig {
    layer: ToolLayer,
    approver: Arc<Levelled>,
    sql: Arc<FakeSession>,
    mongo: Arc<FakeSession>,
    catalog: Arc<FakeCatalog>,
    audit: Arc<AuditLog>,
    path: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

fn rig(level: ApprovalLevel) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("audit.jsonl");
    let audit = Arc::new(AuditLog::open(&path, AuditConfig::default()).unwrap());
    // A server that lists no database: the connection's own (its endpoint) is the only way to tell.
    let mut sql = FakeSession::new(ConnectionKind::PostgreSql);
    sql.databases.clear();
    let sql = sql.arc();
    let mongo = FakeSession::new(ConnectionKind::MongoDb).arc();
    sql.set_behavior(Behavior::Affected(1));
    mongo.set_mongo(|_, _, _| Ok(json!({"n": 1, "nModified": 1, "ok": 1.0})));
    let provider = FakeProvider::new();
    provider.with_session(SQL, Arc::clone(&sql));
    provider.with_session(MONGO, Arc::clone(&mongo));
    let mut sql_info = connection(SQL, ConnectionKind::PostgreSql, Some(AgentAccess::ReadWrite));
    sql_info.approval = level;
    sql_info.endpoint = Some("db.internal:5432/app".into());
    let mut mongo_info = connection(MONGO, ConnectionKind::MongoDb, Some(AgentAccess::ReadWrite));
    mongo_info.approval = level;
    let catalog = FakeCatalog::new(vec![sql_info, mongo_info]);
    let approver = Arc::new(Levelled::default());
    let layer = ToolLayer::new(catalog.clone(), provider, "test")
        .with_audit(Arc::clone(&audit))
        .with_approver(approver.clone());
    Rig { layer, approver, sql, mongo, catalog, audit, path, _dir: dir }
}

impl Rig {
    fn run(&self, statement: &str, dangerous: bool) -> ToolOutcome {
        self.layer.call("open_session", json!({"connection_id": SQL}));
        self.layer.call(
            "execute_query",
            json!({"connection_id": SQL, "statement": statement, "dangerous": dangerous}),
        )
    }

    fn notes(&self) -> Vec<String> {
        self.audit.flush();
        let mut notes: Vec<String> = read_entries(&self.path, 1000)
            .unwrap()
            .entries
            .iter()
            .filter(|entry| entry.tool == "execute_query" && entry.outcome == "ok")
            .filter_map(|entry| entry.approval.clone())
            .collect();
        notes.reverse();
        notes
    }
}

const DATA: &str = "UPDATE t SET a = 1 WHERE id = 3";
const SCHEMA: &str = "CREATE TABLE made (a int)";
const DANGEROUS: &str = "DELETE FROM t";

#[test]
fn each_level_asks_about_the_kinds_it_names() {
    use ApprovalLevel::*;
    // (level, asks about data, schema, dangerous)
    let matrix = [
        (Every, [true, true, true]),
        (SchemaAndDangerous, [false, true, true]),
        (Dangerous, [false, false, true]),
        (Never, [false, false, false]),
    ];
    for (level, expected) in matrix {
        let rig = rig(level);
        for (statement, dangerous, want) in [(DATA, false, expected[0]), (SCHEMA, false, expected[1]), (DANGEROUS, true, expected[2])] {
            let outcome = rig.run(statement, dangerous);
            assert!(!outcome.is_error(), "{level:?} {statement}: {:?}", outcome.to_json());
            let seen = rig.approver.seen.lock().unwrap().last().cloned().unwrap();
            assert_eq!(seen.2, want, "{level:?} asks about {statement}");
            assert_eq!(seen.0, level);
        }
        let kinds: Vec<ChangeKind> = rig.approver.seen.lock().unwrap().iter().map(|seen| seen.1).collect();
        assert_eq!(kinds, [ChangeKind::Data, ChangeKind::Schema, ChangeKind::Data]);
        assert_eq!(rig.sql.run_count(), 3, "{level:?}: all three ran (the approver says yes)");
    }
}

#[test]
fn a_change_that_ran_unasked_is_audited_with_the_level() {
    let rig = rig(ApprovalLevel::Never);
    rig.run(DATA, false);
    rig.run(DANGEROUS, true);
    assert_eq!(rig.notes(), ["auto (never)", "auto (never)"]);
    let rig = self::rig(ApprovalLevel::Dangerous);
    rig.run(SCHEMA, false);
    rig.run(DANGEROUS, true);
    assert_eq!(rig.notes(), ["auto (dangerous)", "approved"]);
}

#[test]
fn never_does_not_bypass_access_or_the_dangerous_flag() {
    let rig = rig(ApprovalLevel::Never);
    // A dangerous statement still needs the model's flag.
    let outcome = rig.run(DANGEROUS, false);
    assert_eq!(outcome.code(), Some("agent.dangerous_refused"));
    assert_eq!(rig.sql.run_count(), 0);
    // And the access still has to be read_write.
    for access in [AgentAccess::Read, AgentAccess::SchemaOnly, AgentAccess::Off] {
        rig.catalog.update(SQL, |info| info.agent_access = Some(access));
        let outcome = rig.run(DATA, false);
        assert!(outcome.is_error(), "{access:?}");
        assert!(rig.approver.seen.lock().unwrap().is_empty(), "{access:?}: nothing reached the approver");
    }
    assert_eq!(rig.sql.run_count(), 0);
}

#[test]
fn a_production_connection_is_never_never() {
    let rig = rig(ApprovalLevel::Never);
    rig.catalog.update(SQL, |info| info.connection_type.production = true);
    // (The approver here, like the MCP one, does not run a dangerous change on a production connection.)
    let outcome = rig.run(DATA, false);
    assert!(!outcome.is_error(), "{:?}", outcome.to_json());
    let seen = rig.approver.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!((seen.0, seen.2, seen.3), (ApprovalLevel::Dangerous, false, true), "never is dangerous there");
}

#[test]
fn execute_batch_asks_once_by_the_kind_of_its_changes() {
    for (level, script, asks) in [
        (ApprovalLevel::Dangerous, "INSERT INTO t VALUES (1); CREATE TABLE made (a int)", false),
        (ApprovalLevel::SchemaAndDangerous, "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)", false),
        (ApprovalLevel::SchemaAndDangerous, "INSERT INTO t VALUES (1); CREATE TABLE made (a int)", true),
        (ApprovalLevel::Every, "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)", true),
        (ApprovalLevel::Never, "INSERT INTO t VALUES (1); CREATE TABLE made (a int)", false),
    ] {
        let rig = rig(level);
        rig.layer.call("open_session", json!({"connection_id": SQL}));
        let outcome = rig.layer.call("execute_batch", json!({"connection_id": SQL, "script": script}));
        assert!(!outcome.is_error(), "{level:?}: {:?}", outcome.to_json());
        let seen = rig.approver.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{level:?}: one question for the whole script");
        assert_eq!(seen[0].2, asks, "{level:?} {script}");
    }
}

#[test]
fn a_dangerous_statement_in_a_script_is_still_refused_at_never() {
    let rig = rig(ApprovalLevel::Never);
    rig.layer.call("open_session", json!({"connection_id": SQL}));
    let outcome = rig.layer.call("execute_batch", json!({"connection_id": SQL, "script": "DELETE FROM t"}));
    assert_eq!(outcome.code(), Some("agent.dangerous_refused"));
    assert_eq!(rig.sql.run_count(), 0);
}

fn production_of(rig: &Rig, statement: &str, database: Option<&str>) -> bool {
    rig.layer.call("open_session", json!({"connection_id": SQL}));
    let mut arguments = json!({"connection_id": SQL, "statement": statement});
    if let Some(database) = database {
        arguments["database"] = Value::String(database.into());
    }
    let before = rig.approver.seen.lock().unwrap().len();
    let outcome = rig.layer.call("execute_query", arguments);
    assert!(!outcome.is_error(), "{statement}: {:?}", outcome.to_json());
    let seen = rig.approver.seen.lock().unwrap();
    assert_eq!(seen.len(), before + 1, "{statement} reached the approver");
    seen.last().cloned().unwrap().3
}

#[test]
fn a_write_aimed_at_a_production_database_counts_as_production_a_read_does_not() {
    let rig = rig(ApprovalLevel::Dangerous);
    rig.catalog.update(SQL, |info| info.production_databases = vec!["shop".into()]);
    // The connection's own database is `app`.
    assert!(!production_of(&rig, DATA, None));
    // The call's database, a qualified name, `CREATE DATABASE` and the endpoint when it is listed.
    assert!(production_of(&rig, DATA, Some("shop")));
    assert!(production_of(&rig, "UPDATE shop.public.orders SET a = 1 WHERE id = 2", None));
    rig.catalog.update(SQL, |info| info.production_databases = vec!["app".into()]);
    assert!(production_of(&rig, DATA, None));
    // Reads are not writes: nothing reaches the approver.
    rig.sql.set_behavior(Behavior::Numbers { count: 1 });
    let before = rig.approver.seen.lock().unwrap().len();
    rig.layer.call("execute_query", json!({"connection_id": SQL, "statement": "SELECT * FROM shop.public.orders"}));
    assert_eq!(rig.approver.seen.lock().unwrap().len(), before);
}

#[test]
fn a_target_that_cannot_be_told_fails_closed_while_the_list_is_not_empty() {
    let rig = rig(ApprovalLevel::Dangerous);
    rig.catalog.update(SQL, |info| {
        info.endpoint = None;
        info.production_databases = vec!["shop".into()];
    });
    assert!(production_of(&rig, DATA, None), "no database anywhere");
    assert!(!production_of(&rig, DATA, Some("scratch")), "the call names one");
    rig.catalog.update(SQL, |info| info.production_databases.clear());
    assert!(!production_of(&rig, DATA, None), "no list, nothing is production");
}

#[test]
fn a_mongodb_aggregate_into_a_production_database_counts_as_production() {
    let rig = rig(ApprovalLevel::Dangerous);
    rig.catalog.update(MONGO, |info| info.production_databases = vec!["shop".into()]);
    rig.layer.call("open_session", json!({"connection_id": MONGO}));
    let run = |statement: &str, database: &str| {
        let outcome = rig.layer.call(
            "execute_query",
            json!({"connection_id": MONGO, "statement": statement, "database": database, "dangerous": true}),
        );
        assert!(!outcome.is_error(), "{statement}: {:?}", outcome.to_json());
        rig.approver.seen.lock().unwrap().last().cloned().unwrap()
    };
    let out = run(r#"db.orders.aggregate([{$match: {}}, {$out: {db: "shop", coll: "copy"}}])"#, "scratch");
    assert!(out.3, "$out into the listed database");
    let elsewhere = run(r#"db.orders.aggregate([{$out: {db: "other", coll: "copy"}}])"#, "scratch");
    assert!(!elsewhere.3);
    // A write command: data, and createIndex is a schema change.
    let index = run("db.orders.createIndex({a: 1})", "scratch");
    assert_eq!(index.1, ChangeKind::Schema);
    let insert = run("db.orders.insertOne({a: 1})", "scratch");
    assert_eq!(insert.1, ChangeKind::Data);
    let listed = run("db.orders.insertOne({a: 1})", "shop");
    assert!(listed.3);
    assert_eq!(rig.mongo.run_count(), 0, "a mongo write is not a SQL run");
}
