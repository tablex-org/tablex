//! The navigator, `describe_object`, row changes and the sign-in against a scripted BigQuery.

use crate::testing::*;
use serde_json::{json, Value};
use std::time::Duration;

/// `tables.get` of `demo.items`: a key of two columns, partitioned and clustered.
fn items() -> Value {
    json!({
        "type": "TABLE", "numRows": "42", "numBytes": "4096",
        "schema": {"fields": [
            {"name": "tenant", "type": "INTEGER", "mode": "REQUIRED"},
            {"name": "id", "type": "INTEGER", "mode": "REQUIRED"},
            {"name": "name", "type": "STRING", "description": "its name"},
            {"name": "made", "type": "DATE"},
        ]},
        "timePartitioning": {"type": "DAY", "field": "made"},
        "clustering": {"fields": ["name"]},
        "tableConstraints": {"primaryKey": {"columns": ["tenant", "id"]}},
    })
}

/// A project whose `demo.items` is [`items`] and whose writes end as `job` says.
fn editable(job: Value) -> (Kit, Calls, Server) {
    connect(move |call, _| match call.verb {
        "GET" if call.path == "datasets/demo/tables/items" => ok(items()),
        "insert" => ok(job.clone()),
        other => panic!("{other} {}", call.path),
    })
}

fn change(op: &str, key: Value, values: Value) -> Value {
    json!({"op": op, "key": key, "values": values})
}

#[test]
fn a_change_is_one_job_of_bound_values() {
    let (kit, calls, _server) = editable(done(json!({"statementType": "SCRIPT"})));
    let update = change("update", json!({"tenant": 1, "id": 2}), json!({"name": "x'; DROP TABLE t"}));
    let result = kit.mutate("update", "items", Some("demo"), update).expect("update");
    assert_eq!(result["affected_rows"], 1);
    let query = sent(&calls, "insert", 0).body["configuration"]["query"].clone();
    let sql = query["query"].as_str().unwrap();
    assert!(
        sql.starts_with("DECLARE tablex_rows INT64;\nBEGIN TRANSACTION;\nUPDATE `tablex-test`.`demo`.`items` SET `name` = @p1 WHERE `tenant` = @p2 AND `id` = @p3;\nSET tablex_rows = @@row_count;\nIF"),
        "{sql}"
    );
    assert!(sql.ends_with("COMMIT TRANSACTION;") && !sql.contains("DROP TABLE"), "{sql}");
    assert_eq!(query["parameterMode"], "NAMED");
    assert_eq!(query["queryParameters"][0], json!({"name": "p1", "parameterType": {"type": "STRING"}, "parameterValue": {"value": "x'; DROP TABLE t"}}));
    // The connection's dataset is meant when none is named.
    let batch = json!({"changes": [change("delete", json!({"tenant": 1, "id": 2}), json!({})), change("insert", json!({}), json!({"tenant": 1, "id": 3}))]});
    assert_eq!(kit.mutate("batch", "items", None, batch).expect("batch")["affected_rows"], 2);
}

#[test]
fn a_change_the_script_refused_is_told_apart() {
    for (message, batch, code, said) in [
        ("tablex:rows:0:0 at [3:1]", false, "mutation.no_rows_affected", "no row has this key"),
        ("tablex:rows:1:2 at [9:1]", true, "mutation.identity_not_unique", "matches 2 rows"),
        ("tablex:rows:0:? at [9:1]", false, "mutation.failed", "did not say how many"),
        ("tablex:duplicate:0 at [2:1]", false, "mutation.failed", "a row with this primary key already exists"),
        ("tablex:duplicate:1 at [2:1]", true, "mutation.failed", "a row with this primary key already exists"),
        ("Transaction is aborted due to concurrent update against table d.t.", false, "mutation.failed", "concurrent update"),
    ] {
        let (kit, _, _server) = editable(failed("invalidQuery", message));
        let delete = change("delete", json!({"tenant": 1, "id": 2}), json!({}));
        let error = match batch {
            true => kit.mutate("batch", "items", None, json!({"changes": [delete.clone(), delete]})),
            false => kit.mutate("delete", "items", None, delete),
        }
        .expect_err(code);
        assert_eq!(error["code"], code, "{error}");
        let text = error["message"].as_str().unwrap();
        assert!(text.contains(said) && text.to_lowercase().contains("nothing was changed") && !text.contains("tablex:"), "{text}");
        assert_eq!(text.starts_with("change 1: "), batch, "{text}");
        assert_eq!(error["retryable"].as_bool(), Some(message.contains("concurrent")), "{error}");
    }
}

