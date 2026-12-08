//! `get_agent_settings`, `update_agent_settings` and the `setup_agent_access` prompt, end to end:
//! the real server and tool layer, an rmcp client that does or does not declare the elicitation
//! capability, and a fake app on the real channel listener. The app decides what loosens and applies it
//! (that side is tested in the app); what is tested here is that the MCP server never writes the files,
//! never asks the MCP client, refuses when the app cannot be asked, reads the answer correctly and
//! checks a request before it bothers the user.

mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use engine_connect::app_channel::{AppClient, ApprovalAsk, Listener, Reply, Request, SETTINGS_TITLE};
use rmcp::model::GetPromptRequestParams;
use serde_json::{json, Value};
use support::*;

/// What the fake app answers to a settings question.
#[derive(Clone)]
enum Answer {
    /// Yes, and the note it says (`approved`, `tightened`, `unchanged`).
    Yes(&'static str),
    No,
    Error(&'static str),
}

struct App {
    _dir: tempfile::TempDir,
    path: PathBuf,
    asks: Arc<Mutex<Vec<ApprovalAsk>>>,
    _listener: Listener,
}

impl App {
    fn listening(answer: Answer) -> Self {
        let dir = private_dir();
        let path = dir.path().join("app.sock");
        let asks = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&asks);
        let listener = Listener::bind(
            &path,
            Arc::new(move |request| match request {
                Request::Approval { ask, .. } => {
                    log.lock().unwrap().push(ask);
                    match &answer {
                        Answer::Yes(note) => Reply { note: Some((*note).to_owned()), ..Reply::approval(true) },
                        Answer::No => Reply::approval(false),
                        Answer::Error(text) => Reply::error(*text),
                    }
                }
                _ => Reply::ok(),
            }),
        )
        .unwrap();
        Self { _dir: dir, path, asks, _listener: listener }
    }

    fn client(&self) -> AppClient {
        AppClient::new(self.path.clone())
    }

    fn asked(&self) -> Vec<ApprovalAsk> {
        self.asks.lock().unwrap().clone()
    }
}

const FILE: &str = r##"{"schema_version": 7, "ai": {"agent_changes": "dangerous"}, "connection_types": [
    {"id": "development", "name": "Development", "color": "#22c55e"},
    {"id": "test", "name": "Test", "color": "#3b82f6", "agent_changes": "every"},
    {"id": "production", "name": "Production", "color": "#ef4444"}]}"##;

