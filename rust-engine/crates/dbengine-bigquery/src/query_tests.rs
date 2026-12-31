//! Queries, writes, scripts and estimates against a scripted BigQuery: what is sent, and what each way a reply can go
//! wrong becomes.

use crate::testing::*;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn run(kit: &Kit, sql: &str, payload: Value) -> Result<Grid, Value> {
    let mut full = json!({ "sql": sql });
    full.as_object_mut().unwrap().extend(payload.as_object().unwrap().clone());
    kit.request(kit.operation(), json!({ "payload": full }))
}

/// Waits for a call a thread of its own makes.
fn wait_for(calls: &Calls, verb: &str) -> Sent {
    let started = Instant::now();
    while !verbs(calls).contains(&verb) {
        assert!(started.elapsed() < Duration::from_secs(5), "no {verb}: {:?}", verbs(calls));
        std::thread::sleep(Duration::from_millis(10));
    }
    sent(calls, verb, 0)
}

#[test]
fn a_query_is_a_jobs_query_limited_to_the_rows_of_one_run() {
    let (kit, calls, _server) = connect_with("&location=EU&max_bytes_billed=5000", |_, _| ok(numbers(&[1, 2, 3])));
    let grid = kit
        .request(kit.operation(), json!({"limit": 2, "database": "tablex-test",
            "payload": {"sql": "SELECT n FROM t ORDER BY n -- all;", "schema": "other"}}))
        .expect("page");
    assert_eq!(grid.rows, vec![vec![Some("1".into())], vec![Some("2".into())]]);
    assert_eq!(grid.page["flags"]["truncated"], true);
    assert_eq!((grid.names(), grid.types()), (vec!["n"], vec!["INT64"]));
    let body = sent(&calls, "query", 0).body;
    assert_eq!(body["query"], "SELECT n FROM t ORDER BY n -- all;\nLIMIT 50003");
    assert_eq!(body["useLegacySql"], false);
    assert_eq!(body["requestId"].as_str().map(str::len), Some(32));
    assert_eq!(body["defaultDataset"], json!({"projectId": "tablex-test", "datasetId": "other"}));
    assert_eq!((body["location"].as_str(), body["maximumBytesBilled"].as_str()), (Some("EU"), Some("5000")));
    assert_eq!(body["formatOptions"], json!({"useInt64Timestamp": true}));
    assert_eq!(body["maxResults"], 3);
    assert_eq!(verbs(&calls), ["query"]);
}

/// `rows` rows from the one numbered `from`, as a page of job `j1`.
fn window(from: u64, rows: u64) -> Value {
    let found: Vec<u64> = (from..from + rows).collect();
    numbers(&found)
}

#[test]
fn later_pages_are_read_from_the_result_and_the_query_runs_once() {
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "query" => ok(window(0, 3)),
        "results" => {
            let from = call.path.split("startIndex=").nth(1).and_then(|rest| rest.split('&').next()).unwrap().parse().unwrap();
            ok(window(from, 3))
        }
        "insert" => ok(done(json!({"statementType": "INSERT", "numDmlAffectedRows": "1"}))),
        other => panic!("{other}"),
    });
    let sql = "SELECT n FROM t ORDER BY n";
    let first = |grid: Grid| (grid.first().to_owned(), grid.page["flags"]["truncated"].as_bool());
    assert_eq!(first(kit.page(sql, 0, 2).expect("0")), ("0".into(), Some(true)));
    assert_eq!(first(kit.page(sql, 2, 2).expect("2")), ("2".into(), Some(true)));
    assert_eq!(first(kit.page(sql, 40, 2).expect("40")), ("40".into(), Some(true)));
    assert_eq!(verbs(&calls), ["query", "results", "results"]);
    assert_eq!(
        sent(&calls, "results", 1).path,
        "queries/j1?location=EU&timeoutMs=10000&maxResults=3&formatOptions.useInt64Timestamp=true&startIndex=40"
    );
    // A page at offset 0 is a refresh.
    kit.page(sql, 0, 2).expect("again");
    assert_eq!(verbs(&calls).len(), 4);
    assert_eq!(verbs(&calls)[3], "query");
    // A write on the connection: what was read is stale, and the next page runs the query again, its skipped rows unsent.
    kit.query("INSERT t (n) VALUES (9)").expect("write");
    assert_eq!(first(kit.page(sql, 2, 2).expect("after a write")), ("2".into(), Some(true)));
    assert_eq!(verbs(&calls)[4..], ["insert", "query", "results"]);
    assert_eq!(sent(&calls, "query", 2).body["maxResults"], 0);
    // Another default dataset makes it another query.
    kit.request(kit.operation(), json!({"offset": 2, "limit": 2, "payload": {"sql": sql, "schema": "other"}})).expect("other");
    assert_eq!(verbs(&calls)[7..], ["query", "results"]);
}

#[test]
fn a_page_past_the_rows_of_a_run_runs_the_next_ones() {
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "query" => ok(window(0, 3)),
        _ => ok(window(7, 3)),
    });
    let sql = "SELECT n FROM t ORDER BY n";
    kit.page(sql, 0, 2).expect("0");
    // The last page that starts in the first run is whole.
    kit.page(sql, 49_999, 2).expect("49999");
    assert_eq!(verbs(&calls), ["query", "results"]);
    kit.page(sql, 50_002, 2).expect("50002");
    kit.page(sql, 50_000, 2).expect("back");
    kit.page(sql, 40, 2).expect("and in the first run");
    assert_eq!(verbs(&calls)[2..], ["query", "results", "results", "results"]);
    assert_eq!(sent(&calls, "query", 1).body["query"], "SELECT n FROM t ORDER BY n\nLIMIT 50003 OFFSET 50000");
    assert!(sent(&calls, "results", 1).path.ends_with("&startIndex=2"));
    // A text with a limit of its own is sent as written, and runs once.
    let (kit, calls, _server) = connect(|_, _| ok(window(0, 3)));
    let sql = "SELECT n FROM t LIMIT 200000";
    kit.page(sql, 0, 2).expect("0");
    kit.page(sql, 120_000, 2).expect("120000");
    assert_eq!((verbs(&calls), sent(&calls, "query", 0).body["query"].as_str()), (vec!["query", "results"], Some(sql)));
}