#[test]
fn a_stopped_job_is_not_said_to_have_changed_nothing_unless_its_statements_show_it() {
    let child = |kind: &str, error: Value| json!({"jobReference": job_reference(kind), "status": {"errorResult": error}, "statistics": {"query": {"statementType": kind}}});
    let fine = |kind: &str| child(kind, Value::Null);
    let broken = |kind: &str| child(kind, json!({"reason": "stopped"}));
    for (started, children, code) in [
        (true, vec![fine("BEGIN_TRANSACTION"), fine("DELETE"), fine("COMMIT_TRANSACTION")], None),
        (true, vec![fine("BEGIN_TRANSACTION"), broken("DELETE")], Some("mutation.interrupted")),
        (true, vec![fine("BEGIN_TRANSACTION"), fine("DELETE"), broken("COMMIT_TRANSACTION")], Some("mutation.interrupted")),
        (true, vec![fine("BEGIN_TRANSACTION"), fine("DELETE")], Some("mutation.commit_unknown")),
        (true, vec![], Some("mutation.commit_unknown")),
        (false, vec![], Some("mutation.interrupted")),
    ] {
        let count = children.len();
        let (kit, calls, _server) = connect(move |call, _| match call.verb {
            "GET" => ok(items()),
            "insert" => {
                let mut job = failed("stopped", "Job execution was cancelled");
                if started {
                    job["statistics"] = json!({"startTime": "5", "numChildJobs": count.to_string()});
                }
                ok(job)
            }
            "children" => ok(json!({ "jobs": children })),
            other => panic!("{other}"),
        });
        let result = kit.mutate("delete", "items", None, change("delete", json!({"tenant": 1, "id": 2}), json!({})));
        match code {
            None => assert_eq!(result.expect("committed")["affected_rows"], 1),
            Some(code) => assert_eq!(result.expect_err(code)["code"], code, "{:?}", verbs(&calls)),
        }
        assert_eq!(verbs(&calls).iter().filter(|verb| **verb == "insert").count(), 1);
    }
}

#[test]
fn a_change_without_an_answer_is_unknown_and_sent_once() {
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "GET" => ok(items()),
        "insert" => lost(),
        _ => refused(404, "notFound", "no job"),
    });
    let delete = change("delete", json!({"tenant": 1, "id": 2}), json!({}));
    let error = kit.mutate("delete", "items", None, delete).expect_err("unknown");
    assert_eq!((error["code"].as_str(), error["retryable"].as_bool()), (Some("mutation.commit_unknown"), Some(false)), "{error}");
    assert_eq!(verbs(&calls), ["GET", "insert", "job"]);
}

#[test]
fn a_row_is_added_to_a_table_without_a_key() {
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "GET" => ok(json!({"type": "TABLE", "location": "EU", "schema": {"fields": [{"name": "a", "type": "STRING"}]}})),
        "insert" => lost(),
        "job" => ok(done(json!({"statementType": "INSERT"}))),
        other => panic!("{other}"),
    });
    let added = kit.mutate("insert", "keyless", None, change("insert", json!({}), json!({"a": "b"}))).expect("added");
    assert_eq!(added["affected_rows"], 1);
    let sql = sent(&calls, "insert", 0).body["configuration"]["query"]["query"].as_str().unwrap().to_owned();
    assert_eq!(sql, "INSERT INTO `tablex-test`.`demo`.`keyless` (`a`) VALUES (@p1);\n");
    // The table says where it is, for the job whose reply was lost.
    assert!(sent(&calls, "job", 0).path.ends_with("?location=EU"), "{}", sent(&calls, "job", 0).path);
    let described = kit.describe(json!({"schema": "demo", "object": "keyless"})).expect("described");
    assert_eq!((described["insert_rows"].as_bool(), described["change_rows"].as_bool()), (Some(true), Some(false)));
    assert!(described["change_rows_reason"].as_str().unwrap().starts_with("`keyless` has no primary key"), "{described}");
}

