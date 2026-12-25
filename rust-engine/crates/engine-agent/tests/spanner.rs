//! What the tools do on a Spanner connection, against a fake session: the guards of the statements, what is not offered with
//! its reason, and what is said of a change nobody knows the fate of. `live_spanner` runs the same through the real driver.

use engine_agent::table::{ColumnDescription, TableDescription};
use engine_agent::testing::{connection, Behavior, FakeCatalog, FakeProvider, FakeSession, ScriptedApprover};
use engine_agent::{AgentAccess, AgentError, AppShow, ApprovalDecision, ApprovalLevel, ConnectionKind, ToolLayer, ToolOutcome};
use engine_driver_api::sql::{ConstraintKind, TableConstraint, TableProperties};
use engine_driver_kit::sql::SqlLexOptions;
use serde_json::{json, Value};
use std::sync::Arc;

const DATABASE: &str = "shop";

struct NoApp;

impl AppShow for NoApp {
    fn open_object(&self, _: &str, _: &str, _: Option<&str>, _: &str) -> Result<(), AgentError> {
        Ok(())
    }

    fn show_query(&self, _: &str, _: Option<&str>, _: &str, _: bool) -> Result<Option<String>, AgentError> {
        Ok(None)
    }
}

struct Rig {
    layer: ToolLayer,
    catalog: Arc<FakeCatalog>,
    session: Arc<FakeSession>,
    approver: Arc<ScriptedApprover>,
    /// The default schema of the dialect.
    schema: &'static str,
}

fn rig(access: AgentAccess, postgres: bool) -> Rig {
    let mut session = FakeSession::new(ConnectionKind::Spanner);
    let schema = if postgres { "public" } else { "" };
    session.info.lex = Some(if postgres { SqlLexOptions::postgres() } else { SqlLexOptions::googlesql() });
    session.info.supports_schemas = true;
    session.databases = vec![DATABASE.into()];
    session.schemas = vec![schema.into()];
    let session = session.arc();
    let mut info = connection("s", ConnectionKind::Spanner, Some(access));
    info.approval = ApprovalLevel::Dangerous;
    info.endpoint = Some(format!("project/instance/{DATABASE}"));
    let catalog = FakeCatalog::new(vec![info]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, true);
    let layer = ToolLayer::new(catalog.clone(), FakeProvider::new().with_session("s", session.clone()), "test")
        .with_server_tools()
        .with_transactions()
        .with_pinned_sessions()
        .with_app(Arc::new(NoApp))
        .with_approver(approver.clone());
    assert!(!layer.call("open_session", json!({"connection_id": "s"})).is_error());
    Rig { layer, catalog, session, approver, schema }
}

fn both(access: AgentAccess) -> [Rig; 2] {
    [rig(access, false), rig(access, true)]
}

impl Rig {
    fn call(&self, tool: &str, mut arguments: Value) -> ToolOutcome {
        arguments["connection_id"] = json!("s");
        self.layer.call(tool, arguments)
    }

    fn run(&self, statement: &str, extra: Value) -> ToolOutcome {
        let mut arguments = json!({"statement": statement});
        if let Some(extra) = extra.as_object() {
            arguments.as_object_mut().expect("an object").extend(extra.clone());
        }
        self.call("execute_query", arguments)
    }
}

fn refused(outcome: ToolOutcome, what: &str) -> (String, String) {
    match outcome {
        ToolOutcome::Failure(error) => (error.code, error.message),
        ToolOutcome::Success(value) => panic!("{what}: not refused: {value}"),
    }
}

fn done(outcome: ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Success(value) => value,
        ToolOutcome::Failure(error) => panic!("{error:?}"),
    }
}