#[test]
fn a_result_that_is_gone_is_run_again_once() {
    let (kit, calls, _server) = connect(|call, n| match (call.verb, n) {
        ("query", _) => ok(window(0, 3)),
        ("results", 0) => refused(404, "notFound", "Not found: job j1"),
        ("results", _) => ok(window(2, 2)),
        (other, _) => panic!("{other}"),
    });
    kit.page("SELECT n FROM t", 0, 2).expect("0");
    assert_eq!(kit.page("SELECT n FROM t", 2, 2).expect("2").first(), "2");
    assert_eq!(verbs(&calls), ["query", "results", "query", "results"]);
    // Any other refusal is the page's error: the query is not run for it.
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "query" => ok(window(0, 3)),
        _ => refused(403, "accessDenied", "no"),
    });
    kit.page("SELECT n FROM t", 0, 2).expect("0");
    assert_eq!(kit.page("SELECT n FROM t", 2, 2).expect_err("refused")["code"], "query.failed");
    assert_eq!(verbs(&calls), ["query", "results"]);
}

#[test]
fn a_result_too_large_to_answer_with_is_asked_for_a_page_at_a_time() {
    let (kit, calls, _server) = connect(|_, n| match n {
        0 => refused(400, "responseTooLarge", "Response too large to return"),
        _ => ok(window(2, 3)),
    });
    let grid = kit.page("SELECT n FROM t ORDER BY n", 2, 2).expect("page");
    assert_eq!((grid.first(), grid.page["flags"]["truncated"].as_bool()), ("2", Some(true)));
    assert_eq!(sent(&calls, "query", 1).body["query"], "SELECT n FROM t ORDER BY n\nLIMIT 3 OFFSET 2");
}

#[test]
fn the_address_dataset_is_the_default_without_one_in_the_request() {
    let (kit, calls, _server) = connect(|_, _| ok(numbers(&[1])));
    kit.query("SELECT 1").expect("query");
    let body = sent(&calls, "query", 0).body;
    assert_eq!(body["defaultDataset"]["datasetId"], "demo");
    assert!(body.get("maximumBytesBilled").is_none() && body.get("location").is_none(), "{body}");
    let error = kit.request(kit.operation(), json!({"database": "another", "payload": {"sql": "SELECT 1"}})).expect_err("refused");
    assert_eq!(error["code"], "query.unsupported");
}

#[test]
fn a_result_of_every_type_arrives_as_its_columns() {
    let fields = json!({"fields": [
        {"name": "i", "type": "INTEGER"}, {"name": "f", "type": "FLOAT"}, {"name": "n", "type": "NUMERIC"},
        {"name": "bn", "type": "BIGNUMERIC"}, {"name": "b", "type": "BOOLEAN"}, {"name": "s", "type": "STRING"},
        {"name": "y", "type": "BYTES"}, {"name": "d", "type": "DATE"}, {"name": "dt", "type": "DATETIME"},
        {"name": "t", "type": "TIME"}, {"name": "ts", "type": "TIMESTAMP"}, {"name": "iv", "type": "INTERVAL"},
        {"name": "g", "type": "GEOGRAPHY"}, {"name": "j", "type": "JSON"},
        {"name": "r", "type": "RANGE", "rangeElementType": {"type": "DATE"}},
        {"name": "a", "type": "INTEGER", "mode": "REPEATED"},
        {"name": "o", "type": "RECORD", "fields": [{"name": "x", "type": "INTEGER"}, {"name": "y", "type": "STRING", "mode": "REPEATED"}]},
    ]});
    let cells = [
        json!("9223372036854775807"), json!("NaN"), json!("1.000000001"), json!("2.00000000000000000000000000000000000001"),
        json!("true"), json!("é"), json!("AP8="), json!("2024-01-02"), json!("2024-01-02T03:04:05.123456"), json!("03:04:05"),
        json!("1704164645123456"), json!("0-0 1 0:0:0"), json!("POINT(1 2)"), json!("{\"a\":1}"),
        json!("[2024-01-01, UNBOUNDED)"), json!([{"v": "1"}, {"v": "2"}]), json!({"f": [{"v": "7"}, {"v": [{"v": "z"}]}]}),
    ];
    let nulls = vec![Value::Null; cells.len()];
    let reply = json!({"jobComplete": true, "jobReference": job_reference("j1"), "schema": fields, "rows": [row(&cells), row(&nulls)]});
    let (kit, _, _server) = connect(move |_, _| ok(reply.clone()));
    let grid = kit.query("SELECT * FROM t").expect("query");
    let shown: Vec<&str> = grid.rows[0].iter().map(|cell| cell.as_deref().unwrap()).collect();
    assert_eq!(
        shown,
        [
            "9223372036854775807", "NaN", "1.000000001", "2.00000000000000000000000000000000000001", "true", "é", "X'00FF'",
            "2024-01-02", "2024-01-02T03:04:05.123456", "03:04:05", "2024-01-02T03:04:05.123456Z", "0-0 1 0:0:0", "POINT(1 2)",
            "{\"a\":1}", "[2024-01-01, UNBOUNDED)", "[1,2]", "{\"x\":7,\"y\":[\"z\"]}",
        ]
    );
    assert!(grid.rows[1].iter().all(Option::is_none), "{:?}", grid.rows[1]);
    assert_eq!(
        grid.types(),
        [
            "INT64", "FLOAT64", "NUMERIC", "BIGNUMERIC", "BOOL", "STRING", "BYTES", "DATE", "DATETIME", "TIME", "TIMESTAMP",
            "INTERVAL", "GEOGRAPHY", "JSON", "RANGE<DATE>", "ARRAY<INT64>", "STRUCT<x INT64, y ARRAY<STRING>> (read-only)",
        ]
    );
}

