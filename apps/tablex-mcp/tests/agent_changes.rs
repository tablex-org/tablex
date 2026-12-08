//! "Ask before agent changes" end to end: the real server and tool layer over the real SQLite driver,
//! with the app's settings file saying the level (the connection's own, its type's, the global one).
//! A level is resolved for each call from the file, so a change applies without a restart.

mod support;

use serde_json::{json, Value};
use support::*;
use tablex_mcp::approver::{refusal, REASON_PRODUCTION};

const INSERT: &str = "INSERT INTO items(label) VALUES ('written')";
const CREATE: &str = "CREATE TABLE made (a int)";
const DROP: &str = "DROP TABLE items";
const COUNT: &str = "SELECT count(*) AS n FROM items WHERE label = 'written'";

fn settings(ai: Value, types: Value) -> String {
    json!({"schema_version": 7, "ai": ai, "connection_types": types}).to_string()
}

fn error_message(result: &rmcp::model::CallToolResult) -> String {
    let body: Value = serde_json::from_str(&text(result)).expect("the error is JSON");
    body["error"]["message"].as_str().expect("a message").to_owned()
}

async fn on(settings: &str, connection_type: &str, extra: Value) -> (Harness<Asker>, Conn) {
    let fixture = Fixture::new();
    fixture.write_settings_exact(settings);
    let conn = fixture.connection_with(Some("read_write"), connection_type, extra);
    // A client that can ask, and says yes: what it is asked is what the level asks.
    let harness = Harness::start_with(fixture, Asker::answering(true, Ok(accepted(true)))).await;
    let opened = harness.call("open_session", json!({"connection_id": conn.id})).await;
    assert_eq!(code(&opened), "ok", "{}", text(&opened));
    (harness, conn)
}

fn approvals(harness: &Harness<Asker>, starts: &str) -> Vec<Option<String>> {
    harness
        .fixture
        .audit_entries()
        .into_iter()
        .filter(|entry| entry.tool == "execute_query" && entry.outcome == "ok")
        .filter(|entry| entry.statement.as_deref().is_some_and(|text| text.starts_with(starts)))
        .map(|entry| entry.approval)
        .collect()
}

