//! What the tools do on a BigQuery connection, against a fake session: the guards of the statements, the dry run in place of
//! a plan, what is not offered with its reason, and the projects a connection reads. `live_bigquery` runs the same through
//! the real driver.

use engine_agent::result::ResultColumn;
use engine_agent::table::{ColumnDescription, TableDescription};
use engine_agent::testing::{connection, Behavior, FakeCatalog, FakeProvider, FakeSession, ScriptedApprover};
use engine_agent::{AgentAccess, AgentError, ApprovalDecision, ApprovalLevel, ConnectionKind, ToolLayer, ToolOutcome};
use engine_driver_api::sql::{ConstraintKind, TableConstraint, TableProperties};
use serde_json::{json, Value};
use std::sync::Arc;

const PROJECT: &str = "my-project";

struct Rig {
    layer: ToolLayer,
    catalog: Arc<FakeCatalog>,
    session: Arc<FakeSession>,
    approver: Arc<ScriptedApprover>,
}

fn rig(access: AgentAccess) -> Rig {
    rig_of(access, &[PROJECT])
}

fn rig_of(access: AgentAccess, projects: &[&str]) -> Rig {
    let mut session = FakeSession::new(ConnectionKind::Bigquery);
    session.info.supports_schemas = true;
    session.databases = projects.iter().map(|project| (*project).to_owned()).collect();
    session.schemas = vec!["sales".into()];
    let session = session.arc();
    let mut info = connection("b", ConnectionKind::Bigquery, Some(access));
    info.approval = ApprovalLevel::Dangerous;
    info.endpoint = Some(PROJECT.into());
    let catalog = FakeCatalog::new(vec![info]);
    let approver = ScriptedApprover::new(ApprovalDecision::Approve, true);
    let layer = ToolLayer::new(catalog.clone(), FakeProvider::new().with_session("b", session.clone()), "test")
        .with_server_tools()
        .with_transactions()
        .with_pinned_sessions()
        .with_approver(approver.clone());
    assert!(!layer.call("open_session", json!({"connection_id": "b"})).is_error());
    Rig { layer, catalog, session, approver }
}

impl Rig {
    fn call(&self, tool: &str, mut arguments: Value) -> ToolOutcome {
        arguments["connection_id"] = json!("b");
        self.layer.call(tool, arguments)
    }

    fn run(&self, statement: &str) -> ToolOutcome {
        self.call("execute_query", json!({"statement": statement}))
    }