#[test]
fn a_job_still_running_is_waited_for_and_its_pages_followed() {
    let (kit, calls, _server) = connect(|call, n| match call.verb {
        "query" => ok(json!({"jobComplete": false, "jobReference": job_reference("j 1")})),
        "results" => ok(match n {
            0 => json!({"jobComplete": false, "jobReference": job_reference("j 1")}),
            1 => json!({"jobComplete": true, "schema": schema(&[("n", "INTEGER")]), "rows": []}),
            2 => json!({"jobComplete": true, "schema": schema(&[("n", "INTEGER")]), "rows": [row(&[json!("2")])], "pageToken": "a+b"}),
            _ => json!({"jobComplete": true, "schema": schema(&[("n", "INTEGER")]), "rows": [row(&[json!("3")])]}),
        }),
        other => panic!("{other}"),
    });
    let grid = kit.page("SELECT n FROM t LIMIT 100", 1, 10).expect("page");
    assert_eq!(grid.rows, vec![vec![Some("2".into())], vec![Some("3".into())]]);
    assert_eq!(grid.page["flags"]["truncated"], false);
    assert_eq!(sent(&calls, "query", 0).body["query"], "SELECT n FROM t LIMIT 100");
    let asked = "queries/j%201?location=EU&timeoutMs=10000&maxResults=11&formatOptions.useInt64Timestamp=true";
    assert_eq!(sent(&calls, "results", 2).path, format!("{asked}&startIndex=1"));
    assert_eq!(sent(&calls, "results", 3).path, format!("{asked}&pageToken=a%2Bb"));
}

#[test]
fn a_full_page_asks_for_no_more_and_a_run_to_its_end_sends_the_text_as_written() {
    let mut first = numbers(&[1, 2]);
    first["pageToken"] = "more".into();
    let (kit, calls, _server) = connect(move |_, _| ok(first.clone()));
    let grid = kit.request(kit.operation(), json!({"limit": 2, "payload": {"sql": "SELECT n FROM t", "run_to_end": true}})).expect("run");
    assert_eq!(grid.rows.len(), 2);
    let grid = kit.request(kit.operation(), json!({"limit": 1, "payload": {"sql": "SELECT n FROM t", "run_to_end": true}})).expect("run");
    assert_eq!((grid.rows.len(), grid.page["flags"]["truncated"].as_bool()), (1, Some(false)));
    assert_eq!(sent(&calls, "query", 1).body["query"], "SELECT n FROM t");
    let refused = kit.request(kit.operation(), json!({"offset": 1, "payload": {"sql": "SELECT n FROM t", "run_to_end": true}})).expect_err("refused");
    assert_eq!(refused["code"], "query.not_pageable");
    assert_eq!(verbs(&calls), ["query", "query"]);
    // A token that leads back to itself does not loop.
    let error = run(&kit, "SELECT n FROM t", json!({})).expect_err("looping");
    assert_eq!(error["message"], "the server's result does not move on");
}

#[test]
fn a_read_is_sent_again_with_the_same_id_when_the_server_says_to() {
    let (kit, calls, _server) = connect(|_, n| match n {
        0 => refused(503, "backendError", "try later"),
        1 => refused(429, "rateLimitExceeded", "slow down"),
        _ => ok(numbers(&[1])),
    });
    assert_eq!(kit.query("SELECT 1").expect("third time").first(), "1");
    let ids: Vec<Value> = (0..3).map(|n| sent(&calls, "query", n).body["requestId"].clone()).collect();
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");

    let (kit, calls, _server) = connect(|_, _| refused(500, "internalError", "broken"));
    let error = kit.query("SELECT 1").expect_err("bounded");
    assert_eq!((error["code"].as_str(), error["retryable"].as_bool()), (Some("query.failed"), Some(true)), "{error}");
    assert_eq!(verbs(&calls).len(), 4);

    let (kit, calls, _server) = connect(|_, _| refused(400, "invalidQuery", "Syntax error at [1:1]"));
    let error = kit.query("SELEC 1").expect_err("refused");
    assert_eq!(error["message"], "Syntax error at [1:1] (invalidQuery)");
    assert_eq!(verbs(&calls).len(), 1);
}

#[test]
fn a_broken_reply_is_never_a_shorter_result() {
    for reply in [
        lost(),
        ok(json!({"jobComplete": true, "jobReference": job_reference("j1"), "schema": schema(&[("a", "STRING"), ("b", "STRING")]), "rows": [row(&[json!("one")])]})),
        ok(json!({"jobComplete": false})),
    ] {
        let (kit, _, _server) = connect(move |_, _| reply.clone());
        let error = kit.query("SELECT n FROM t").expect_err("not a result");
        assert!(matches!(error["code"].as_str(), Some("query.failed" | "query.interrupted")), "{error}");
    }
    let (kit, _, _server) = connect(|call, _| match call.verb {
        "query" => ok(json!({"jobComplete": false, "jobReference": job_reference("j1")})),
        _ => refused(400, "stopped", "Job execution was cancelled"),
    });
    let error = kit.query("SELECT 1").expect_err("stopped by another");
    assert_eq!((error["code"].as_str(), error["retryable"].as_bool()), (Some("query.interrupted"), Some(true)), "{error}");
}

