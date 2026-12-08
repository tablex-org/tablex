//! The connections of the Git projects open in tablex (`projects.json`), through the real tool layer
//! over the temporary stores: listed with their project, usable only in a folder the user trusted,
//! `${NAME}` read from the environment of this process, and no path or secret in what the model sees.

mod support;

use std::path::{Path, PathBuf};

use engine_agent::ToolOutcome;
use engine_connect::project::{self, ProjectsState};
use serde_json::{json, Value};
use support::*;

fn state_path() -> PathBuf {
    engine_connect::platform::app_data_dir().expect("a data folder").join("projects.json")
}

fn write(root: &Path, relative: &str, text: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn remember(root: &Path, trusted: bool) {
    let mut state = ProjectsState::default();
    state.opened(root);
    if trusted {
        state.trust(root, project::repo_root(root).as_deref());
    }
    std::fs::create_dir_all(state_path().parent().unwrap()).unwrap();
    state.save(&state_path()).unwrap();
}

fn json_of(outcome: &ToolOutcome) -> Value {
    outcome.to_json()
}

fn listed(fixture: &Fixture, name: &str) -> Option<Value> {
    let outcome = fixture.layer.call("list_connections", json!({}));
    json_of(&outcome)["connections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|connection| connection["name"] == name)
        .cloned()
}

#[test]
fn a_projects_connections_are_listed_and_used_only_when_the_folder_is_trusted() {
    let fixture = Fixture::new();
    fixture.set_default_access("read_write");
    let dir = private_dir();
    let root = dir.path().join("shop");
    project::create(&root, "Shop").unwrap();
    write(&root, "connections/main.toml", "name = \"Shop DB\"\ntype = \"sqlite\"\npath = \"shop.db\"\n");
    write(
        &root,
        "connections/env.toml",
        "name = \"Needs variable\"\ntype = \"sqlite\"\npath = \"${TX_TEST_PROJECT_DIR}/env.db\"\n",
    );
    write(&root, "connections/prod.toml", "name = \"Shop prod\"\ntype = \"sqlite\"\npath = \"prod.db\"\nproduction = true\n");
    write(&root, "connections/leak.toml", "name = \"Leaky\"\ntype = \"sqlite\"\npath = \"${TX_TEST_SECRET_KEY}/x.db\"\n");
    std::env::set_var("TX_TEST_SECRET_KEY", "hunter2-do-not-leak");

    // A folder nobody trusted: listed with its project, and every other tool refuses it.
    remember(&root, false);
    let main = listed(&fixture, "Shop DB").expect("a project connection is listed");
    assert_eq!(main["project"], "Shop");
    assert_eq!(main["kind"], "sqlite");
    let reason = main["unavailable"].as_str().expect("untrusted");
    assert!(reason.contains("not trusted") && reason.contains("Shop"), "{reason}");
    let id = main["id"].as_str().unwrap().to_owned();
    let refused = fixture.layer.call("open_session", json!({"connection_id": id}));
    assert_eq!(refused.code(), Some("agent.unsupported"), "{refused:?}");
    assert!(json_of(&refused).to_string().contains("cannot be used now"));
    let refused = fixture.layer.call("list_tables", json!({"connection_id": id, "database": "main"}));
    assert_eq!(refused.code(), Some("agent.unsupported"), "{refused:?}");

    // Trusted: usable. A variable that is not set is named; a credential variable is never read.
    remember(&root, true);
    let main = listed(&fixture, "Shop DB").unwrap();
    assert!(main.get("unavailable").is_none(), "{main}");
    let waiting = listed(&fixture, "Needs variable").unwrap();
    assert!(waiting["unavailable"].as_str().unwrap().contains("`TX_TEST_PROJECT_DIR`"), "{waiting}");
    let leaky = listed(&fixture, "Leaky").unwrap();
    assert!(leaky["unavailable"].as_str().unwrap().contains("never expanded"), "{leaky}");
    let opened = fixture.layer.call("open_session", json!({"connection_id": id}));
    assert!(!opened.is_error(), "{opened:?}");
    let read = fixture.layer.call("execute_query", json!({"connection_id": id, "statement": "SELECT 1 AS one"}));
    assert!(!read.is_error(), "{read:?}");
    assert_eq!(json_of(&read)["rows"], json!([["1"]]));

    // The folder's `production = true` only makes it stricter: a production connection takes no
    // default access (only the user's own setting on that connection, which a file cannot make), so
    // it stays at `off` whatever the default is, and nothing opens.
    let prod = listed(&fixture, "Shop prod").unwrap();
    assert_eq!(prod["access"], "off");
    assert!(prod.get("production").is_none() && prod.get("kind").is_none(), "an `off` connection is listed by name only: {prod}");
    let prod_id = prod["id"].as_str().unwrap().to_owned();
    let refused = fixture.layer.call("open_session", json!({"connection_id": prod_id}));
    assert_eq!(refused.code(), Some("agent.access_denied"), "{refused:?}");

    // The variable is read from this process's environment, like the app reads its own.
    std::env::set_var("TX_TEST_PROJECT_DIR", dir.path());
    let waiting = listed(&fixture, "Needs variable").unwrap();
    assert!(waiting.get("unavailable").is_none(), "{waiting}");
    let waiting_id = waiting["id"].as_str().unwrap().to_owned();
    let opened = fixture.layer.call("open_session", json!({"connection_id": waiting_id}));
    assert!(!opened.is_error(), "{opened:?}");

    // What the model is told holds no path of the folder and no secret.
    let everything = json_of(&fixture.layer.call("list_connections", json!({}))).to_string();
    assert!(!everything.contains(root.to_str().unwrap()), "{everything}");
    assert!(!everything.contains("hunter2-do-not-leak"), "{everything}");

    // A project that is no longer open lists nothing, and its open session goes.
    std::fs::remove_file(state_path()).unwrap();
    assert!(listed(&fixture, "Shop DB").is_none());
    let gone = fixture.layer.call("execute_query", json!({"connection_id": id, "statement": "SELECT 1"}));
    assert_eq!(gone.code(), Some("agent.invalid_arguments"), "{gone:?}");
}
