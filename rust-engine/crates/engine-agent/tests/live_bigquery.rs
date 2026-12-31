//! The agent tools on BigQuery, through the tool layer and the real driver, against the BigQuery emulator (never a real
//! project: the test creates and drops tables of its own, `agent_*`, in the dataset `demo`). Ignored by default:
//!
//! ```text
//! docker run -d --name tablex-bigquery -p 127.0.0.1:9050:9050 ghcr.io/goccy/bigquery-emulator --project=tablex-test --dataset=demo
//! TABLEX_BIGQUERY_ENDPOINT=http://127.0.0.1:9050 \
//!   cargo nextest run -p engine-agent --test live_bigquery --run-ignored only
//! ```

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::testing::{connection, FakeCatalog, ScriptedApprover};
use engine_agent::{AgentAccess, ApprovalDecision, ApprovalLevel, ConnectionKind, ToolLayer, ToolOutcome};
use serde_json::{json, Value};

const ID: &str = "live";
const PROJECT: &str = "tablex-test";

struct Rig(ToolLayer);

fn rig(access: AgentAccess) -> Rig {
    let endpoint = std::env::var("TABLEX_BIGQUERY_ENDPOINT").expect("set TABLEX_BIGQUERY_ENDPOINT (see the top of this file)");
    let uri = format!("bigquery://{PROJECT}/demo?endpoint={endpoint}");
    let provider = DriverProvider::new(load_driver("dbengine-bigquery", ""), &[(ID, &uri)]);
    let mut info = connection(ID, ConnectionKind::Bigquery, Some(access));
    info.approval = ApprovalLevel::Dangerous;
    info.endpoint = Some(PROJECT.into());
    let layer = ToolLayer::new(FakeCatalog::new(vec![info]), provider, "live-test")
        .with_server_tools()
        .with_approver(ScriptedApprover::new(ApprovalDecision::Approve, true));
    let opened = layer.call("open_session", json!({"connection_id": ID}));
    assert!(!opened.is_error(), "{opened:?}");
    Rig(layer)
}

impl Rig {
    fn call(&self, tool: &str, mut arguments: Value) -> ToolOutcome {
        arguments["connection_id"] = json!(ID);
        self.0.call(tool, arguments)
    }

    fn ok(&self, tool: &str, arguments: Value) -> Value {
        match self.call(tool, arguments.clone()) {
            ToolOutcome::Success(value) => value,
            ToolOutcome::Failure(error) => panic!("{tool} {arguments}: {} {}", error.code, error.message),
        }
    }

    fn query(&self, statement: &str) -> Value {
        self.ok("execute_query", json!({"statement": statement}))
    }

    fn dangerous(&self, statement: &str) -> Value {
        self.ok("execute_query", json!({"statement": statement, "dangerous": true}))
    }
}

#[test]
#[ignore = "needs the BigQuery emulator"]
fn the_tools_read_change_and_estimate() {
    let rig = rig(AgentAccess::ReadWrite);
    let table = format!("agent_{}", std::process::id());
    let name = format!("demo.{table}");
    rig.query(&format!("CREATE TABLE {name} (id INT64, name STRING, tags ARRAY<STRING>)"));
    rig.query(&format!("INSERT {name} (id, name, tags) VALUES (1, 'O\\'Hara', ['a', 'b']), (2, NULL, [])"));

    let projects = rig.ok("list_namespaces", json!({}));
    assert_eq!(projects["namespaces"][0]["name"], PROJECT, "{projects}");
    let datasets = rig.ok("list_namespaces", json!({"database": PROJECT}));
    assert!(datasets["namespaces"].as_array().unwrap().iter().any(|dataset| dataset["name"] == "demo"), "{datasets}");
    let tables = rig.ok("list_tables", json!({"schema": "demo", "filter": table}));
    assert_eq!(tables["tables"][0]["name"], table.as_str(), "{tables}");
    let described = rig.ok("describe_table", json!({"schema": "demo", "table": table}));
    assert_eq!(described["columns"].as_array().map(Vec::len), Some(3), "{described}");
    let ddl = rig.ok("get_ddl", json!({"schema": "demo", "name": table}));
    assert!(ddl["ddl"].as_str().is_some_and(|text| text.contains("CREATE TABLE")), "{ddl}");
    let context = rig.ok("get_schema_context", json!({"schema": "demo", "tables": [table]}));
    assert!(context["text"].as_str().is_some_and(|text| text.contains("BigQuery, GoogleSQL") && text.contains(&table)), "{context}");
    let found = rig.ok("search_schema", json!({"keyword": table, "schema": "demo"}));
    assert_eq!(found["matches"][0]["table"], table.as_str(), "{found}");
    let code = rig.ok("generate_code", json!({"schema": "demo", "table": table, "language": "rust"}));
    assert!(code["code"].as_str().is_some_and(|text| text.contains("Vec<String>") && text.contains("i64")), "{code}");
    // (The emulator lists no routines.)

    let estimate = rig.ok("explain_query", json!({"statement": format!("SELECT * FROM {name}")}));
    assert_eq!(estimate["columns"][0]["name"], "bytes", "{estimate}");
    assert!(estimate["notes"][0].as_str().is_some_and(|note| note.contains("nothing ran")), "{estimate}");
    rig.ok("explain_query", json!({"statement": format!("DELETE {name} WHERE true")}));

    let first = rig.ok("execute_query", json!({"statement": format!("SELECT id, name FROM {name} ORDER BY id"), "row_limit": 1}));
    assert_eq!((first["rows"][0][1].as_str(), first["next_row_offset"].as_u64()), (Some("O'Hara"), Some(1)), "{first}");
    let second = rig.ok("execute_query", json!({"statement": format!("SELECT id, name FROM {name} ORDER BY id"), "row_limit": 1, "row_offset": 1}));
    assert_eq!(second["rows"][0][0], "2", "{second}");

    match rig.call("execute_query", json!({"statement": format!("DROP TABLE {name}")})) {
        ToolOutcome::Failure(error) => assert_eq!(error.code, "agent.dangerous_refused"),
        ToolOutcome::Success(value) => panic!("dropped: {value}"),
    }
    let script = rig.ok("execute_batch", json!({"script": format!("INSERT {name} (id) VALUES (3); SELECT COUNT(*) FROM {name}")}));
    assert_eq!((script["changes"].as_u64(), script["statements"][1]["result"]["rows"][0][0].as_str()), (Some(1), Some("3")), "{script}");
    rig.dangerous(&format!("CREATE OR REPLACE TABLE {name} AS SELECT 7 AS id, 'x' AS name, ['a'] AS tags"));
    assert_eq!(rig.query(&format!("SELECT id FROM {name}"))["rows"][0][0], "7");
    rig.dangerous(&format!("DROP TABLE {name}"));
}