/// Cancels `sql` after `after` and returns the error, which must come at once.
fn cancelled(kit: &Kit, sql: &str, after: Duration) -> Value {
    let operation = kit.operation();
    let started = Instant::now();
    let error = std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(after);
            kit.cancel(operation);
        });
        kit.request(operation, json!({"payload": {"sql": sql}})).expect_err("cancelled")
    });
    assert!(started.elapsed() < after + Duration::from_secs(1), "{:?}", started.elapsed());
    error
}

#[test]
fn a_cancel_stops_the_job_and_does_not_wait_for_the_server() {
    // While the result is waited for.
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "query" => ok(json!({"jobComplete": false, "jobReference": job_reference("j1")})),
        _ => silent(),
    });
    let error = cancelled(&kit, "SELECT 1", Duration::from_millis(300));
    assert_eq!(error["code"], "query.cancelled", "{error}");
    assert_eq!(wait_for(&calls, "cancel").path, "jobs/j1/cancel?location=EU");

    // Before the server has even named the job: it is stopped once it does.
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "query" => {
            std::thread::sleep(Duration::from_millis(1500));
            ok(json!({"jobComplete": false, "jobReference": job_reference("late")}))
        }
        _ => ok(json!({})),
    });
    let error = cancelled(&kit, "SELECT 1", Duration::from_millis(200));
    assert_eq!(error["code"], "query.cancelled", "{error}");
    assert_eq!(wait_for(&calls, "cancel").path, "jobs/late/cancel?location=EU");

    // A cancel of a server that answers no cancel either still returns.
    let (kit, _, _server) = connect(|_, _| silent());
    assert_eq!(cancelled(&kit, "SELECT 1", Duration::from_millis(200))["code"], "query.cancelled");
}

#[test]
fn a_write_is_a_job_of_an_id_chosen_here() {
    let (kit, calls, _server) = connect_with("&location=EU&max_bytes_billed=9", |call, n| match call.verb {
        "insert" => ok(json!({"jobReference": call.body["jobReference"], "status": {"state": "RUNNING"}})),
        "job" if n == 0 => ok(json!({"status": {"state": "RUNNING"}})),
        "job" => ok(done(json!({"statementType": "UPDATE", "numDmlAffectedRows": "3"}))),
        other => panic!("{other}"),
    });
    let grid = kit.query("UPDATE t SET a = 1 WHERE b;").expect("update");
    assert_eq!(grid.page["total_count"], 3);
    let insert = sent(&calls, "insert", 0).body;
    let id = insert["jobReference"]["jobId"].as_str().unwrap().to_owned();
    assert!(id.starts_with("tablex_") && id.len() == 39, "{id}");
    assert_eq!(insert["jobReference"]["location"], "EU");
    assert_eq!(
        insert["configuration"]["query"],
        json!({"query": "UPDATE t SET a = 1 WHERE b", "useLegacySql": false, "maximumBytesBilled": "9",
            "defaultDataset": {"projectId": "tablex-test", "datasetId": "demo"}})
    );
    assert_eq!(sent(&calls, "job", 0).path, format!("jobs/{id}?location=EU"));
}

#[test]
fn a_write_the_server_refused_failed_and_is_looked_for_no_further() {
    let (kit, calls, _server) = connect(|_, _| refused(400, "invalidQuery", "Unrecognized name: x"));
    let error = kit.query("UPDATE t SET a = x WHERE b").expect_err("failed");
    assert_eq!((error["code"].as_str(), error["retryable"].as_bool()), (Some("query.failed"), Some(false)), "{error}");
    assert_eq!(verbs(&calls), ["insert"]);
    // Refused for load: nothing ran, and it is not sent again.
    let (kit, calls, _server) = connect(|_, _| refused(429, "rateLimitExceeded", "slow down"));
    assert_eq!(kit.query("UPDATE t SET a = 1 WHERE b").expect_err("failed")["code"], "query.failed");
    assert_eq!(verbs(&calls), ["insert"]);
    // Failed as a job.
    let (kit, _, _server) = connect(|_, _| ok(failed("invalidQuery", "Division by zero")));
    let error = kit.query("UPDATE t SET a = 1 / 0 WHERE b").expect_err("failed");
    assert_eq!(error["message"], "Division by zero (invalidQuery)");
}

#[test]
fn a_write_without_an_answer_is_looked_up_and_never_sent_again() {
    // It is there under its id, and ran.
    for reply in [lost(), refused(503, "backendError", "try later")] {
        let (kit, calls, _server) = connect(move |call, _| match call.verb {
            "insert" => reply.clone(),
            "job" => ok(done(json!({"statementType": "INSERT", "numDmlAffectedRows": "1"}))),
            other => panic!("{other}"),
        });
        assert_eq!(kit.query("INSERT t (a) VALUES (1)").expect("found").page["total_count"], 1);
        assert_eq!(verbs(&calls), ["insert", "job"]);
    }
    // It cannot be found, or read.
    for lookup in [refused(404, "notFound", "no job"), lost()] {
        let (kit, calls, _server) = connect(move |call, _| match call.verb {
            "insert" => lost(),
            "job" => lookup.clone(),
            other => panic!("{other}"),
        });
        let error = kit.query("INSERT t (a) VALUES (1)").expect_err("unknown");
        assert_eq!((error["code"].as_str(), error["retryable"].as_bool()), (Some("query.commit_unknown"), Some(false)), "{error}");
        assert!(error["message"].as_str().unwrap().contains("tablex_"), "{error}");
        assert_eq!(verbs(&calls).iter().filter(|verb| **verb == "insert").count(), 1);
    }
    // Taken, then the job can no longer be read.
    let (kit, _, _server) = connect(|call, _| match call.verb {
        "insert" => ok(json!({"jobReference": call.body["jobReference"], "status": {"state": "RUNNING"}})),
        _ => refused(403, "accessDenied", "no"),
    });
    assert_eq!(kit.query("INSERT t (a) VALUES (1)").expect_err("unknown")["code"], "query.commit_unknown");
}