async fn listed(harness: &Harness<Asker>, id: &str) -> Value {
    let result = harness.call("list_connections", json!({})).await;
    structured(&result)["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == id)
        .cloned()
        .expect("the connection is listed")
}

#[tokio::test]
async fn never_on_a_test_connection_runs_a_change_with_no_question_and_says_so_in_the_audit() {
    let file = settings(json!({}), json!([{"id": "test", "name": "Test", "agent_changes": "never"}]));
    let (harness, conn) = on(&file, "test", json!({})).await;
    for statement in [INSERT, CREATE] {
        let result = harness.call("execute_query", json!({"connection_id": conn.id, "statement": statement})).await;
        assert_eq!(code(&result), "ok", "{statement}: {}", text(&result));
    }
    // A dangerous one needs the flag, and then runs without a question too.
    let unflagged = harness.call("execute_query", json!({"connection_id": conn.id, "statement": DROP})).await;
    assert_eq!(code(&unflagged), "agent.dangerous_refused", "{}", text(&unflagged));
    let flagged = harness
        .call("execute_query", json!({"connection_id": conn.id, "statement": DROP, "dangerous": true}))
        .await;
    assert_eq!(code(&flagged), "ok", "{}", text(&flagged));
    assert!(harness.client.service().seen.asked().is_empty(), "nobody was asked");
    assert_eq!(approvals(&harness, "INSERT"), [Some("auto (never)".to_owned())]);
    assert_eq!(approvals(&harness, "DROP"), [Some("auto (never)".to_owned())]);
    let entry = listed(&harness, &conn.id).await;
    assert_eq!(entry["approval"], "never");
    assert!(entry.get("production_databases").is_none());
}

#[tokio::test]
async fn the_level_is_read_for_each_call() {
    let file = settings(json!({"agent_changes": "dangerous"}), json!([{"id": "test", "name": "Test", "agent_changes": "never"}]));
    let (harness, conn) = on(&file, "test", json!({})).await;
    let run = |statement: &'static str| harness.call("execute_query", json!({"connection_id": conn.id, "statement": statement}));
    assert_eq!(code(&run(INSERT).await), "ok");
    assert!(harness.client.service().seen.asked().is_empty());
    // The user changes the global level and the type to Default: no restart.
    harness.fixture.write_settings_exact(&settings(json!({"agent_changes": "every"}), json!([{"id": "test", "name": "Test"}])));
    assert_eq!(code(&run(INSERT).await), "ok");
    assert_eq!(harness.client.service().seen.asked().len(), 1, "now every change is asked about");
    // The older key alone (a file of an older tablex) says the same.
    harness.fixture.write_settings_exact(&settings(json!({"ask_every_change": false}), json!([])));
    assert_eq!(code(&run(INSERT).await), "ok");
    assert_eq!(harness.client.service().seen.asked().len(), 1, "not asked again");
    // A schema change is asked about at schema_and_dangerous and a data change is not.
    harness.fixture.write_settings_exact(&settings(json!({"agent_changes": "schema_and_dangerous"}), json!([])));
    assert_eq!(code(&run(INSERT).await), "ok");
    assert_eq!(harness.client.service().seen.asked().len(), 1);
    assert_eq!(code(&run(CREATE).await), "ok");
    assert_eq!(harness.client.service().seen.asked().len(), 2);
}

#[tokio::test]
async fn a_production_type_is_never_never() {
    let file = settings(json!({}), json!([{"id": "production", "name": "Production", "agent_changes": "never"}]));
    let (harness, conn) = on(&file, "production", json!({"agent.changes": "never"})).await;
    assert_eq!(listed(&harness, &conn.id).await["approval"], "dangerous");
    // A production connection is not written through MCP at all.
    let refused = harness.call("execute_query", json!({"connection_id": conn.id, "statement": INSERT})).await;
    assert_eq!(
        error_message(&refused),
        format!("this SQL statement was not run, and the user was not asked: {}", refusal(REASON_PRODUCTION))
    );
}

#[tokio::test]
async fn a_write_to_a_production_database_is_refused_whatever_the_level_and_reads_are_fine() {
    let file = settings(json!({}), json!([{"id": "test", "name": "Test", "agent_changes": "never"}]));
    // A SQLite file is one database, `main`: the one the list names is the one that is refused.
    let (harness, conn) = on(&file, "test", json!({"agent.production_databases": "Main, billing"})).await;
    let refused = harness.call("execute_query", json!({"connection_id": conn.id, "statement": INSERT})).await;
    assert_eq!(
        error_message(&refused),
        format!("this SQL statement was not run, and the user was not asked: {}", refusal(REASON_PRODUCTION))
    );
    let read = harness.call("execute_query", json!({"connection_id": conn.id, "statement": COUNT})).await;
    assert_eq!(code(&read), "ok", "{}", text(&read));
    assert!(harness.client.service().seen.asked().is_empty());
    assert_eq!(listed(&harness, &conn.id).await["production_databases"], json!(["Main", "billing"]));
    // Another list: the target (`main`) is not in it, so the change runs, with no question at never.
    let (harness, conn) = on(&file, "test", json!({"agent.production_databases": "shop, billing"})).await;
    let elsewhere = harness.call("execute_query", json!({"connection_id": conn.id, "statement": INSERT})).await;
    assert_eq!(code(&elsewhere), "ok", "{}", text(&elsewhere));
    // A qualified name aims at another database: `shop.items` is a target of the list.
    let qualified = harness
        .call("execute_query", json!({"connection_id": conn.id, "statement": "UPDATE shop.items SET label = 'x' WHERE id = 1"}))
        .await;
    assert_eq!(code(&qualified), "agent.write_refused", "{}", text(&qualified));
    assert!(harness.client.service().seen.asked().is_empty());
}

#[tokio::test]
async fn a_commit_is_asked_about_at_every_and_when_a_change_of_its_transaction_was_and_never_at_never() {
    // (level, a change in the transaction, the questions in all: that change, then the commit)
    for (level, statement, asked) in [
        ("every", INSERT, 2),
        ("schema_and_dangerous", INSERT, 0),
        ("schema_and_dangerous", CREATE, 2),
        ("dangerous", INSERT, 0),
        ("dangerous", CREATE, 0),
        ("never", CREATE, 0),
    ] {
        let file = settings(json!({"agent_changes": level}), json!([]));
        let (harness, conn) = on(&file, "", json!({})).await;
        let begun = harness.call("begin_transaction", json!({"connection_id": conn.id})).await;
        assert_eq!(code(&begun), "ok", "{level}: {}", text(&begun));
        let tx = structured(&begun)["transaction_id"].as_str().unwrap().to_owned();
        let inside = harness
            .call("execute_query", json!({"connection_id": conn.id, "transaction_id": tx, "statement": statement}))
            .await;
        assert_eq!(code(&inside), "ok", "{level} {statement}: {}", text(&inside));
        let committed = harness.call("commit_transaction", json!({"transaction_id": tx})).await;
        assert_eq!(code(&committed), "ok", "{level} {statement}: {}", text(&committed));
        assert_eq!(harness.client.service().seen.asked().len(), asked, "{level} {statement}");
    }
}

#[tokio::test]
async fn changing_the_saved_connections_is_still_asked_about_at_never() {
    let file = settings(json!({}), json!([{"id": "test", "name": "Test", "agent_changes": "never"}]));
    let fixture = Fixture::new();
    fixture.write_settings_exact(&file);
    let conn = fixture.connection_with(Some("read_write"), "test", json!({}));
    let harness = Harness::start_with(fixture, Asker::answering(true, Ok(accepted(false)))).await;
    let result = harness.call("remove_connection", json!({"connection_id": conn.id})).await;
    assert!(code(&result) != "ok", "{}", text(&result));
    assert_eq!(harness.client.service().seen.asked().len(), 1, "the user was asked");
}