#[test]
fn a_change_is_checked_before_anything_is_written() {
    let (kit, calls, _server) = connect(|call, _| match call.path.as_str() {
        "datasets/demo/tables/items" => ok(items()),
        "datasets/demo/tables/keyless" => ok(json!({"type": "TABLE", "schema": {"fields": [{"name": "a", "type": "STRING"}]}})),
        _ => refused(404, "notFound", "Not found: Table"),
    });
    for (table, kind, payload, code) in [
        ("items", "delete", change("delete", json!({"id": 2}), json!({})), "mutation.bad_request"),
        ("items", "insert", change("insert", json!({}), json!({"made": null, "id": "x"})), "mutation.invalid_value"),
        ("keyless", "delete", change("delete", json!({"a": "b"}), json!({})), "mutation.unsupported"),
        ("gone", "insert", change("insert", json!({}), json!({"a": "b"})), "mutation.failed"),
        ("items", "truncate", json!({}), "mutation.unsupported"),
    ] {
        let error = kit.mutate(kind, table, None, payload).expect_err(code);
        // The host names a kind the driver does not advertise; the driver's own word is the same.
        assert!(error["code"] == code, "{table} {kind}: {error}");
    }
    // One request holds only so much.
    let many: Vec<Value> = (0..5000).map(|id| change("delete", json!({"tenant": 1, "id": id}), json!({}))).collect();
    let error = kit.mutate("batch", "items", None, json!({ "changes": many })).expect_err("too large");
    assert!(error["message"].as_str().unwrap().contains("fewer at a time"), "{error}");
    assert!(!verbs(&calls).contains(&"insert"), "{:?}", verbs(&calls));
}

fn navigate(kit: &Kit, payload: Value) -> Value {
    kit.navigate(json!({"parent": null, "database": payload.get("database"), "payload": payload, "cursor": null, "limit": 0}))
        .unwrap_or_else(|error| panic!("{error}"))
}

fn shown(page: &Value) -> Vec<String> {
    page["nodes"].as_array().unwrap().iter().map(|node| format!("{} {}", node["kind"].as_str().unwrap(), node["label"].as_str().unwrap())).collect()
}

#[test]
fn a_list_that_is_not_an_object_is_empty_and_no_panic() {
    let (kit, _, _server) = connect(|_, _| ok(json!(["not an object"])));
    let datasets = navigate(&kit, json!({"database": "tablex-test"}));
    assert!(shown(&datasets).is_empty());
}

fn listing() -> (Kit, Calls, Server) {
    let table = |id: &str, kind: &str| json!({"tableReference": {"tableId": id}, "type": kind});
    let routine = |id: &str, kind: &str| json!({"routineReference": {"routineId": id}, "routineType": kind});
    connect(move |call, _| {
        let path = call.path.as_str();
        ok(match path {
            "datasets?maxResults=1000" => json!({"datasets": [{"datasetReference": {"datasetId": "zoo"}}], "nextPageToken": "2"}),
            "datasets?maxResults=1000&pageToken=2" => json!({"datasets": [{"datasetReference": {"datasetId": "demo"}}]}),
            "datasets/demo/tables?maxResults=1000" => json!({"tables": [table("sales", "TABLE"), table("Orders", "EXTERNAL")], "nextPageToken": "2"}),
            "datasets/demo/tables?maxResults=1000&pageToken=2" => json!({"tables": [table("by_day", "MATERIALIZED_VIEW"), table("open", "VIEW")]}),
            "datasets/demo/routines?maxResults=1000" => json!({"routines": [
                routine("add", "SCALAR_FUNCTION"), routine("close_month", "PROCEDURE"), routine("rows_of", "TABLE_VALUED_FUNCTION")]}),
            "datasets/demo/tables/items" => items(),
            _ => json!({}),
        })
    })
}