#[test]
fn a_cancelled_write_is_stopped_and_not_said_to_have_changed_nothing() {
    // While it runs.
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "insert" => ok(json!({"jobReference": call.body["jobReference"], "status": {"state": "RUNNING"}})),
        "job" => ok(json!({"status": {"state": "RUNNING"}})),
        _ => ok(json!({})),
    });
    let error = cancelled(&kit, "UPDATE t SET a = 1 WHERE b", Duration::from_millis(300));
    assert_eq!(error["code"], "query.commit_unknown", "{error}");
    let id = sent(&calls, "insert", 0).body["jobReference"]["jobId"].as_str().unwrap().to_owned();
    assert_eq!(wait_for(&calls, "cancel").path, format!("jobs/{id}/cancel"));
    // While it is being sent: stopped once the server has it.
    let (kit, calls, _server) = connect(|call, _| {
        if call.verb == "insert" {
            std::thread::sleep(Duration::from_millis(1500));
        }
        ok(json!({}))
    });
    let error = cancelled(&kit, "UPDATE t SET a = 1 WHERE b", Duration::from_millis(200));
    assert_eq!(error["code"], "query.commit_unknown", "{error}");
    let id = sent(&calls, "insert", 0).body["jobReference"]["jobId"].as_str().unwrap().to_owned();
    assert_eq!(wait_for(&calls, "cancel").path, format!("jobs/{id}/cancel"));
}

/// A script job with three statements: two that write and two `SELECT`s, the later one of the same millisecond.
fn scripted(call: &Sent) -> Response {
    let child = |id: &str, at: &str, kind: &str, rows: &str| {
        json!({"jobReference": job_reference(id), "statistics": {"creationTime": at, "parentJobId": "w1",
            "query": {"statementType": kind, "numDmlAffectedRows": rows}}})
    };
    match call.verb {
        "insert" => {
            let mut job = done(json!({"statementType": "SCRIPT"}));
            job["statistics"]["numChildJobs"] = "4".into();
            ok(job)
        }
        "children" if !call.path.contains("pageToken") => ok(json!({"jobs": [child("script_2", "7", "SELECT", "0"), child("script_1", "6", "UPDATE", "2")], "nextPageToken": "n"})),
        "children" => ok(json!({"jobs": [child("script_10", "7", "SELECT", "0"), child("script_0", "5", "INSERT", "1")]})),
        "results" => {
            let mut reply = numbers(&[10]);
            assert!(call.path.starts_with("queries/script_10?"), "{}", call.path);
            reply["jobReference"] = job_reference("script_10");
            ok(reply)
        }
        other => panic!("{other}"),
    }
}

#[test]
fn a_script_is_one_job_and_shows_its_last_select() {
    let (kit, calls, _server) = connect(|call, _| scripted(call));
    let sql = "INSERT t (a) VALUES (1);\nUPDATE t SET a = 2 WHERE b;\nSELECT 1 AS n;\nSELECT 10 AS n;";
    let grid = kit.query(sql).expect("script");
    assert_eq!(grid.first(), "10");
    assert_eq!(sent(&calls, "insert", 0).body["configuration"]["query"]["query"], sql);
    assert!(sent(&calls, "children", 0).path.starts_with("jobs?parentJobId=w1&projection=full&maxResults=1000"));
    assert_eq!(verbs(&calls), ["insert", "children", "children", "results"]);
    let error = kit.page(sql, 1, 1).expect_err("not pageable");
    assert_eq!(error["code"], "query.not_pageable");

    // Without a `SELECT`, the rows the statements changed.
    let (kit, _, _server) = connect(|call, _| match call.verb {
        "children" => ok(json!({"jobs": [
            {"jobReference": job_reference("s_0"), "statistics": {"query": {"statementType": "INSERT", "numDmlAffectedRows": "1"}}},
            {"jobReference": job_reference("s_1"), "statistics": {"query": {"statementType": "DELETE", "numDmlAffectedRows": "4"}}},
        ]})),
        _ => scripted(call),
    });
    assert_eq!(kit.query("INSERT t (a) VALUES (1); DELETE t WHERE a = 1").expect("writes").page["total_count"], 5);
}

#[test]
fn a_script_of_reads_asks_its_jobs_for_the_last_result() {
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "query" => ok(numbers(&[1])),
        "job" => {
            let mut job = done(json!({"statementType": "SCRIPT"}));
            job["statistics"]["numChildJobs"] = "1".into();
            ok(job)
        }
        "children" => ok(json!({"jobs": [{"jobReference": job_reference("s_0"), "statistics": {"query": {"statementType": "SELECT"}}}]})),
        "results" => ok(numbers(&[2])),
        other => panic!("{other}"),
    });
    assert_eq!(kit.query("SELECT 1; SELECT 2").expect("script").first(), "2");
    assert_eq!(sent(&calls, "query", 0).body["query"], "SELECT 1; SELECT 2");
    assert_eq!(verbs(&calls), ["query", "job", "children", "results"]);
}