#[test]
fn a_write_needs_read_write_and_a_dangerous_one_the_flag_and_the_question() {
    for read in both(AgentAccess::Read) {
        for statement in [
            "INSERT INTO t (a) VALUES (1)",
            "UPDATE t SET a=1 WHERE a=2",
            "DELETE FROM t WHERE true",
            "/* SELECT */ DROP TABLE t",
            "CREATE TABLE u (a INT64) PRIMARY KEY (a)",
            "EXPLAIN ANALYZE DELETE FROM t WHERE a=1",
        ] {
            let (code, message) = refused(read.run(statement, json!({"dangerous": true})), statement);
            assert!(matches!(code.as_str(), "agent.write_refused" | "agent.unsupported"), "{statement}: {code} {message}");
        }
        assert_eq!(read.session.run_count(), 0);
        assert!(!read.run("SELECT * FROM t WHERE a=1", json!({})).is_error());
        // A read is sent to the driver as one, which runs it in a read-only transaction.
        assert_eq!(*read.session.read_only_runs.lock().unwrap(), [true]);
    }

    for write in both(AgentAccess::ReadWrite) {
        let dangerous = ["DELETE FROM t WHERE true", "DELETE FROM t WHERE 1=1", "UPDATE t SET a=1 WHERE (true)", "DELETE FROM t WHERE NOT false", "DROP TABLE t", "ALTER TABLE t DROP COLUMN a"];
        for statement in dangerous {
            assert_eq!(refused(write.run(statement, json!({})), statement).0, "agent.dangerous_refused", "{statement}");
        }
        assert_eq!(write.session.run_count(), 0);
        assert!(!write.run("INSERT INTO t (a) VALUES (1)", json!({})).is_error());
        for statement in dangerous {
            assert!(!write.run(statement, json!({"dangerous": true})).is_error(), "{statement}");
        }
        let runs = write.session.runs.lock().unwrap().clone();
        assert_eq!(runs.len(), 1 + dangerous.len());
        assert!(!runs[0].1 && runs[1..].iter().all(|(_, confirmed)| *confirmed), "{runs:?}");
        assert!(write.session.read_only_runs.lock().unwrap().iter().all(|read_only| !read_only));
        assert_eq!(write.approver.asked.lock().unwrap().iter().filter(|(_, danger)| danger.is_some()).count(), dangerous.len());
    }
}

#[test]
fn what_spanner_does_not_have_says_why_and_nothing_runs() {
    for rig in both(AgentAccess::ReadWrite) {
        for (tool, arguments, word) in [
            ("begin_transaction", json!({}), "idle"),
            ("open_session", json!({"pinned": true}), "without pinned"),
            ("execute_batch", json!({"script": "INSERT INTO t (a) VALUES (1)", "use_transaction": true}), "without use_transaction"),
            ("list_routines", json!({"kind": "function"}), "information_schema.routines"),
            ("get_routine_source", json!({"kind": "trigger", "name": "x"}), "information_schema.routines"),
            ("object_dependencies", json!({"name": "t"}), "describe_table"),
            ("list_processes", json!({}), "OLDEST_ACTIVE_QUERIES"),
            ("kill_process", json!({"process_id": "1", "mode": "cancel"}), ""),
            ("server_stats", json!({}), "Cloud Monitoring"),
            ("get_ddl", json!({"name": "t", "kind": "function"}), "`sequence`"),
            ("execute_query", json!({"statement": "SELECT 1", "lock_timeout_secs": 1}), "PostgreSQL, MySQL and MariaDB"),
            ("explain_query", json!({"statement": "DELETE FROM t WHERE a = 1"}), "SELECT with the same WHERE"),
            ("execute_query", json!({"statement": "BEGIN"}), "transaction"),
            ("execute_query", json!({"statement": "SELECT 1", "next_token": "x"}), "DynamoDB"),
            ("execute_redis_command", json!({"command": "PING"}), ""),
            ("mongo_count", json!({"database": DATABASE, "collection": "t"}), "execute_query"),
            ("nats_read", json!({"kind": "info"}), ""),
        ] {
            let (code, message) = refused(rig.call(tool, arguments), tool);
            assert!(message.contains(word), "{tool}: {code} {message}");
            assert!(!code.starts_with("agent.internal"), "{tool}: {code} {message}");
        }
        assert_eq!(rig.session.run_count(), 0);
        assert!(rig.approver.asked.lock().unwrap().is_empty());
    }
}