#[test]
fn the_navigator_lists_every_page_of_a_project() {
    let (kit, _, _server) = listing();
    let projects = navigate(&kit, json!({}));
    assert_eq!(shown(&projects), ["database tablex-test"]);
    let datasets = navigate(&kit, json!({"database": "tablex-test"}));
    assert_eq!(shown(&datasets), ["schema demo", "schema zoo"]);
    assert_eq!(datasets["nodes"][0]["payload"], json!({"database": "tablex-test", "schema": "demo"}));
    let at = json!({"database": "tablex-test", "schema": "demo"});
    let with = |name: &str, value: &str| {
        let mut payload = at.clone();
        payload[name] = value.into();
        payload
    };
    let objects = navigate(&kit, at.clone());
    assert_eq!(shown(&objects), ["table Orders", "materialized_view by_day", "view open", "table sales"]);
    assert_eq!(objects["nodes"][0]["payload"], json!({"database": "tablex-test", "schema": "demo", "object": "Orders"}));
    assert_eq!(shown(&navigate(&kit, with("filter", "OR"))), ["table Orders"]);
    assert_eq!(shown(&navigate(&kit, with("kind", "materialized_view"))), ["materialized_view by_day"]);
    let functions = navigate(&kit, with("kind", "function"));
    assert_eq!(shown(&functions), ["function add", "function rows_of"]);
    assert_eq!(functions["nodes"][0]["payload"], json!({"database": "tablex-test", "schema": "demo", "kind": "function", "name": "add"}));
    assert_eq!(functions["nodes"][0]["has_children"], false);
    assert_eq!(shown(&navigate(&kit, with("kind", "procedure"))), ["procedure close_month"]);
    assert!(shown(&navigate(&kit, with("kind", "sequence"))).is_empty());
    let columns = navigate(&kit, with("object", "items"));
    assert_eq!(shown(&columns), ["column tenant", "column id", "column name", "column made"]);
    assert_eq!(columns["nodes"][0]["payload"]["primary_key"], true);
    let error = kit.navigate(json!({"parent": null, "database": "other", "payload": null, "cursor": null, "limit": 0})).expect_err("other");
    assert_eq!(error["code"], "navigator.bad_request");
}

#[test]
fn a_table_is_described_from_its_resource_without_a_query() {
    let (kit, calls, _server) = connect(|call, _| match call.path.as_str() {
        "datasets/demo/tables/items" => ok(items()),
        _ => refused(404, "notFound", "Not found: Table"),
    });
    let table = kit.describe(json!({"database": "tablex-test", "schema": "demo", "object": "items"})).expect("described");
    assert_eq!(table["columns"][2], json!({"name": "name", "data_type": "STRING", "nullable": true, "primary_key": false,
        "is_generated": false, "auto_increment": false, "comment": "its name"}));
    let keys: Vec<(&str, &str)> = table["keys"].as_array().unwrap().iter().map(|key| (key["name"].as_str().unwrap(), key["definition"].as_str().unwrap())).collect();
    assert_eq!(keys, [("PRIMARY KEY", "PRIMARY KEY (tenant, id) NOT ENFORCED"), ("PARTITION BY", "PARTITION BY `made`"), ("CLUSTER BY", "CLUSTER BY `name`")]);
    let ddl = table["ddl"].as_str().unwrap();
    assert!(ddl.starts_with("CREATE TABLE `tablex-test`.`demo`.`items`\n(\n  `tenant` INT64 NOT NULL,"), "{ddl}");
    assert!(ddl.contains("`name` STRING OPTIONS(description=\"its name\")") && ddl.ends_with("PARTITION BY `made`\nCLUSTER BY `name`;"), "{ddl}");
    assert_eq!((table["row_count"].as_u64(), table["size_bytes"].as_u64()), (Some(42), Some(4096)));
    assert_eq!((table["insert_rows"].as_bool(), table["change_rows"].as_bool()), (Some(true), Some(true)));
    assert!(table.get("change_rows_reason").is_none());
    let missing = kit.describe(json!({"schema": "demo", "object": "gone"})).expect_err("gone");
    assert_eq!(missing["code"], "describe.not_found");
    assert_eq!(verbs(&calls), ["GET", "GET"]);
}