#[test]
fn what_is_refused_is_refused_before_anything_is_sent() {
    let (kit, calls, _server) = connect(|_, _| panic!("nothing is sent"));
    for (sql, payload, code) in [
        ("DELETE FROM t WHERE id = 1", json!({"read_only": true}), "query.read_only_violation"),
        ("SELECT 1; INSERT t (a) VALUES (1)", json!({"read_only": true}), "query.read_only_violation"),
        ("BEGIN TRANSACTION", json!({"read_only": true}), "query.read_only_violation"),
        ("CALL d.p()", json!({"read_only": true}), "query.read_only_violation"),
        ("DROP TABLE t", json!({}), "query.confirmation_required"),
        ("DELETE FROM t WHERE true", json!({}), "query.confirmation_required"),
        ("BEGIN TRUNCATE TABLE t; END", json!({}), "query.confirmation_required"),
        ("SELECT 'a", json!({}), "query.failed"),
        ("BEGIN", json!({}), "query.unsupported"),
        ("BEGIN TRANSACTION;", json!({}), "query.unsupported"),
        ("COMMIT TRANSACTION", json!({}), "query.unsupported"),
        ("ROLLBACK", json!({}), "query.unsupported"),
        ("BEGIN TRANSACTION; UPDATE t SET a = 1 WHERE b = 2", json!({}), "query.unsupported"),
        ("CALL d.p()", json!({}), "query.confirmation_required"),
        ("CREATE OR REPLACE TABLE d.t AS SELECT 1", json!({}), "query.confirmation_required"),
        ("  ;  ", json!({}), "query.bad_request"),
    ] {
        assert_eq!(run(&kit, sql, payload).expect_err(sql)["code"], code, "{sql}");
    }
    let error = kit.request(kit.operation(), json!({"kind": "mongo_find", "payload": {"sql": "SELECT 1"}})).expect_err("kind");
    assert_eq!(error["code"], "query.unsupported");
    assert!(verbs(&calls).is_empty());
}

#[test]
fn a_read_only_run_needs_bigquery_to_call_the_text_a_select() {
    for kind in [json!("INSERT"), json!("SCRIPT"), Value::Null] {
        let reply = done(json!({ "statementType": kind }));
        let (kit, calls, _server) = connect(move |call, _| match call.verb {
            "dry" => ok(reply.clone()),
            other => panic!("{other} after the dry run refused"),
        });
        let error = run(&kit, "SELECT f()", json!({"read_only": true})).expect_err("refused");
        assert_eq!(error["code"], "query.read_only_violation", "{error}");
        assert_eq!(verbs(&calls), ["dry"]);
    }
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "dry" => ok(done(json!({"statementType": "SELECT"}))),
        _ => ok(numbers(&[1])),
    });
    assert_eq!(run(&kit, "SELECT n FROM t", json!({"read_only": true})).expect("a read").first(), "1");
    assert_eq!(verbs(&calls), ["dry", "query"]);
    // Several `SELECT`s: each is dry-run.
    let (scripts, seen, _script_server) = connect(|call, _| match call.verb {
        "dry" => ok(done(json!({"statementType": "SELECT"}))),
        "query" => ok(numbers(&[2])),
        _ => ok(done(json!({"statementType": "SCRIPT"}))),
    });
    assert_eq!(run(&scripts, "SELECT 1; SELECT 2", json!({"read_only": true})).expect("reads").first(), "2");
    assert_eq!(verbs(&seen), ["dry", "dry", "query", "job"]);
    assert_eq!(sent(&seen, "dry", 1).body["configuration"]["query"]["query"], "SELECT 2");
    // What is judged is what is sent, less the limit of the run.
    let dry = sent(&calls, "dry", 0).body;
    assert_eq!(dry["configuration"]["dryRun"], true);
    assert_eq!(dry["configuration"]["query"]["query"], "SELECT n FROM t");
    assert_eq!(sent(&calls, "query", 0).body["query"], "SELECT n FROM t\nLIMIT 50201");
}

#[test]
fn an_estimate_is_a_dry_run_and_nothing_else() {
    let estimate = |kit: &Kit, sql: &str| kit.request(kit.operation(), json!({"kind": "sql_estimate", "payload": {"sql": sql}}));
    let (kit, calls, _server) = connect(|_, n| {
        ok(done(match n {
            0 => json!({"statementType": "DELETE", "totalBytesProcessed": "10485760", "totalBytesProcessedAccuracy": "UPPER_BOUND"}),
            _ => json!({"statementType": "SELECT"}),
        }))
    });
    // Also of a statement that would ask first: it does not run.
    let grid = estimate(&kit, "DELETE FROM t WHERE true").expect("estimate");
    assert_eq!((grid.names(), grid.types()), (vec!["bytes", "accuracy", "statement_type"], vec!["INT64", "STRING", "STRING"]));
    assert_eq!(grid.rows, [[Some("10485760".to_owned()), Some("UPPER_BOUND".into()), Some("DELETE".into())]]);
    let grid = estimate(&kit, "SELECT 1").expect("estimate");
    assert_eq!(grid.rows, [[None, Some("UNKNOWN".to_owned()), Some("SELECT".into())]]);
    assert_eq!(verbs(&calls), ["dry", "dry"]);

    let (kit, _, _server) = connect(|_, _| refused(400, "invalidQuery", "Table not found: d.t"));
    let error = estimate(&kit, "SELECT * FROM d.t").expect_err("no table");
    assert_eq!(error["code"], "query.failed", "{error}");
}

#[test]
fn a_limit_on_billed_bytes_says_where_it_comes_from() {
    let (kit, _, _server) = connect_with("&max_bytes_billed=1", |_, _| refused(400, "bytesBilledLimitExceeded", "Query exceeded limit for bytes billed: 1."));
    let error = kit.query("SELECT * FROM t").expect_err("over");
    assert!(error["message"].as_str().unwrap().contains("`max_bytes_billed`"), "{error}");
}

#[test]
fn a_script_whose_statements_cannot_be_listed_says_it_ran() {
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "children" => refused(403, "accessDenied", "no bigquery.jobs.list"),
        _ => scripted(call),
    });
    let error = kit.query("INSERT t (a) VALUES (1); SELECT 1").expect_err("no list");
    assert!(error["message"].as_str().unwrap().starts_with("the statement ran and its changes are applied"), "{error}");
    assert_eq!(verbs(&calls), ["insert", "children"]);
}