    fn asked(&self) -> usize {
        self.approver.asked.lock().unwrap().len()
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

/// The driver's answer to a dry run; any other run fails the test.
fn dry_run(bytes: &'static str, accuracy: &'static str) -> Behavior {
    Behavior::Script(Box::new(move |request, _| {
        assert!(request.limits.estimate, "{} was run", request.text);
        let columns = ["bytes", "accuracy", "statement_type"].map(|name| ResultColumn { name: name.into(), data_type: "STRING".into() });
        let mut rows = engine_agent::limits::RowCollector::new(columns.into(), 1, request.limits);
        let _ = rows.push_row([bytes.to_owned(), accuracy.to_owned(), "UPDATE".to_owned()]);
        Ok(rows.finish(false, None))
    }))
}

#[test]
fn a_statement_needs_the_access_and_the_flag_of_what_it_does() {
    let read = rig(AgentAccess::Read);
    for statement in ["INSERT sales.t (a) VALUES (1)", "DROP TABLE sales.t", "CALL sales.p()", "CREATE TABLE sales.u AS SELECT 1 AS a"] {
        let (code, _) = refused(read.call("execute_query", json!({"statement": statement, "dangerous": true})), statement);
        assert_eq!(code, "agent.write_refused", "{statement}");
    }
    assert_eq!(read.session.run_count(), 0);
    for statement in ["SELECT a FROM sales.t", "FROM sales.t |> WHERE a = 1"] {
        assert!(!read.run(statement).is_error(), "{statement}");
    }
    // The driver has BigQuery itself say that a read is a SELECT.
    assert_eq!(*read.session.read_only_runs.lock().unwrap(), [true, true]);

    let write = rig(AgentAccess::ReadWrite);
    for statement in ["CREATE OR REPLACE TABLE sales.t AS SELECT 1 AS a", "DELETE sales.t WHERE true", "CALL sales.p()"] {
        assert_eq!(refused(write.run(statement), statement).0, "agent.dangerous_refused", "{statement}");
    }
    for statement in ["DECLARE x INT64", "BEGIN DELETE sales.t WHERE true; END", "FROM sales.t |> INSERT INTO sales.u", "SELECT AI.GENERATE('x')"] {
        let (code, message) = refused(write.call("execute_query", json!({"statement": statement, "dangerous": true})), statement);
        assert!(matches!(code.as_str(), "agent.unsupported" | "agent.blocked_function"), "{statement}: {code} {message}");
    }
    let script = "INSERT sales.t (a) VALUES (1); BEGIN DELETE sales.t WHERE true; END";
    assert!(refused(write.call("execute_batch", json!({"script": script})), "script").1.contains("statement 2"));
    assert_eq!((write.session.run_count(), write.asked()), (0, 0));
    assert!(!write.run("INSERT sales.t (a) VALUES (1)").is_error());
}

#[test]
fn a_plan_is_a_dry_run_which_needs_no_right_to_change_and_asks_nobody() {
    let rig = rig(AgentAccess::Read);
    rig.session.set_behavior(dry_run("1288490189", "UPPER_BOUND"));
    for statement in ["SELECT * FROM sales.t", "UPDATE sales.t SET a = 1 WHERE b = 2", "DROP TABLE sales.t"] {
        let answer = done(rig.call("explain_query", json!({"statement": statement})));
        assert_eq!(answer["rows"][0][0], "1288490189", "{answer}");
        assert!(answer["notes"][0].as_str().is_some_and(|note| note.contains("at most 1.2 GB") && note.contains("nothing ran")), "{answer}");
        // What is sent is the statement itself.
        assert_eq!(rig.session.runs.lock().unwrap().last().unwrap().0, statement);
    }
    assert_eq!(rig.asked(), 0);
    let before = rig.session.run_count();
    for (statement, word) in [("DECLARE x INT64", "script"), ("SELECT 1; SELECT 2", "one statement"), ("EXPLAIN SELECT 1", "no EXPLAIN"), ("SELECT AI.GENERATE('x')", "AI.GENERATE")] {
        let (_, message) = refused(rig.call("explain_query", json!({"statement": statement})), statement);
        assert!(message.contains(word), "{statement}: {message}");
    }
    assert_eq!(rig.session.run_count(), before);
}

#[test]
fn what_bigquery_does_not_have_says_why_and_nothing_runs() {
    let rig = rig(AgentAccess::ReadWrite);
    for (tool, arguments, word) in [
        ("begin_transaction", json!({}), "inside one script"),
        ("open_session", json!({"pinned": true}), "without pinned"),
        ("execute_batch", json!({"script": "INSERT sales.t (a) VALUES (1)", "use_transaction": true}), "without use_transaction"),
        ("object_dependencies", json!({"name": "t"}), "describe_table"),
        ("list_processes", json!({}), "INFORMATION_SCHEMA.JOBS"),
        ("server_stats", json!({}), "Cloud Monitoring"),
        ("get_ddl", json!({"name": "t", "kind": "index"}), "`materialized_view`"),
        ("execute_query", json!({"statement": "SELECT 1", "lock_timeout_secs": 1}), "PostgreSQL, MySQL and MariaDB"),
        ("list_tables", json!({}), "`schema` is required"),
        ("list_tables", json!({"database": "other", "schema": "sales"}), "its project `my-project`"),
        ("execute_query", json!({"statement": "SELECT 1", "database": "other"}), "its project `my-project`"),
        ("explain_query", json!({"statement": "SELECT 1", "database": "other"}), "its project `my-project`"),
    ] {
        let (code, message) = refused(rig.call(tool, arguments), tool);
        assert!(message.contains(word), "{tool}: {code} {message}");
        assert!(!code.starts_with("agent.internal"), "{tool}: {code} {message}");
    }
    assert_eq!((rig.session.run_count(), rig.asked()), (0, 0));
}

#[test]
fn a_change_in_a_project_marked_as_production_is_told_from_the_others() {
    let rig = rig(AgentAccess::ReadWrite);
    rig.catalog.update("b", |info| {
        info.production_databases = vec!["big-prod".into()];
        info.approval = ApprovalLevel::Every;
    });
    for statement in ["INSERT sales.t (a) VALUES (1)", "INSERT big-prod.sales.t (a) VALUES (1)", "INSERT `big-prod.sales.t` (a) VALUES (1)"] {
        let _ = rig.run(statement);
    }
    let production: Vec<bool> = rig.approver.levels.lock().unwrap().iter().map(|change| change.production).collect();
    assert_eq!(production, [false, true, true]);
}

#[test]
fn a_change_nobody_knows_the_fate_of_is_said_to_be_unknown_and_sent_once() {
    let rig = rig(AgentAccess::ReadWrite);
    rig.session.set_behavior(Behavior::Fail(AgentError::driver("query.commit_unknown", "the job may or may not have run", false)));
    let (code, message) = refused(rig.run("UPDATE sales.t SET a = 1 WHERE a = 2"), "update");
    assert!(code == "query.commit_unknown" && message.contains("Read the data"), "{code} {message}");
    let result = done(rig.call("execute_batch", json!({"script": "UPDATE sales.t SET a = 1 WHERE a = 2; UPDATE sales.t SET a = 1 WHERE a = 3"})));
    assert_eq!((result["skipped"].as_u64(), result["changes"].as_u64()), (Some(1), Some(0)), "{result}");
    assert_eq!(rig.session.run_count(), 2);
}

#[test]
fn the_digest_says_how_a_table_is_partitioned_and_what_a_query_costs() {
    let rig = rig(AgentAccess::SchemaOnly);
    let column = ColumnDescription { name: "at".into(), data_type: "TIMESTAMP".into(), nullable: false, primary_key: false, default: None, comment: None };
    rig.session.tables.lock().unwrap().push(TableDescription {
        name: "events".into(),
        database: Some(PROJECT.into()),
        schema: Some("sales".into()),
        columns: vec![column],
        primary_key: Vec::new(),
        unique_columns: Vec::new(),
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        ddl: None,
        ddl_truncated: false,
    });
    let part = |name: &str, definition: &str| TableConstraint { name: name.into(), kind: ConstraintKind::Other, columns: Vec::new(), definition: Some(definition.into()) };
    let keys = Some(vec![part("PARTITION BY", "PARTITION BY TIMESTAMP_TRUNC(`at`, DAY)"), part("CLUSTER BY", "CLUSTER BY `user`")]);
    rig.session.properties.lock().unwrap().insert("events".into(), TableProperties { keys, ..TableProperties::default() });
    let context = done(rig.call("get_schema_context", json!({"schema": "sales"})));
    let text = context["text"].as_str().unwrap_or_default();
    assert!(text.contains("-- events PARTITION BY TIMESTAMP_TRUNC(`at`, DAY) CLUSTER BY `user`"), "{text}");
    assert!(text.contains("BigQuery, GoogleSQL") && text.contains("billed"), "{text}");
}

#[test]
fn a_query_is_run_in_the_app_only_when_it_is_one_read() {
    let runs = |query: &str| ToolLayer::check_runs_as_read(ConnectionKind::Bigquery, AgentAccess::ReadWrite, query);
    for query in ["SELECT 'a\\'; DROP TABLE t; --'", "FROM d.t |> WHERE a = 1", "SELECT 1 # ; DROP TABLE t"] {
        assert!(runs(query).is_ok(), "{query}: {:?}", runs(query));
    }
    for query in ["DELETE d.t WHERE true", "SELECT 1; DROP TABLE d.t", "FROM d.t |> CREATE TABLE d.u", "CALL d.p()", "DECLARE x INT64", "SELECT AI.GENERATE('x')"] {
        assert!(runs(query).is_err(), "{query}");
    }
}

#[test]
fn the_other_projects_of_a_connection_are_read_and_never_changed() {
    let rig = rig_of(AgentAccess::ReadWrite, &[PROJECT, "public-data"]);
    let run = |database: Option<&str>, statement: &str| rig.call("execute_query", json!({"database": database, "statement": statement, "dangerous": true}));
    assert!(!run(Some("public-data"), "SELECT a FROM sales.t").is_error());
    // The project meant when none is named is the connection's own, though it lists several.
    assert!(!rig.call("list_tables", json!({"schema": "sales"})).is_error());
    let sent = rig.session.run_count();
    for statement in ["DROP TABLE sales.t", "INSERT sales.t (a) VALUES (1)"] {
        let (code, message) = refused(run(Some("public-data"), statement), statement);
        assert_eq!(code, "agent.unsupported", "{message}");
        assert!(message.contains("only reads the project `public-data`") && message.contains("`my-project`"), "{message}");
    }
    let (_, message) = refused(rig.call("execute_batch", json!({"database": "public-data", "script": "SELECT 1; DROP TABLE sales.t"})), "a script");
    assert!(message.contains("only reads"), "{message}");
    let (_, message) = refused(run(Some("unlisted"), "SELECT 1"), "an unlisted project");
    assert!(message.contains("`my-project`") && message.contains("other projects"), "{message}");
    assert_eq!((rig.session.run_count(), rig.asked()), (sent, 0), "nothing ran and nobody was asked");
    assert!(!run(None, "INSERT sales.t (a) VALUES (1)").is_error());
}