#[test]
fn a_view_and_a_routine_show_their_source() {
    let (kit, calls, _server) = connect(|call, _| match call.path.as_str() {
        "datasets/demo/tables/open" => ok(json!({"type": "VIEW", "view": {"query": "SELECT 1"}, "schema": {"fields": [{"name": "a", "type": "INTEGER"}]}})),
        "datasets/demo/routines/add" => ok(json!({"routineType": "SCALAR_FUNCTION", "definitionBody": "x + 1", "arguments": [{"name": "x", "dataType": {"typeKind": "INT64"}}]})),
        _ => refused(404, "notFound", "Not found"),
    });
    let view = kit.describe(json!({"schema": "demo", "object": "open"})).expect("view");
    assert_eq!(view["ddl"], "CREATE VIEW `tablex-test`.`demo`.`open`\nAS\nSELECT 1;");
    assert!(view.get("foreign_keys").is_none() && view.get("keys").is_none(), "{view}");
    assert_eq!((view["insert_rows"].as_bool(), view["change_rows"].as_bool()), (Some(false), Some(false)));
    let routine = |name: &str| kit.describe(json!({"schema": "demo", "kind": "function", "name": name}));
    assert_eq!(routine("add").expect("source")["source"], "CREATE FUNCTION `tablex-test`.`demo`.`add`(`x` INT64)\nAS (\nx + 1\n);");
    assert_eq!(routine("gone").expect_err("gone")["code"], "describe.not_found");
    assert!(verbs(&calls).iter().all(|verb| *verb == "GET"), "{:?}", verbs(&calls));
}

const SCOPE: &str = "https://www.googleapis.com/auth/bigquery";

#[test]
fn a_sign_in_asks_for_bigquery_and_renews_once_on_a_401() {
    let rig = Rig::new(SCOPE, |request| {
        connect_reply(request).unwrap_or_else(|| ok(numbers(&[7])))
    });
    for file in [rig.service_account(&key().private_pem), rig.authorized_user()] {
        let file = TempFile::new(&file.to_string());
        let before = rig.state.lock().unwrap().token_requests.len();
        let kit = Kit::connect(&rig.uri("bigquery://tablex-test/demo", &file)).expect("signed in");
        assert_eq!(kit.query("SELECT 7").expect("query").first(), "7");
        // The server forgets the token: a 401, one renewal, the same call again.
        rig.state.lock().unwrap().live.clear();
        assert_eq!(kit.query("SELECT 7").expect("after a 401").first(), "7");
        assert_eq!(rig.state.lock().unwrap().token_requests.len() - before, 2);
    }
    let state = rig.state.lock().unwrap();
    assert!(state.api_requests.iter().all(|request| request.headers["authorization"].starts_with("Bearer ya29.test-token-")));
}

#[test]
fn a_cancel_while_the_token_server_is_waited_for_sends_no_write() {
    let rig = Rig::new(SCOPE, |request| connect_reply(request).unwrap_or_else(|| ok(done(json!({})))));
    rig.state.lock().unwrap().lifetime = 2;
    let file = TempFile::new(&rig.authorized_user().to_string());
    let kit = Kit::connect(&rig.uri("bigquery://tablex-test/demo", &file)).expect("signed in");
    let connects = rig.state.lock().unwrap().api_requests.len();
    // The token is due for renewal, and the sign-in server is slow about it.
    std::thread::sleep(Duration::from_millis(1700));
    rig.state.lock().unwrap().delay = Duration::from_secs(3);
    let operation = kit.operation();
    let error = std::thread::scope(|scope| {
        let kit = &kit;
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            kit.cancel(operation);
        });
        kit.request(operation, json!({"payload": {"sql": "UPDATE t SET a = 1 WHERE b"}})).expect_err("cancelled")
    });
    assert_eq!((error["code"].as_str(), error["message"].as_str()), (Some("query.cancelled"), Some("operation cancelled; nothing was sent")));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(rig.state.lock().unwrap().api_requests.len(), connects);
}