#[test]
fn a_dry_run_carries_no_limit_on_billed_bytes() {
    let (kit, calls, _server) = connect_with("&max_bytes_billed=1", |_, _| ok(done(json!({"statementType": "SELECT", "totalBytesProcessed": "99"}))));
    let grid = kit.request(kit.operation(), json!({"kind": "sql_estimate", "payload": {"sql": "SELECT * FROM t"}})).expect("estimate");
    assert_eq!(grid.first(), "99");
    assert!(sent(&calls, "dry", 0).body["configuration"]["query"].get("maximumBytesBilled").is_none());
}

#[test]
fn rows_of_a_rolled_back_transaction_are_not_counted() {
    let child = |id: &str, kind: &str, rows: &str| {
        json!({"jobReference": job_reference(id), "statistics": {"query": {"statementType": kind, "numDmlAffectedRows": rows}}})
    };
    let children = json!([
        child("s_0", "INSERT", "1"),
        child("s_1", "BEGIN_TRANSACTION", "0"), child("s_2", "UPDATE", "7"), child("s_3", "ROLLBACK_TRANSACTION", "0"),
        child("s_4", "BEGIN_TRANSACTION", "0"), child("s_5", "DELETE", "2"), child("s_6", "COMMIT_TRANSACTION", "0"),
        child("s_10", "BEGIN_TRANSACTION", "0"), child("s_11", "DELETE", "40"),
    ]);
    let (kit, _, _server) = connect(move |call, _| match call.verb {
        "insert" => {
            let mut job = done(json!({"statementType": "SCRIPT"}));
            job["statistics"]["numChildJobs"] = "9".into();
            ok(job)
        }
        _ => ok(json!({ "jobs": children })),
    });
    let sql = "BEGIN TRANSACTION; UPDATE t SET a = 1 WHERE b = 2; ROLLBACK; BEGIN TRANSACTION; DELETE t WHERE a = 1; COMMIT";
    assert_eq!(kit.query(sql).expect("script").page["total_count"], 3);
}

#[test]
fn a_select_that_worked_out_an_expression_is_not_the_scripts_result() {
    let child = |id: &str, at: &str, evaluation: &str| {
        json!({"jobReference": job_reference(id), "statistics": {"creationTime": at,
            "scriptStatistics": {"evaluationKind": evaluation}, "query": {"statementType": "SELECT"}}})
    };
    let children = json!([child("s_1", "1", "STATEMENT"), child("s_2", "2", "EXPRESSION")]);
    let (kit, calls, _server) = connect(move |call, _| match call.verb {
        "insert" => {
            let mut job = done(json!({"statementType": "SCRIPT"}));
            job["statistics"]["numChildJobs"] = "2".into();
            ok(job)
        }
        "children" => ok(json!({ "jobs": children })),
        _ => ok(numbers(&[5])),
    });
    assert_eq!(kit.query("SELECT 5; IF x THEN SET y = 1; END IF").expect("script").first(), "5");
    assert!(sent(&calls, "results", 0).path.starts_with("queries/s_1?"));
}

#[test]
fn a_write_job_stopped_from_outside_may_have_committed() {
    let stopped = |started: bool| {
        let mut job = failed("stopped", "Job execution was cancelled");
        if started {
            job["statistics"]["startTime"] = "5".into();
        }
        job
    };
    for (started, code) in [(true, "query.commit_unknown"), (false, "query.interrupted")] {
        let job = stopped(started);
        let (kit, calls, _server) = connect(move |_, _| ok(job.clone()));
        let error = kit.query("UPDATE t SET a = 1 WHERE b").expect_err("stopped");
        assert_eq!(error["code"], code, "{error}");
        assert_eq!(verbs(&calls), ["insert"]);
    }
}

#[test]
fn a_status_look_whose_reply_is_lost_is_made_again_and_a_read_given_up_is_cancelled() {
    // A write: the job is known, so the look is repeated.
    let (kit, calls, _server) = connect(|call, n| match (call.verb, n) {
        ("insert", _) => ok(json!({"jobReference": call.body["jobReference"], "status": {"state": "RUNNING"}})),
        ("job", 0 | 1) => lost(),
        ("job", _) => ok(done(json!({"statementType": "UPDATE", "numDmlAffectedRows": "2"}))),
        (other, _) => panic!("{other}"),
    });
    assert_eq!(kit.query("UPDATE t SET a = 1 WHERE b").expect("found").page["total_count"], 2);
    assert_eq!(verbs(&calls), ["insert", "job", "job", "job"]);
    // A read: the same, and past the time for it the job is told to stop.
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "query" => ok(json!({"jobComplete": false, "jobReference": job_reference("j1")})),
        "results" => lost(),
        _ => ok(json!({})),
    });
    let error = kit.query("SELECT 1").expect_err("given up");
    assert_eq!(error["code"], "query.interrupted", "{error}");
    assert_eq!(wait_for(&calls, "cancel").path, "jobs/j1/cancel?location=EU");
    let looks = verbs(&calls).iter().filter(|verb| **verb == "results").count();
    assert!(looks > 1, "{looks}");
}

#[test]
fn a_job_that_is_there_under_the_id_is_looked_up() {
    let (kit, calls, _server) = connect(|call, _| match call.verb {
        "insert" => refused(409, "duplicate", "Already Exists: Job"),
        "job" => ok(done(json!({"statementType": "INSERT", "numDmlAffectedRows": "1"}))),
        other => panic!("{other}"),
    });
    assert_eq!(kit.query("INSERT t (a) VALUES (1)").expect("found").page["total_count"], 1);
    assert_eq!(verbs(&calls), ["insert", "job"]);
    assert_eq!(sent(&calls, "job", 0).path.split('?').next().unwrap(), format!("jobs/{}", sent(&calls, "insert", 0).body["jobReference"]["jobId"].as_str().unwrap()));
}