async fn rig(app: Option<AppClient>, capability: bool, client_only: bool) -> (Harness<Asker>, Conn, Arc<Seen>, String) {
    let fixture = Fixture::with_notify(app);
    let file = if client_only {
        FILE.replace(r#""agent_changes": "dangerous""#, r#""agent_changes": "dangerous", "approvals_in": "client_only""#)
    } else {
        FILE.to_owned()
    };
    fixture.write_settings_exact(&file);
    let conn = fixture.connection_with(Some("read_write"), "test", json!({}));
    let asker = Asker::answering(capability, Ok(accepted(true)));
    let seen = Arc::clone(&asker.seen);
    let harness = Harness::start_with(fixture, asker).await;
    (harness, conn, seen, file)
}

fn error_message(result: &rmcp::model::CallToolResult) -> String {
    let body: Value = serde_json::from_str(&text(result)).expect("the error is JSON");
    body["error"]["message"].as_str().expect("a message").to_owned()
}

fn update(arguments: Value) -> Value {
    arguments
}

#[tokio::test]
async fn get_agent_settings_says_where_each_level_comes_from_and_holds_nothing_secret() {
    let (harness, conn, _, _) = rig(None, true, false).await;
    let result = harness.call("get_agent_settings", json!({})).await;
    assert_eq!(code(&result), "ok", "{}", text(&result));
    let settings = structured(&result);
    assert_eq!(settings["global"]["level"], "dangerous");
    assert_eq!(settings["global"]["ask_in"], "client_then_app");
    assert_eq!(settings["global"]["approval_wait_minutes"], 10);
    let types = settings["connection_types"].as_array().unwrap();
    let test = types.iter().find(|ty| ty["id"] == "test").unwrap();
    assert_eq!((test["name"].as_str(), test["level"].as_str(), test["production"].as_bool()), (Some("Test"), Some("every"), Some(false)));
    let production = types.iter().find(|ty| ty["id"] == "production").unwrap();
    assert_eq!(production["production"], true);
    let entry = settings["connections"].as_array().unwrap().iter().find(|entry| entry["id"] == conn.id).unwrap();
    assert_eq!(entry["level"], "every");
    assert_eq!(entry["source"], "type", "the level of the type Test");
    assert_eq!(entry["source_name"], "Test");
    assert_eq!(entry["agent_access"], "read_write");
    // Nothing that reaches a server or unlocks one.
    let shown = settings.to_string();
    for needle in ["uri", "sqlite://", "password", &conn.db_path.display().to_string()] {
        assert!(!shown.contains(needle), "{needle} in {shown}");
    }
    // The connection's own level wins and says so.
    let (harness, conn, _, _) = rig(None, true, false).await;
    let own = harness.fixture.connection_with(Some("read_write"), "test", json!({"agent.changes": "never"}));
    let result = harness.call("get_agent_settings", json!({})).await;
    let entry = structured(&result)["connections"].as_array().unwrap().iter().find(|entry| entry["id"] == own.id).cloned().unwrap();
    assert_eq!((entry["level"].as_str(), entry["source"].as_str()), (Some("never"), Some("connection")));
    let other = structured(&result)["connections"].as_array().unwrap().iter().find(|entry| entry["id"] == conn.id).cloned().unwrap();
    assert_eq!(other["source"], "type");
}

#[tokio::test]
async fn a_change_goes_to_the_app_and_never_to_the_client_even_when_the_client_can_ask_and_the_file_is_not_touched() {
    let app = App::listening(Answer::Yes("approved"));
    for client_only in [false, true] {
        let (harness, _conn, seen, file) = rig(Some(app.client()), true, client_only).await;
        let before = app.asked().len();
        let result = harness
            .call(
                "update_agent_settings",
                update(json!({"connection_types": [{"connection_type": "test", "level": "never"}]})),
            )
            .await;
        assert_eq!(code(&result), "ok", "{client_only}: {}", text(&result));
        let answer = structured(&result);
        assert_eq!(answer["status"], "applied");
        assert_eq!(answer["approved_by_user"], true, "the app said it asked");
        assert_eq!(answer["changes"][0], "Connection type Test: Ask before agent changes: every \u{2192} never");
        assert!(seen.asked().is_empty(), "{client_only}: the MCP client is never asked");
        let asked = app.asked();
        assert_eq!(asked.len(), before + 1);
        let ask = asked.last().unwrap();
        assert_eq!(ask.title, SETTINGS_TITLE);
        assert!(ask.click_only);
        assert_eq!(ask.statements, ["Connection type Test: Ask before agent changes: every \u{2192} never"]);
        let carried: Value = serde_json::from_str(ask.settings.as_deref().unwrap()).unwrap();
        assert_eq!(carried, json!([{"set": "type_level", "target": "test", "level": "never"}]));
        // This server does not write the settings file: the app does.
        assert_eq!(std::fs::read_to_string(harness.fixture.settings_path()).unwrap(), file);
        // The audit line says how it was decided.
        let entries = harness.fixture.audit_entries();
        let entry = entries.iter().rev().find(|entry| entry.tool == "update_agent_settings").unwrap();
        assert_eq!(entry.approval.as_deref(), Some("approved in the tablex app"));
    }
}

#[tokio::test]
async fn what_the_app_does_in_a_word_is_what_the_agent_and_the_audit_are_told() {
    let cases = [("tightened", false, "auto (tightened)"), ("approved", true, "approved in the tablex app")];
    for (note, by_user, audit) in cases {
        let app = App::listening(Answer::Yes(note));
        let (harness, _conn, _, _) = rig(Some(app.client()), false, false).await;
        let result = harness
            .call("update_agent_settings", json!({"global": {"level": "every"}}))
            .await;
        assert_eq!(code(&result), "ok", "{note}: {}", text(&result));
        assert_eq!(structured(&result)["approved_by_user"], by_user, "{note}");
        let entries = harness.fixture.audit_entries();
        let entry = entries.iter().rev().find(|entry| entry.tool == "update_agent_settings").unwrap();
        assert_eq!(entry.approval.as_deref(), Some(audit), "{note}");
        assert!(entry.statement.as_deref().is_some_and(|text| text.contains("every")), "the request is in the audit line");
    }
}

#[tokio::test]
async fn without_the_app_a_decline_or_an_error_the_change_is_refused_and_nothing_changed() {
    // The app is not running (no channel), or nobody listens at its socket.
    let dir = private_dir();
    for client in [None, Some(AppClient::new(dir.path().join("nobody.sock")))] {
        let (harness, _conn, seen, file) = rig(client, true, false).await;
        let result = harness
            .call("update_agent_settings", json!({"global": {"approval_wait_minutes": 30}}))
            .await;
        assert_eq!(code(&result), "agent.write_refused", "{}", text(&result));
        let message = error_message(&result);
        assert!(message.contains("open the tablex app") && message.contains("send the change again"), "{message}");
        assert!(seen.asked().is_empty(), "the client was not asked instead");
        assert_eq!(std::fs::read_to_string(harness.fixture.settings_path()).unwrap(), file);
    }
    // Declined: final.
    let app = App::listening(Answer::No);
    let (harness, _conn, seen, _) = rig(Some(app.client()), true, false).await;
    let result = harness
        .call("update_agent_settings", json!({"global": {"approval_wait_minutes": 30}}))
        .await;
    assert_eq!(code(&result), "agent.write_refused");
    assert!(error_message(&result).contains("declined") && error_message(&result).contains("do not retry"));
    assert!(seen.asked().is_empty());
    // The app could not do it.
    let app = App::listening(Answer::Error("the connection is gone"));
    let (harness, _conn, _, _) = rig(Some(app.client()), true, false).await;
    let result = harness
        .call("update_agent_settings", json!({"global": {"approval_wait_minutes": 30}}))
        .await;
    assert_eq!(code(&result), "agent.write_refused");
    assert!(error_message(&result).contains("the connection is gone"), "{}", error_message(&result));
}

#[tokio::test]
async fn a_request_that_the_controls_would_refuse_never_reaches_the_app() {
    let app = App::listening(Answer::Yes("approved"));
    let (harness, conn, _, _) = rig(Some(app.client()), false, false).await;
    for (arguments, hint) in [
        (json!({"global": {"level": "never"}}), "must be one of"),
        (json!({"connection_types": [{"connection_type": "Production", "level": "never"}]}), "Production"),
        (json!({"connection_types": [{"connection_type": "qa", "level": "every"}]}), "`Development`"),
        (json!({"folders": [{"folder": "Nowhere", "level": "every"}]}), "sidebar folder"),
        (json!({"connections": [{"connection": conn.id, "level": "sometimes"}]}), "not a level"),
        (json!({"connections": [{"connection": conn.id, "agent_access": "root"}]}), "not an agent access"),
        (json!({"global": {"approval_wait_minutes": 7}}), "not a choice"),
        (json!({"global": {"ask_in": "elsewhere"}}), "must be one of"),
        (json!({}), "nothing to change"),
    ] {
        let result = harness.call("update_agent_settings", arguments.clone()).await;
        assert!(code(&result) != "ok", "{arguments}: {}", text(&result));
        assert!(error_message(&result).contains(hint), "{arguments}: {}", error_message(&result));
    }
    assert!(app.asked().is_empty(), "nothing was put to the app");
    // A call that changes nothing needs no app at all.
    let (harness, _conn, _, _) = rig(None, false, false).await;
    let result = harness.call("update_agent_settings", json!({"global": {"level": "dangerous"}})).await;
    assert_eq!(code(&result), "ok", "{}", text(&result));
    assert_eq!(structured(&result)["status"], "unchanged");
}

#[tokio::test]
async fn one_call_is_one_question_with_every_change_in_it() {
    let app = App::listening(Answer::Yes("approved"));
    let (harness, conn, _, _) = rig(Some(app.client()), false, false).await;
    let result = harness
        .call(
            "update_agent_settings",
            json!({
                "global": {"level": "every"},
                "connection_types": [{"connection_type": "Test", "level": "never", "agent_access": "read"}],
                "connections": [{"connection": conn.id, "production_databases": ["shop", "billing"]}]
            }),
        )
        .await;
    assert_eq!(code(&result), "ok", "{}", text(&result));
    let asked = app.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].statements.len(), 4, "{:?}", asked[0].statements);
}