#[test]
fn connect_says_what_is_wrong() {
    let server = serve(|request| match request.path.as_str() {
        "/bigquery/v2/projects/p/datasets/nope" => refused(404, "notFound", "Not found: Dataset p:nope"),
        _ => refused(403, "accessDenied", "Access Denied: Project p"),
    });
    let error = |path: &str| {
        let error = Kit::connect(&format!("bigquery://{path}?endpoint={}", server.url)).err().expect("refused");
        assert_eq!(error["code"], "connect.failed", "{error}");
        error["message"].as_str().unwrap().to_owned()
    };
    assert!(error("p/nope").starts_with("no such dataset: p.nope."), "{}", error("p/nope"));
    assert_eq!(error("p"), "permission denied: Access Denied: Project p");
}

#[test]
fn the_other_projects_of_the_address_are_listed_and_only_read() {
    let (kit, calls, _server) = connect_with("&projects=public-data,example.com:app", |call, _| match call.path.split('?').next().unwrap() {
        "projects/public-data/datasets" => ok(json!({"datasets": [{"datasetReference": {"datasetId": "demo"}}]})),
        "projects/public-data/datasets/demo/tables" => ok(json!({"tables": [{"tableReference": {"tableId": "items"}, "type": "TABLE"}]})),
        "projects/public-data/datasets/demo/tables/items" => ok(items()),
        "projects/public-data/datasets/demo/routines/f" => ok(json!({"routineType": "SCALAR_FUNCTION", "language": "SQL", "definitionBody": "1"})),
        other => panic!("{other}"),
    });
    assert_eq!(shown(&navigate(&kit, json!({}))), ["database tablex-test", "database public-data", "database example.com:app"]);
    let at = json!({"database": "public-data", "schema": "demo"});
    let datasets = navigate(&kit, json!({"database": "public-data"}));
    assert_eq!((datasets["nodes"][0]["payload"].clone(), &datasets["nodes"][0]["id"]), (at.clone(), &json!("schema:public-data:demo")));
    let tables = navigate(&kit, at.clone());
    assert_eq!(tables["nodes"][0]["payload"], json!({"database": "public-data", "schema": "demo", "object": "items"}));
    let mut table = at.clone();
    table["object"] = "items".into();
    assert_eq!(shown(&navigate(&kit, table.clone())).len(), 4);

    let described = kit.describe(table.clone()).expect("describe");
    assert_eq!((&described["insert_rows"], &described["change_rows"]), (&json!(false), &json!(false)));
    assert!(described["change_rows_reason"].as_str().unwrap().contains("only reads"), "{described}");
    assert!(described["ddl"].as_str().unwrap().contains("`public-data`.`demo`.`items`"), "{described}");
    let source = kit.describe(json!({"database": "public-data", "schema": "demo", "kind": "function", "name": "f"})).expect("source");
    assert!(source["source"].as_str().unwrap().contains("`public-data`.`demo`.`f`"), "{source}");
    // The dataset of the address is not one of the other project's.
    let error = kit.describe(json!({"database": "public-data", "object": "items"})).expect_err("no dataset");
    assert_eq!(error["code"], "describe.bad_request", "{error}");

    let before = calls.lock().unwrap().len();
    let delete = change("delete", json!({"tenant": 1, "id": 2}), json!({}));
    let error = kit.mutate_in(Some("public-data"), "delete", "items", Some("demo"), delete).expect_err("read only");
    assert_eq!(error["code"], "mutation.unsupported", "{error}");
    assert_eq!(calls.lock().unwrap().len(), before, "nothing was sent");
}