#[test]
fn a_lookup_without_a_place_in_the_address_uses_the_datasets() {
    let server = serve(|request| match (request.method.as_str(), request.path.strip_prefix(PROJECT).unwrap_or_default()) {
        ("GET", "/datasets/demo") => ok(json!({"location": "europe-west4"})),
        ("GET", "/datasets/other") => ok(json!({"location": "asia-east1"})),
        ("POST", "/jobs") => lost(),
        ("GET", path) if path.ends_with("?location=europe-west4") => ok(done(json!({"statementType": "INSERT", "numDmlAffectedRows": "1"}))),
        ("GET", path) if path.ends_with("?location=asia-east1") => ok(done(json!({"statementType": "INSERT", "numDmlAffectedRows": "2"}))),
        _ => refused(404, "notFound", "no job there"),
    });
    let kit = Kit::connect(&format!("bigquery://tablex-test/demo?endpoint={}", server.url)).expect("connect");
    assert_eq!(kit.query("INSERT t (a) VALUES (1)").expect("found").page["total_count"], 1);
    let other = kit.request(kit.operation(), json!({"payload": {"sql": "INSERT t (a) VALUES (1)", "schema": "other"}})).expect("found");
    assert_eq!(other.page["total_count"], 2);
}

#[test]
fn a_cancel_after_a_write_has_finished_reports_the_rows_and_drops_the_result() {
    // While the script's jobs are listed, and while its result is fetched.
    for slow in ["children", "results"] {
        let (kit, calls, _server) = connect(move |call, _| {
            if call.verb == slow && slow == "children" {
                std::thread::sleep(Duration::from_millis(1000));
            }
            match call.verb {
                "results" => silent(),
                "cancel" => ok(json!({})),
                _ => scripted(call),
            }
        });
        let operation = kit.operation();
        let grid = std::thread::scope(|scope| {
            let (kit, calls) = (&kit, &calls);
            scope.spawn(move || {
                wait_for(calls, slow);
                std::thread::sleep(Duration::from_millis(200));
                kit.cancel(operation);
            });
            kit.request(operation, json!({"payload": {"sql": "INSERT t (a) VALUES (1); UPDATE t SET a = 2 WHERE b; SELECT 1"}}))
        })
        .unwrap_or_else(|error| panic!("{slow}: {error}"));
        assert_eq!((grid.page["total_count"].as_u64(), grid.rows.len()), (Some(3), 0), "{slow}");
    }
}

#[test]
fn a_shutdown_ends_a_request_that_waits_for_the_server() {
    let (kit, _, _server) = connect(|_, _| silent());
    let started = Instant::now();
    let error = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            engine_gcloud::join_workers();
        });
        kit.query("SELECT 1").expect_err("ended")
    });
    assert_eq!(error["code"], "query.cancelled", "{error}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

#[test]
fn another_project_of_the_address_is_read_and_never_written() {
    let (kit, calls, _server) = connect_with("&projects=public-data&location=EU", |call, _| match call.verb {
        "dry" => ok(done(json!({"statementType": "SELECT", "totalBytesProcessed": "7"}))),
        _ => ok(numbers(&[1])),
    });
    let ask = |database: &str, kind: &str, payload: Value, offset: u64| {
        kit.request(kit.operation(), json!({"kind": kind, "database": database, "offset": offset, "limit": 1, "payload": payload}))
    };
    let sql = "SELECT n FROM d.t";
    ask("public-data", "sql", json!({"sql": sql}), 0).expect("a read there");
    let there = sent(&calls, "query", 0);
    // The job is the connection's own project's, wherever the data is: its place is not the one the address gives.
    assert_eq!(there.path, "queries");
    assert_eq!(there.body["connectionProperties"], json!([{"key": "dataset_project_id", "value": "public-data"}]));
    assert!(there.body["location"].is_null() && there.body["defaultDataset"].is_null(), "{}", there.body);
    // The same text here is another query: its pages are not those of the other project's.
    ask("tablex-test", "sql", json!({"sql": sql}), 1).expect("a page here");
    let here = sent(&calls, "query", 1).body;
    assert_eq!((here["location"].as_str(), &here["connectionProperties"]), (Some("EU"), &Value::Null));
    assert_eq!(here["defaultDataset"], json!({"projectId": "tablex-test", "datasetId": "demo"}));

    ask("public-data", "sql", json!({"sql": sql, "schema": "d"}), 0).expect("a read of its dataset");
    assert_eq!(sent(&calls, "query", 2).body["defaultDataset"], json!({"projectId": "public-data", "datasetId": "d"}));
    ask("public-data", "sql_estimate", json!({"sql": "DELETE FROM d.t WHERE true"}), 0).expect("an estimate runs nothing");
    let dry = sent(&calls, "dry", 0).body;
    assert!(dry["jobReference"]["location"].is_null() && dry["configuration"]["query"]["connectionProperties"].is_array(), "{dry}");

    let before = verbs(&calls).len();
    for sql in ["DROP TABLE d.t", "INSERT d.t (n) VALUES (1)", "SELECT 1; DELETE FROM d.t WHERE n = 1", "CREATE SCHEMA d"] {
        for confirmed in [false, true] {
            let error = ask("public-data", "sql", json!({"sql": sql, "confirmed": confirmed}), 0).expect_err(sql);
            assert_eq!(error["code"], "query.unsupported", "{error}");
            assert!(error["message"].as_str().unwrap().contains("only reads the project `public-data`"), "{error}");
        }
    }
    let error = ask("unlisted", "sql", json!({"sql": "SELECT 1"}), 0).expect_err("not of this connection");
    assert!(error["message"].as_str().unwrap().contains("add `unlisted`"), "{error}");
    assert_eq!(verbs(&calls).len(), before, "nothing was sent");
}
