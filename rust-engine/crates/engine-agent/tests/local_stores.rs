//! `query_history`, `list_snippets` and `get_snippet` through the tool layer against in-memory
//! stores: what the agent may read (connections with access `read`, the databases of a limited
//! one), what is scrubbed, the filters, and the limits.

use engine_agent::stores::{self, HistoryQuery, HistoryReader, HistoryRecord, SnippetReader, SnippetRecord};
use engine_agent::testing::{connection, FakeCatalog, FakeProvider};
use engine_agent::{AgentAccess, AgentError, ConnectionKind, ToolLayer, ToolOutcome};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct History {
    runs: Vec<HistoryRecord>,
    asked: Mutex<Vec<HistoryQuery>>,
}

impl HistoryReader for History {
    fn search(&self, query: &HistoryQuery) -> Result<Vec<HistoryRecord>, AgentError> {
        self.asked.lock().unwrap().push(query.clone());
        // What the real store does with the connections and the words, so that the tests see its effect.
        let words: Vec<String> = query.text.split_whitespace().map(str::to_lowercase).collect();
        let mut found: Vec<HistoryRecord> = self
            .runs
            .iter()
            .filter(|run| query.scopes.iter().any(|scope| scope.connection_id == run.connection_id && (scope.databases.is_empty() || scope.databases.contains(&run.database))))
            .filter(|run| words.iter().all(|word| run.statement.to_lowercase().contains(word)))
            .filter(|run| query.status.as_deref().is_none_or(|status| status == if run.unconfirmed { "unconfirmed" } else if run.failed { "failed" } else { "ok" }))
            .filter(|run| query.kind.as_ref().is_none_or(|kind| run.kind.as_ref() == Some(kind)))
            .filter(|run| query.since.is_none_or(|since| run.timestamp >= since) && query.until.is_none_or(|until| run.timestamp < until))
            .cloned()
            .collect();
        found.sort_by(|a, b| b.timestamp.total_cmp(&a.timestamp));
        found.truncate(query.limit);
        Ok(found)
    }
}

fn run(connection_id: &str, database: &str, statement: &str, timestamp: f64) -> HistoryRecord {
    HistoryRecord {
        connection_id: connection_id.into(),
        connection_name: Some(format!("name of {connection_id}")),
        database: database.into(),
        collection: String::new(),
        statement: statement.into(),
        timestamp,
        failed: false,
        unconfirmed: false,
        error: None,
        duration_ms: Some(12),
        result_count: 3,
        kind: Some("query".into()),
    }
}

struct Snippets(Vec<SnippetRecord>);

impl SnippetReader for Snippets {
    fn list(&self) -> Result<Vec<SnippetRecord>, AgentError> {
        Ok(self.0.clone())
    }
}

fn snippet(id: &str, name: &str, prefix: &str, body: &str) -> SnippetRecord {
    SnippetRecord { id: id.into(), name: name.into(), prefix: prefix.into(), body: body.into() }
}

fn layer_with(connections: Vec<engine_agent::ConnectionInfo>, history: Arc<History>) -> ToolLayer {
    let snippets = Snippets(vec![
        snippet("s1", "Select all", "sel", "SELECT * FROM ${1:table};$0"),
        snippet("s2", "Create user", "cu", "CREATE USER ${1:name} IDENTIFIED BY 'hunter2xyz';"),
        snippet("s3", "Another select", "sel", "SELECT 1"),
        snippet("s4", "Join", "join", "\n\nSELECT a.id FROM a JOIN b ON b.a = a.id"),
    ]);
    ToolLayer::new(FakeCatalog::new(connections), FakeProvider::new(), "test")
        .with_server_tools()
        .with_history(history)
        .with_snippets(Arc::new(snippets))
}

fn ok(outcome: ToolOutcome) -> Value {
    match outcome {
        ToolOutcome::Success(value) => value,
        ToolOutcome::Failure(error) => panic!("{error:?}"),
    }
}

fn code(outcome: &ToolOutcome) -> &str {
    outcome.code().unwrap_or("ok")
}

fn statements(found: &Value) -> Vec<String> {
    found["runs"].as_array().unwrap().iter().map(|run| run["statement"].as_str().unwrap().to_owned()).collect()
}

fn history() -> Arc<History> {
    Arc::new(History {
        runs: vec![
            run("A-READ", "shop", "SELECT * FROM orders", 1_796_740_205.0),
            run("A-READ", "shop", "ALTER USER bob PASSWORD 'hunter2xyz'", 1_796_740_100.0),
            run("A-READ", "shop", "SELECT url FROM t WHERE u = 'postgres://app:s3cretpw@db.internal/shop'", 1_796_740_000.0),
            run("b-schema", "shop", "SELECT * FROM schema_only_runs", 1_796_740_300.0),
            run("c-limited", "secret_db", "SELECT * FROM hidden", 1_796_740_400.0),
            run("c-limited", "open_db", "SELECT * FROM visible", 1_796_740_500.0),
            run("d-off", "shop", "SELECT * FROM never", 1_796_740_600.0),
            run("e-gone", "shop", "SELECT * FROM unlisted", 1_796_740_700.0),
        ],
        ..History::default()
    })
}