#[test]
fn a_connection_is_one_database_and_it_can_be_marked_as_production() {
    for rig in both(AgentAccess::ReadWrite) {
        for (tool, arguments) in [
            ("execute_query", json!({"statement": "INSERT INTO t (a) VALUES (1)", "database": "dev"})),
            ("execute_batch", json!({"script": "INSERT INTO t (a) VALUES (1)", "database": "dev"})),
            ("list_tables", json!({"database": "dev"})),
            ("describe_table", json!({"table": "t", "database": "dev"})),
            ("search_schema", json!({"keyword": "x", "database": "dev"})),
            ("open_table", json!({"object": "t", "database": "dev"})),
        ] {
            let (code, message) = refused(rig.call(tool, arguments), tool);
            assert!(code == "agent.invalid_arguments" && message.contains(DATABASE), "{tool}: {code} {message}");
        }
        assert_eq!(rig.session.run_count(), 0);
        rig.catalog.update("s", |info| {
            info.production_databases = vec![DATABASE.to_uppercase()];
            info.approval = ApprovalLevel::Every;
        });
        let _ = rig.run("INSERT INTO t (a) VALUES (1)", json!({}));
        let _ = rig.call("execute_batch", json!({"script": "UPDATE t SET a=1 WHERE a=2"}));
        let asked = rig.approver.levels.lock().unwrap().clone();
        assert!(asked.len() == 2 && asked.iter().all(|change| change.production), "{asked:?}");
    }
}

#[test]
fn a_change_nobody_knows_the_fate_of_is_said_to_be_unknown_and_sent_once() {
    let unknown = || AgentError::driver("query.commit_unknown", "the change was sent to be committed and may or may not have been applied: no reply", false);
    for rig in both(AgentAccess::ReadWrite) {
        rig.session.set_behavior(Behavior::Fail(unknown()));
        let (code, message) = refused(rig.run("UPDATE t SET a=1 WHERE a=2", json!({})), "update");
        assert_eq!(code, "query.commit_unknown");
        assert!(message.contains("may or may not") && message.contains("Read the data"), "{message}");
        assert_eq!(rig.session.run_count(), 1);
        let result = done(rig.call("execute_batch", json!({"script": "UPDATE t SET a=1 WHERE a=2; UPDATE t SET a=1 WHERE a=3"})));
        assert_eq!(result["statements"][0]["error"]["code"], "query.commit_unknown", "{result}");
        assert_eq!((result["skipped"].as_u64(), result["changes"].as_u64()), (Some(1), Some(0)), "{result}");
        assert_eq!(rig.session.run_count(), 2);
    }
}

#[test]
fn a_timed_out_schema_change_may_still_be_running_and_a_timed_out_data_change_is_not_saved() {
    let rig = rig(AgentAccess::ReadWrite, false);
    rig.catalog.update("s", |info| info.statement_timeout_secs = Some(1));
    rig.session.set_behavior(Behavior::BlockUntilCancelled);
    let (code, message) = refused(rig.run("CREATE TABLE u (a INT64) PRIMARY KEY (a)", json!({})), "create");
    assert_eq!(code, "query.commit_unknown", "{message}");
    assert!(message.contains("may have been applied") && message.contains("get_ddl"), "{message}");
    let (code, message) = refused(rig.run("INSERT INTO t (a) VALUES (1)", json!({})), "insert");
    assert!(code == "agent.limit" && message.contains("statement timeout"), "{code} {message}");
}