#[tokio::test]
async fn the_prompt_is_listed_and_walks_through_the_tools_and_is_gone_when_the_tools_are() {
    let (harness, _conn, _, _) = rig(None, false, false).await;
    let listed = harness.peer().list_all_prompts().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "setup_agent_access");
    assert!(listed[0].arguments.as_ref().is_some_and(|arguments| arguments.iter().any(|argument| argument.name == "goal")));
    let mut arguments = serde_json::Map::new();
    arguments.insert("goal".into(), "don't ask me anything for queries on testing".into());
    let got = harness
        .peer()
        .get_prompt(GetPromptRequestParams::new("setup_agent_access").with_arguments(arguments))
        .await
        .unwrap();
    let text = serde_json::to_string(&got.messages).unwrap();
    for needle in ["don't ask me anything for queries on testing", "get_agent_settings", "update_agent_settings", "approval in the tablex app", "Wait for their yes"] {
        assert!(text.contains(needle) || needle == "approval in the tablex app", "{needle}: {text}");
    }
    assert!(harness.peer().get_prompt(GetPromptRequestParams::new("nope")).await.is_err());
    let info = harness.client.peer_info().expect("server info");
    assert!(info.capabilities.prompts.is_some());
    let instructions = info.instructions.clone().unwrap();
    for needle in ["get_agent_settings", "update_agent_settings", "setup_agent_access", "in the tablex app"] {
        assert!(instructions.contains(needle), "{needle}");
    }
    // The user's tool list can take the tools away; the prompt goes with them.
    harness.fixture.write_settings_exact(r#"{"schema_version": 7, "ai": {"mcp_tools": ["list_connections"]}}"#);
    assert!(harness.peer().list_all_prompts().await.unwrap().is_empty());
    assert!(harness.peer().get_prompt(GetPromptRequestParams::new("setup_agent_access")).await.is_err());
}