fn connections() -> Vec<engine_agent::ConnectionInfo> {
    let mut limited = connection("c-limited", ConnectionKind::PostgreSql, Some(AgentAccess::Read));
    limited.allowed_databases = Some(vec!["open_db".into()]);
    vec![
        // The store wrote this id in upper case; the catalog lists it in lower case.
        connection("a-read", ConnectionKind::PostgreSql, Some(AgentAccess::Read)),
        connection("b-schema", ConnectionKind::MySql, Some(AgentAccess::SchemaOnly)),
        limited,
        connection("d-off", ConnectionKind::Sqlite, Some(AgentAccess::Off)),
    ]
}

#[test]
fn without_a_connection_it_searches_the_connections_the_agent_may_read_and_only_the_databases_it_may_use() {
    let store = history();
    let layer = layer_with(connections(), store.clone());
    let found = ok(layer.call("query_history", json!({})));
    let shown = statements(&found);
    assert_eq!(shown.len(), 4, "schema_only, off and unknown connections and the database the user did not allow are not shown: {found}");
    assert_eq!((shown[0].as_str(), shown[1].as_str(), shown[2].as_str()), ("SELECT * FROM visible", "SELECT * FROM orders", "ALTER USER bob PASSWORD '***'"));
    assert!(shown[3].starts_with("SELECT url FROM t WHERE u = 'postgres://") && shown[3].contains("***") && shown[3].contains("@db.internal/shop"), "{}", shown[3]);
    let text = found.to_string();
    for hidden in ["schema_only_runs", "hidden", "never", "unlisted", "hunter2xyz", "s3cretpw"] {
        assert!(!text.contains(hidden), "{hidden} in {text}");
    }
    let run = &found["runs"][1];
    assert_eq!((run["connection_id"].as_str(), run["connection_name"].as_str(), run["status"].as_str()), (Some("a-read"), Some("conn-a-read"), Some("ok")));
    assert!(run["at"].as_str().unwrap().starts_with("2026-12-"), "{run}");
    // The store was asked for the connection under both spellings, and for the allowed databases of the limited one.
    let asked = store.asked.lock().unwrap();
    let scopes = &asked[0].scopes;
    assert!(scopes.iter().any(|scope| scope.connection_id == "A-READ" && scope.databases.is_empty()));
    assert!(scopes.iter().any(|scope| scope.connection_id == "a-read"));
    assert!(scopes.iter().any(|scope| scope.connection_id == "c-limited" && scope.databases == ["open_db"]));
    assert!(!scopes.iter().any(|scope| scope.connection_id.eq_ignore_ascii_case("b-schema") || scope.connection_id.eq_ignore_ascii_case("d-off")));
}

#[test]
fn one_connection_needs_read_and_a_limited_one_keeps_to_its_databases() {
    let layer = layer_with(connections(), history());
    assert_eq!(code(&layer.call("query_history", json!({"connection_id": "b-schema"}))), "agent.access_denied");
    assert_eq!(code(&layer.call("query_history", json!({"connection_id": "d-off"}))), "agent.access_denied");
    assert_eq!(code(&layer.call("query_history", json!({"connection_id": "nope"}))), "agent.invalid_arguments");
    let limited = ok(layer.call("query_history", json!({"connection_id": "c-limited"})));
    assert_eq!(statements(&limited), ["SELECT * FROM visible"]);
    assert_eq!(code(&layer.call("query_history", json!({"connection_id": "c-limited", "database": "secret_db"}))), "agent.access_denied");
    let named = ok(layer.call("query_history", json!({"connection_id": "a-read", "database": "shop", "text": "orders"})));
    assert_eq!(statements(&named), ["SELECT * FROM orders"]);
}

#[test]
fn a_run_with_no_answer_has_a_status_of_its_own() {
    let mut lost = run("a-read", "shop", "UPDATE orders SET total = 0 WHERE id = 1", 1_796_740_800.0);
    (lost.unconfirmed, lost.error) = (true, Some("the answer never came".into()));
    let store = Arc::new(History { runs: vec![lost, run("a-read", "shop", "SELECT 1", 1_796_740_000.0)], ..History::default() });
    let layer = layer_with(connections(), store);
    let found = ok(layer.call("query_history", json!({"connection_id": "a-read", "status": "unconfirmed"})));
    assert_eq!(statements(&found), ["UPDATE orders SET total = 0 WHERE id = 1"]);
    assert_eq!(found["runs"][0]["status"], "unconfirmed");
    for status in ["ok", "failed"] {
        let found = ok(layer.call("query_history", json!({"connection_id": "a-read", "status": status})));
        assert!(!statements(&found).iter().any(|statement| statement.starts_with("UPDATE")), "{status}: {found}");
    }
}