#[test]
fn the_default_schema_needs_no_name_and_the_digest_names_the_dialect_and_what_is_interleaved() {
    for rig in both(AgentAccess::ReadWrite) {
        let column = ColumnDescription { name: "a".into(), data_type: "INT64".into(), nullable: false, primary_key: true, default: None, comment: None };
        rig.session.tables.lock().unwrap().push(TableDescription {
            name: "child".into(),
            database: Some(DATABASE.into()),
            schema: Some(rig.schema.into()),
            columns: vec![column],
            primary_key: vec!["a".into()],
            unique_columns: Vec::new(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            ddl: None,
            ddl_truncated: false,
        });
        rig.session.properties.lock().unwrap().insert(
            "child".into(),
            TableProperties {
                keys: Some(vec![TableConstraint { name: "INTERLEAVE".into(), kind: ConstraintKind::Other, columns: Vec::new(), definition: Some("INTERLEAVE IN PARENT parent ON DELETE CASCADE".into()) }]),
                ..TableProperties::default()
            },
        );
        let tables = done(rig.call("list_tables", json!({})));
        assert_eq!(tables["tables"][0]["name"], "child", "{tables}");
        assert!(!rig.call("describe_table", json!({"table": "child"})).is_error());
        let context = done(rig.call("get_schema_context", json!({})));
        let text = context["text"].as_str().unwrap_or_default();
        let dialect = if rig.schema.is_empty() { "Spanner, GoogleSQL" } else { "Spanner, PostgreSQL dialect" };
        assert!(text.contains(dialect) && text.contains("child INTERLEAVE IN PARENT parent ON DELETE CASCADE") && text.contains("billed"), "{text}");
        let namespaces = done(rig.call("list_namespaces", json!({"database": DATABASE})));
        assert_eq!(namespaces["namespaces"][0]["name"], rig.schema, "{namespaces}");
        assert_eq!(namespaces["namespaces"][0]["comment"].as_str().is_some(), rig.schema.is_empty(), "{namespaces}");
    }
}

#[test]
fn a_byte_order_mark_in_front_is_neither_judged_nor_sent() {
    for rig in both(AgentAccess::ReadWrite) {
        assert!(!rig.run("\u{feff}SELECT 1", json!({})).is_error());
        assert_eq!(refused(rig.run("\u{feff}DROP TABLE t", json!({})), "drop").0, "agent.dangerous_refused");
        assert!(!rig.run("\u{feff}DROP TABLE t", json!({"dangerous": true})).is_error());
        assert!(!rig.call("execute_batch", json!({"script": "\u{feff}INSERT INTO t (a) VALUES (1)"})).is_error());
        let _ = rig.call("explain_query", json!({"statement": "\u{feff}SELECT 2"}));
        assert!(!rig.call("execute_and_show", json!({"query": "\u{feff}SELECT 3"})).is_error());
        let sent: Vec<String> = rig.session.runs.lock().unwrap().iter().map(|(text, _)| text.clone()).collect();
        assert_eq!(sent, ["SELECT 1", "DROP TABLE t", "INSERT INTO t (a) VALUES (1)", "EXPLAIN SELECT 2"]);
        // Only the one in front is a file's mark.
        for statement in ["\u{feff}\u{feff}SELECT 1", "SELECT\u{feff} 1"] {
            let (code, message) = refused(rig.run(statement, json!({})), statement);
            assert!(code == "agent.unsupported" && message.contains("U+FEFF") && message.contains("remove it, or quote the name"), "{code} {message}");
        }
    }
}

#[test]
fn a_query_is_run_in_the_app_only_when_both_dialects_read_it_as_one_read() {
    let runs = |query: &str| ToolLayer::check_runs_as_read(ConnectionKind::Spanner, AgentAccess::ReadWrite, query);
    for query in ["SELECT * FROM t WHERE a = 'x'", "WITH a AS (SELECT 1) SELECT * FROM a", "EXPLAIN SELECT 1"] {
        assert!(runs(query).is_ok(), "{query}");
    }
    for query in [
        "DELETE FROM t WHERE true",
        "SELECT 'a\\'; DELETE FROM t; --'",
        "SELECT 1 # ; DROP TABLE t",
        "SELECT \"a\\\"; DROP TABLE t; --\"",
        "SELECT $$a'$$; DROP TABLE t; --'",
        "EXPLAIN DELETE FROM t WHERE a = 1",
        "EXPLAIN ANALYZE DELETE FROM t WHERE a = 1",
    ] {
        assert!(runs(query).is_err(), "{query}");
    }
}