#[test]
fn the_filters_reach_the_store_and_a_bad_one_is_refused() {
    let store = history();
    let layer = layer_with(connections(), store.clone());
    let recent = ok(layer.call("query_history", json!({"connection_id": "a-read", "since": "2026-12-08T14:30:00Z", "until": "2026-12-09", "limit": 5})));
    assert_eq!(recent["count"], 1, "{recent}");
    let asked = store.asked.lock().unwrap().last().cloned().unwrap();
    assert_eq!((asked.since, asked.limit), (stores::parse_time("2026-12-08T14:30:00Z"), 6), "one more than asked for shows whether there are more");
    assert_eq!(ok(layer.call("query_history", json!({"connection_id": "a-read", "limit": 1})))["truncated"], true);
    assert_eq!(ok(layer.call("query_history", json!({"connection_id": "a-read", "status": "failed"})))["count"], 0);
    for bad in [json!({"since": "yesterday"}), json!({"until": "2026-13-01"}), json!({"limit": 0}), json!({"limit": 101}), json!({"status": "maybe"}), json!({"kind": "dance"})] {
        assert_eq!(code(&layer.call("query_history", bad.clone())), "agent.invalid_arguments", "{bad}");
    }
}

#[test]
fn no_readable_connection_is_an_empty_answer_that_says_why_and_no_store_is_unsupported() {
    let layer = layer_with(vec![connection("b", ConnectionKind::MySql, Some(AgentAccess::SchemaOnly))], history());
    let found = ok(layer.call("query_history", json!({})));
    assert_eq!(found["count"], 0);
    assert!(found["note"].as_str().unwrap().contains("`read`"), "{found}");
    let bare = ToolLayer::new(FakeCatalog::new(connections()), FakeProvider::new(), "test").with_server_tools();
    for (tool, args) in [("query_history", json!({})), ("list_snippets", json!({})), ("get_snippet", json!({"snippet": "sel"}))] {
        assert_eq!(code(&bare.call(tool, args)), "agent.unsupported", "{tool}");
    }
}

#[test]
fn every_kind_of_connection_has_a_history() {
    for kind in ConnectionKind::ALL {
        let store = History { runs: vec![run("K", "db", "a statement of this kind", 1_796_740_205.0)], ..History::default() };
        let layer = layer_with(vec![connection("k", kind, Some(AgentAccess::Read))], Arc::new(store));
        let found = ok(layer.call("query_history", json!({"connection_id": "k"})));
        assert_eq!(found["count"], 1, "{kind:?}: the history is the app's own, whatever engine a run was made on");
    }
}

#[test]
fn snippets_are_listed_by_name_filtered_and_read_by_id_or_prefix_with_secrets_hidden() {
    // No connection is needed: all of them may be off.
    let layer = layer_with(vec![connection("d-off", ConnectionKind::Sqlite, Some(AgentAccess::Off))], history());
    let listed = ok(layer.call("list_snippets", json!({})));
    let names: Vec<&str> = listed["snippets"].as_array().unwrap().iter().map(|snippet| snippet["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Another select", "Create user", "Join", "Select all"]);
    assert_eq!(listed["snippets"][2]["preview"], "SELECT a.id FROM a JOIN b ON b.a = a.id", "the first line that is not blank");
    assert_eq!(ok(layer.call("list_snippets", json!({"text": "SEL"})))["count"], 2);
    let one = ok(layer.call("list_snippets", json!({"limit": 1})));
    assert_eq!((one["count"].as_u64(), one["truncated"].as_bool()), (Some(1), Some(true)));
    assert_eq!(code(&layer.call("list_snippets", json!({"limit": 201}))), "agent.invalid_arguments");

    let by_id = ok(layer.call("get_snippet", json!({"snippet": "s1"})));
    assert_eq!((by_id["name"].as_str(), by_id["body"].as_str(), by_id["truncated"].as_bool()), (Some("Select all"), Some("SELECT * FROM ${1:table};$0"), Some(false)));
    assert_eq!(ok(layer.call("get_snippet", json!({"snippet": "cu"})))["id"], "s2", "a prefix that is one snippet's");
    let secret = ok(layer.call("get_snippet", json!({"snippet": "s2"})));
    assert!(!secret.to_string().contains("hunter2xyz") && secret["body"].as_str().unwrap().contains("'***'"), "{secret}");
    // Two snippets with one prefix: the id is asked for.
    let ambiguous = layer.call("get_snippet", json!({"snippet": "sel"}));
    assert_eq!(code(&ambiguous), "agent.invalid_arguments");
    let ToolOutcome::Failure(error) = ambiguous else { unreachable!() };
    assert!(error.message.contains("s1") && error.message.contains("s3"), "{}", error.message);
    assert_eq!(code(&layer.call("get_snippet", json!({"snippet": "ghost"}))), "describe.not_found");
    assert_eq!(code(&layer.call("get_snippet", json!({"snippet": " "}))), "agent.invalid_arguments");
}
