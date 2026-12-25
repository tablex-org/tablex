//! Queries, DML, DDL and plans against a scripted Spanner: what is sent, and what each way a reply
//! can go wrong becomes.

use crate::testing::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Script = dyn Fn(&str, &Value, usize) -> Response + Send + Sync;
/// Every call made after connect: its verb and body.
type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// A fake database whose calls after connect are answered by `script(verb, body, n)`; `n` counts
/// the calls of that verb from 0. Returns the connection and every call made.
fn connect(script: impl Fn(&str, &Value, usize) -> Response + Send + Sync + 'static) -> (Kit, Calls, Server) {
    connect_as("GOOGLE_STANDARD_SQL", Box::new(script))
}

fn connect_as(dialect: &'static str, script: Box<Script>) -> (Kit, Calls, Server) {
    let calls = Calls::default();
    let seen = Arc::clone(&calls);
    let base = fake_spanner(dialect);
    let server = serve(move |request| {
        let verb = match request.path.rsplit_once(':') {
            Some((_, verb)) => verb.to_owned(),
            None if request.path.ends_with("/ddl") => format!("ddl {}", request.method),
            None if request.path.contains("/operations/") => "operation".to_owned(),
            None => return base(request),
        };
        let body = request.json();
        let number = {
            let mut calls = seen.lock().unwrap();
            let number = calls.iter().filter(|(name, _)| *name == verb).count();
            calls.push((verb.clone(), body.clone()));
            number
        };
        script(&verb, &body, number)
    });
    let kit = Kit::connect(&format!("spanner://tablex-test/dev/db?endpoint={}", server.url)).expect("connect");
    (kit, calls, server)
}

fn metadata(columns: &[(&str, &str)]) -> Value {
    let fields: Vec<Value> = columns.iter().map(|(name, code)| json!({ "name": name, "type": { "code": code } })).collect();
    json!({ "rowType": { "fields": fields } })
}

/// The array form, one piece per part.
fn stream(parts: Vec<Value>) -> Response {
    let last = parts.len() - 1;
    let pieces = parts
        .into_iter()
        .enumerate()
        .map(|(at, part)| format!("{}{part}{}", if at == 0 { "[" } else { ",\n" }, if at == last { "]" } else { "" }).into_bytes())
        .collect();
    Response::pieces(pieces)
}

fn numbers(from: u64, to: u64) -> Response {
    let values: Vec<String> = (from..=to).map(|n| n.to_string()).collect();
    stream(vec![json!({ "metadata": metadata(&[("n", "INT64")]), "values": values })])
}

fn error_reply(status: u16, name: &str, message: &str) -> Response {
    Response::json(status, json!({ "error": { "code": status, "status": name, "message": message } }))
}

#[test]
fn a_query_reads_in_a_read_only_transaction_and_pages_on_the_server() {
    let (kit, calls, _server) = connect(|_, _, _| numbers(3, 5));
    let grid = kit.page("SELECT n FROM t ORDER BY n -- all", 2, 2).expect("page");
    assert_eq!(grid.rows, vec![vec![Some("3".into())], vec![Some("4".into())]]);
    assert_eq!(grid.page["flags"]["truncated"], true);
    assert_eq!((grid.names(), grid.types()), (vec!["n"], vec!["INT64"]));
    let calls = calls.lock().unwrap();
    assert_eq!(calls[0].0, "executeStreamingSql");
    assert_eq!(calls[0].1["sql"], "SELECT n FROM t ORDER BY n -- all\nLIMIT 3 OFFSET 2");
    assert_eq!(calls[0].1["transaction"], json!({"singleUse": {"readOnly": {"strong": true}}}));
}

#[test]
fn a_run_to_its_end_sends_the_text_as_written_and_reads_every_row() {
    let (kit, calls, _server) = connect(|_, _, _| {
        stream(vec![json!({ "metadata": metadata(&[("n", "INT64")]), "values": ["1", "2", "3"] }), json!({ "values": ["4", "5"] })])
    });
    let grid = kit.request(kit.operation(), json!({"limit": 1, "payload": {"sql": "SELECT n FROM t", "run_to_end": true}})).expect("run");
    assert_eq!(grid.rows, vec![vec![Some("1".into())]]);
    assert_eq!(grid.page["flags"]["truncated"], false);
    assert_eq!(calls.lock().unwrap()[0].1["sql"], "SELECT n FROM t");
    // Its rows are not paged.
    let refused = kit.request(kit.operation(), json!({"offset": 1, "payload": {"sql": "SELECT n FROM t", "run_to_end": true}})).expect_err("refused");
    assert_eq!(refused["code"], "query.not_pageable");
}

#[test]
fn a_read_with_a_limit_of_its_own_is_paged_here_and_stopped_when_full() {
    let (kit, calls, _server) = connect(|_, _, _| {
        let mut reply = stream(vec![
            json!({ "metadata": metadata(&[("n", "INT64")]), "values": ["1", "2", "3", "4"] }),
            json!({ "values": ["5"] }),
        ]);
        // The rest of the result never comes.
        reply.pieces.pop();
        reply.hang = true;
        reply
    });
    let grid = kit.page("SELECT n FROM t LIMIT 100", 1, 2).expect("page");
    assert_eq!(grid.rows, vec![vec![Some("2".into())], vec![Some("3".into())]]);
    assert_eq!(grid.page["flags"]["truncated"], true);
    assert_eq!(calls.lock().unwrap()[0].1["sql"], "SELECT n FROM t LIMIT 100");
}

#[test]
fn a_stream_that_breaks_is_never_a_shorter_result() {
    for reply in [
        // The connection is lost in the middle.
        {
            let mut reply = stream(vec![json!({ "metadata": metadata(&[("n", "INT64")]), "values": ["1"] }), json!({ "values": ["2"] })]);
            reply.pieces.pop();
            reply.cut = true;
            reply
        },
        // The reply ends as HTTP does, the array does not.
        {
            let mut reply = stream(vec![json!({ "metadata": metadata(&[("n", "INT64")]), "values": ["1"] }), json!({ "values": ["2"] })]);
            reply.pieces.pop();
            reply
        },
        stream(vec![json!({ "metadata": metadata(&[("n", "INT64")]), "values": ["1"] }), json!({ "error": {"code": 500, "status": "INTERNAL", "message": "lost"} })]),
        stream(vec![json!({ "metadata": metadata(&[("a", "STRING"), ("b", "STRING")]), "values": ["only one"] })]),
    ] {
        let (kit, _, _server) = connect(move |_, _, _| reply.clone());
        let error = kit.query("SELECT n FROM t").expect_err("not a result");
        assert!(matches!(error["code"].as_str(), Some("query.failed" | "query.interrupted")), "{error}");
    }
}

#[test]
fn a_session_the_server_dropped_is_made_again_once() {
    let (kit, calls, _server) = connect(|_, _, number| match number {
        0 => Response::json(404, json!({"error": {"code": 404, "status": "NOT_FOUND", "message": "Session not found: x"}})),
        _ => numbers(1, 1),
    });
    assert_eq!(kit.query("SELECT 1").expect("again").first(), "1");
    assert_eq!(calls.lock().unwrap().len(), 2);
    let (kit, calls, _server) = connect(|_, _, _| Response::json(404, json!({"error": {"code": 404, "status": "NOT_FOUND", "message": "Session not found: x"}})));
    assert!(kit.query("SELECT 1").is_err());
    assert_eq!(calls.lock().unwrap().len(), 2, "once more, not for ever");
}

#[test]
fn a_cancel_ends_the_wait_for_a_silent_server_at_once() {
    let (kit, _, _server) = connect(|_, _, _| Response { status: 200, hang: true, ..Response::default() });
    let operation = kit.operation();
    let started = Instant::now();
    let error = std::thread::scope(|scope| {
        let kit = &kit;
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            kit.cancel(operation);
        });
        kit.request(operation, json!({"payload": {"sql": "SELECT 1"}})).expect_err("cancelled")
    });
    assert_eq!(error["code"], "query.cancelled", "{error}");
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
}

/// A transaction script: `begin` answers t1, t2 ...; `dml` and `commit` are the test's.
fn transactional(
    dml: impl Fn(&Value, usize) -> Response + Send + Sync + 'static,
    commit: impl Fn(&Value, usize) -> Response + Send + Sync + 'static,
) -> (Kit, Calls, Server) {
    connect(move |verb, body, number| match verb {
        "beginTransaction" => Response::json(200, json!({ "id": format!("t{}", number + 1) })),
        "executeStreamingSql" => dml(body, number),
        "commit" => commit(body, number),
        "rollback" => Response::json(200, json!({})),
        other => panic!("unexpected {other}"),
    })
}

fn changed(rows: u64, token: u64) -> Response {
    stream(vec![json!({ "metadata": { "rowType": {} }, "stats": { "rowCountExact": rows.to_string() },
        "precommitToken": { "precommitToken": format!("p{token}"), "seqNum": token } })])
}

fn committed() -> Response {
    Response::json(200, json!({ "commitTimestamp": "2026-12-25T00:00:00Z" }))
}

fn verbs(calls: &Calls) -> Vec<String> {
    calls.lock().unwrap().iter().map(|(verb, _)| verb.clone()).collect()
}

#[test]
fn dml_commits_with_the_precommit_token_and_again_when_asked() {
    let (kit, calls, _server) = transactional(
        |_, _| changed(3, 7),
        |_, number| match number {
            0 => Response::json(200, json!({ "precommitToken": { "precommitToken": "newer", "seqNum": 8 } })),
            _ => committed(),
        },
    );
    let grid = kit.query("UPDATE t SET a = 1 WHERE b").expect("update");
    assert_eq!(grid.page["total_count"], 3);
    let calls = calls.lock().unwrap();
    let body = |at: usize| &calls[at].1;
    assert_eq!(body(1)["transaction"], json!({"id": "t1"}));
    assert_eq!(body(1)["seqno"], "1");
    assert_eq!(body(2)["precommitToken"]["precommitToken"], "p7");
    assert_eq!((body(3)["precommitToken"]["precommitToken"].as_str(), body(3)["transactionId"].as_str()), (Some("newer"), Some("t1")));
    assert_eq!(calls.len(), 4);
}

#[test]
fn dml_answered_with_its_row_count_alone_is_committed() {
    let (kit, calls, _server) = transactional(|_, _| stream(vec![json!({ "stats": { "rowCountExact": "3" } })]), |_, _| committed());
    assert_eq!(kit.query("UPDATE t SET a = 1 WHERE b").expect("update").page["total_count"], 3);
    assert_eq!(verbs(&calls).last().unwrap(), "commit");
}

#[test]
fn an_aborted_transaction_is_run_again_whole() {
    let aborted = || error_reply(409, "ABORTED", "Transaction was aborted.");
    for abort_commit in [false, true] {
        let (kit, calls, _server) = transactional(
            move |_, number| if number == 0 && !abort_commit { aborted() } else { changed(1, 1) },
            move |_, number| if number == 0 && abort_commit { aborted() } else { committed() },
        );
        assert_eq!(kit.query("UPDATE t SET a = 1 WHERE b").expect("retried").page["total_count"], 1);
        let calls = calls.lock().unwrap();
        let begins: Vec<&Value> = calls.iter().filter(|(verb, _)| verb == "beginTransaction").map(|(_, body)| body).collect();
        assert_eq!(begins.len(), 2);
        assert_eq!(begins[1]["options"]["readWrite"]["multiplexedSessionPreviousTransactionId"], "t1");
    }
    let (kit, calls, _server) = transactional(move |_, _| aborted(), |_, _| committed());
    let error = kit.query("UPDATE t SET a = 1 WHERE b").expect_err("bounded");
    assert_eq!((error["code"].as_str(), error["retryable"].as_bool()), (Some("query.failed"), Some(true)), "{error}");
    assert!(verbs(&calls).iter().filter(|verb| *verb == "beginTransaction").count() <= 12);
    assert!(!verbs(&calls).contains(&"commit".to_owned()));
}

#[test]
fn a_commit_without_an_answer_is_unknown_and_a_refused_one_failed() {
    for reply in [
        error_reply(503, "UNAVAILABLE", "try later"),
        error_reply(504, "DEADLINE_EXCEEDED", "late"),
        Response { status: 200, cut: true, ..Response::default() },
        Response::json(200, json!({})),
    ] {
        let (kit, calls, _server) = transactional(|_, _| changed(1, 1), move |_, _| reply.clone());
        let error = kit.query("UPDATE t SET a = 1 WHERE b").expect_err("unknown");
        assert_eq!((error["code"].as_str(), error["retryable"].as_bool()), (Some("query.commit_unknown"), Some(false)), "{error}");
        assert_eq!(verbs(&calls).iter().filter(|verb| *verb == "commit").count(), 1, "a commit is not repeated on a guess");
    }
    let (kit, calls, _server) = transactional(|_, _| changed(1, 1), |_, _| error_reply(409, "ALREADY_EXISTS", "Row exists"));
    let error = kit.query("INSERT INTO t (a) VALUES (1)").expect_err("failed");
    assert_eq!(error["code"], "query.failed", "{error}");
    assert!(error["message"].as_str().unwrap().contains("Row exists"));
    assert_eq!(verbs(&calls).last().unwrap(), "rollback");
}

#[test]
fn a_script_says_which_statement_failed_and_what_stayed() {
    let (kit, _, _server) = transactional(
        |body, _| match body["sql"].as_str() {
            Some(sql) if sql.starts_with("INSERT") => changed(1, 1),
            _ => error_reply(400, "INVALID_ARGUMENT", "Unrecognized name"),
        },
        |_, _| committed(),
    );
    let error = kit.query("INSERT INTO t (a) VALUES (1); SELECT nope").expect_err("second");
    let message = error["message"].as_str().unwrap();
    assert!(message.starts_with("statement 2 of 2:") && message.contains("Unrecognized name"), "{message}");
    assert!(message.contains("statements before it are applied"), "{message}");
}

#[test]
fn what_is_refused_is_refused_before_anything_is_sent() {
    let (kit, calls, _server) = connect(|verb, _, _| panic!("unexpected {verb}"));
    let refusal = |request: Value| kit.request(kit.operation(), request).expect_err("refused")["code"].as_str().unwrap().to_owned();
    for sql in ["UPDATE t SET a = 1 WHERE b", "CREATE TABLE t (a INT64) PRIMARY KEY (a)", "SELECT 1; DELETE FROM t WHERE a", "EXPLAIN DELETE FROM t WHERE a", "BEGIN"] {
        assert_eq!(refusal(json!({"payload": {"sql": sql, "read_only": true, "confirmed": true}})), "query.read_only_violation", "{sql}");
    }
    for sql in ["BEGIN", "COMMIT", "SELECT 1; ROLLBACK"] {
        assert_eq!(refusal(json!({"payload": {"sql": sql}})), "query.unsupported", "{sql}");
    }
    assert!(kit.query("BEGIN").expect_err("why")["message"].as_str().unwrap().contains("10 seconds"));
    for sql in ["DROP TABLE t", "DELETE FROM t", "ALTER TABLE t DROP COLUMN a"] {
        assert_eq!(refusal(json!({"payload": {"sql": sql}})), "query.confirmation_required", "{sql}");
    }
    assert_eq!(refusal(json!({"offset": 5, "payload": {"sql": "UPDATE t SET a = 1 WHERE b"}})), "query.not_pageable");
    assert_eq!(refusal(json!({"database": "other", "payload": {"sql": "SELECT 1"}})), "query.unsupported");
    assert_eq!(refusal(json!({"payload": {"sql": " "}})), "query.bad_request");
    assert_eq!(refusal(json!({"kind": "redis.key", "payload": {"sql": "SELECT 1"}})), "query.unsupported");
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn a_schema_change_is_waited_for_and_its_error_reported() {
    let operation = "projects/tablex-test/instances/dev/databases/db/operations/o1";
    let (kit, calls, _server) = connect(move |verb, _, number| match (verb, number) {
        ("ddl PATCH", 0) => Response::json(200, json!({ "name": operation, "done": false })),
        ("operation", 0) => error_reply(503, "UNAVAILABLE", "again"),
        ("operation", _) => Response::json(200, json!({ "name": operation, "done": true, "response": {} })),
        ("ddl PATCH", _) => Response::json(200, json!({ "name": operation, "done": true, "error": {"code": 9, "message": "Duplicate name in schema: T."} })),
        (other, _) => panic!("unexpected {other}"),
    });
    assert_eq!(kit.query("CREATE TABLE T (a INT64) PRIMARY KEY (a)").expect("done").page["total_count"], 0);
    assert_eq!(calls.lock().unwrap()[0].1, json!({"statements": ["CREATE TABLE T (a INT64) PRIMARY KEY (a)"]}));
    let error = kit.query("CREATE TABLE T (a INT64) PRIMARY KEY (a)").expect_err("duplicate");
    assert!(error["message"].as_str().unwrap().contains("Duplicate name in schema"), "{error}");
}

#[test]
fn a_cancelled_schema_change_goes_on_and_says_so() {
    let operation = "projects/tablex-test/instances/dev/databases/db/operations/o2";
    let looks = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&looks);
    let (kit, _, _server) = connect(move |_, _, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        Response::json(200, json!({ "name": operation, "done": false }))
    });
    let id = kit.operation();
    let error = std::thread::scope(|scope| {
        let kit = &kit;
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            kit.cancel(id);
        });
        kit.request(id, json!({"payload": {"sql": "CREATE INDEX i ON t(a)"}})).expect_err("cancelled")
    });
    assert_eq!(error["code"], "query.cancelled");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("goes on on the server") && message.contains(operation), "{message}");
}

/// A `ResultSetStats` as the REST reference describes it. Built from the reference, **not recorded
/// from real Spanner** (the emulator returns no plan).
fn recorded_stats() -> Value {
    json!({
        "queryPlan": { "planNodes": [
            { "index": 0, "kind": "RELATIONAL", "displayName": "Distributed Union", "childLinks": [{ "childIndex": 1 }, { "childIndex": 2, "type": "Split Range" }],
              "metadata": { "execution_method": "Row" }, "executionStats": { "rows": { "total": "2", "unit": "rows" }, "latency": { "total": "1.2", "unit": "msecs" } } },
            { "index": 1, "kind": "RELATIONAL", "displayName": "Scan", "metadata": { "scan_type": "TableScan", "scan_target": "Singers" },
              "childLinks": [{ "childIndex": 3, "variable": "SingerId" }] },
            { "index": 2, "kind": "SCALAR", "displayName": "Constant", "shortRepresentation": { "description": "true" } },
            { "index": 3, "kind": "SCALAR", "displayName": "Reference", "shortRepresentation": { "description": "SingerId" } }
        ] },
        "queryStats": { "rows_returned": "2", "elapsed_time": "1.22 msecs" }
    })
}

#[test]
fn explain_returns_the_plan_the_reply_carries() {
    let (kit, calls, _server) = transactional(
        |_, _| {
            stream(vec![
                json!({ "metadata": metadata(&[("SingerId", "INT64")]), "values": ["1"] }),
                json!({ "values": ["2"], "stats": recorded_stats() }),
            ])
        },
        |_, _| panic!("a plan commits nothing"),
    );
    for (sql, mode) in [("EXPLAIN SELECT SingerId FROM Singers", "PLAN"), ("EXPLAIN ANALYZE SELECT SingerId FROM Singers", "PROFILE")] {
        let grid = kit.query(sql).expect(sql);
        assert_eq!((grid.names(), grid.types(), grid.rows.len()), (vec!["QUERY PLAN"], vec!["JSON"], 1));
        assert_eq!(serde_json::from_str::<Value>(grid.first()).unwrap(), recorded_stats());
        let calls = calls.lock().unwrap();
        let (_, body) = calls.last().unwrap();
        assert_eq!((body["queryMode"].as_str(), body["sql"].as_str()), (Some(mode), Some("SELECT SingerId FROM Singers")));
    }
    // A write's plan is made in a transaction that is rolled back.
    kit.query("EXPLAIN DELETE FROM Singers WHERE SingerId = 1").expect("plan of a write");
    assert_eq!(verbs(&calls).iter().skip(2).map(String::as_str).collect::<Vec<_>>(), ["beginTransaction", "executeStreamingSql", "rollback"]);
    let error = kit.query("EXPLAIN ANALYZE DELETE FROM Singers WHERE SingerId = 1").expect_err("would run");
    assert_eq!(error["code"], "query.unsupported");
    let (kit, _, _server) = connect(|_, _, _| stream(vec![json!({ "metadata": metadata(&[("a", "INT64")]) })]));
    let error = kit.query("EXPLAIN SELECT 1").expect_err("no plan");
    assert!(error["message"].as_str().unwrap().contains("no query plan"), "{error}");
}

/// A table `t (id INT64, name STRING) PRIMARY KEY (id)`, its catalog answered; batches and commits
/// are the test's.
fn editable(batch: impl Fn(&Value, usize) -> Response + Send + Sync + 'static) -> (Kit, Calls, Server) {
    let strings = |columns: &[&str], rows: Value| {
        let fields: Vec<Value> = columns.iter().map(|name| json!({ "name": name, "type": { "code": "STRING" } })).collect();
        let values: Vec<Value> = rows.as_array().unwrap().iter().flat_map(|row| row.as_array().unwrap().clone()).collect();
        stream(vec![json!({ "metadata": { "rowType": { "fields": fields } }, "values": values })])
    };
    connect(move |verb, body, number| match verb {
        "executeStreamingSql" => {
            let sql = body["sql"].as_str().unwrap();
            if sql.starts_with("SELECT * FROM `t` LIMIT 0") {
                stream(vec![json!({ "metadata": metadata(&[("id", "INT64"), ("name", "STRING")]) })])
            } else if sql.contains("index_columns") {
                strings(&["column_name", "column_ordering"], json!([["id", "ASC"]]))
            } else if sql.contains("information_schema.columns") {
                strings(
                    &["column_name", "spanner_type", "is_nullable", "column_default", "is_generated", "is_identity"],
                    json!([["id", "INT64", "NO", null, "NEVER", "NO"], ["name", "STRING(MAX)", "YES", null, "NEVER", "NO"]]),
                )
            } else {
                panic!("unexpected {sql}")
            }
        }
        "beginTransaction" => Response::json(200, json!({ "id": "t1" })),
        "executeBatchDml" => batch(body, number),
        "commit" => committed(),
        "rollback" => Response::json(200, json!({})),
        other => panic!("unexpected {other}"),
    })
}

/// The app copies a row only when every column says whether the database fills it: `false`, not silence.
#[test]
fn every_column_says_whether_it_is_an_identity() {
    let (kit, _, _server) = editable(|_, _| counts(&[1]));
    let page = kit.navigate(json!({ "database": "db", "payload": { "object": "t" }, "limit": 100 })).expect("columns");
    let identity: Vec<Value> = page["nodes"].as_array().expect("nodes").iter().map(|node| node["payload"]["auto_increment"].clone()).collect();
    assert_eq!(identity, [json!(false), json!(false)], "{page}");
}

fn counts(rows: &[u64]) -> Response {
    let results: Vec<Value> = rows.iter().map(|count| json!({ "stats": { "rowCountExact": count.to_string() } })).collect();
    Response::json(200, json!({ "resultSets": results, "status": {} }))
}

fn delete(id: u64) -> Value {
    json!({ "op": "delete", "key": { "id": id } })
}

#[test]
fn a_change_must_change_exactly_one_row_or_nothing_is_kept() {
    for (rows, code) in [(0, "mutation.no_rows_affected"), (2, "mutation.identity_not_unique")] {
        let (kit, calls, _server) = editable(move |_, _| counts(&[rows]));
        let error = kit.mutate("delete", "t", None, delete(1)).expect_err("not one row");
        assert_eq!(error["code"], code, "{error}");
        assert_eq!(verbs(&calls).last().unwrap(), "rollback");
        assert!(!verbs(&calls).contains(&"commit".to_owned()), "{:?}", verbs(&calls));
    }
    // The second change of a batch: the first is rolled back with it.
    let (kit, calls, _server) = editable(|_, _| counts(&[1, 0, 1]));
    let error = kit.mutate("batch", "t", None, json!({"changes": [delete(1), delete(2), delete(3)]})).expect_err("second");
    assert_eq!(error["code"], "mutation.no_rows_affected");
    assert!(error["message"].as_str().unwrap().starts_with("change 1:"), "{error}");
    assert!(!verbs(&calls).contains(&"commit".to_owned()));

    let (kit, calls, _server) = editable(|_, _| counts(&[1]));
    let outcome = kit.mutate("delete", "t", None, delete(1)).expect("one row");
    assert_eq!(outcome["affected_rows"], 1);
    assert_eq!(verbs(&calls).last().unwrap(), "commit");
}

#[test]
fn a_batch_goes_in_calls_of_bounded_size_and_one_refused_change_keeps_none() {
    let (kit, calls, _server) = editable(|body, _| counts(&vec![1; body["statements"].as_array().unwrap().len()]));
    let changes: Vec<Value> = (0..1201).map(delete).collect();
    assert_eq!(kit.mutate("batch", "t", None, json!({ "changes": changes })).expect("all")["affected_rows"], 1201);
    let sent: Vec<(usize, String)> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(verb, _)| verb == "executeBatchDml")
        .map(|(_, body)| (body["statements"].as_array().unwrap().len(), body["seqno"].as_str().unwrap().to_owned()))
        .collect();
    assert_eq!(sent, [(500, "1".into()), (500, "2".into()), (201, "3".into())]);

    let (kit, calls, _server) = editable(|_, _| {
        Response::json(200, json!({ "resultSets": [{ "stats": { "rowCountExact": "1" } }], "status": { "code": 6, "message": "Row already exists" } }))
    });
    let insert = |id: u64| json!({ "op": "insert", "values": { "id": id } });
    let error = kit.mutate("batch", "t", None, json!({"changes": [insert(1), insert(2)]})).expect_err("duplicate");
    assert_eq!(error["code"], "mutation.failed", "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(message.starts_with("change 1:") && message.contains("Row already exists"), "{message}");
    assert_eq!(verbs(&calls).last().unwrap(), "rollback");
}

#[test]
fn the_array_form_arrives_whole_however_the_wire_cuts_it() {
    let (kit, _, _server) = connect(|_, _, _| {
        let text = json!([
            { "metadata": metadata(&[("s", "STRING"), ("n", "INT64")]), "values": ["é😀 \"}]{[\\", "1", "chun"], "chunkedValue": true },
            { "values": ["ked", "2"] }
        ])
        .to_string()
        .replace("},{", "}\n,\r\n{");
        // Every byte a piece of its own.
        Response::pieces(text.into_bytes().into_iter().map(|byte| vec![byte]).collect())
    });
    let grid = kit.query("SELECT s, n FROM t").expect("whole");
    assert_eq!(grid.rows, vec![vec![Some("é😀 \"}]{[\\".into()), Some("1".into())], vec![Some("chunked".into()), Some("2".into())]]);
}

#[test]
fn a_cancel_while_the_commit_is_out_does_not_claim_that_nothing_happened() {
    let (kit, _, _server) = transactional(|_, _| changed(1, 1), |_, _| Response { status: 200, hang: true, ..Response::default() });
    let operation = kit.operation();
    let error = std::thread::scope(|scope| {
        let kit = &kit;
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            kit.cancel(operation);
        });
        kit.request(operation, json!({"payload": {"sql": "UPDATE t SET a = 1 WHERE b"}})).expect_err("cancelled")
    });
    assert_eq!(error["code"], "query.commit_unknown", "{error}");
}

#[test]
fn a_cancel_before_the_schema_change_is_answered_says_it_may_be_running() {
    let (kit, _, _server) = connect(|_, _, _| Response { status: 200, hang: true, ..Response::default() });
    let operation = kit.operation();
    let error = std::thread::scope(|scope| {
        let kit = &kit;
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            kit.cancel(operation);
        });
        kit.request(operation, json!({"payload": {"sql": "CREATE INDEX i ON t(a)"}})).expect_err("cancelled")
    });
    assert_eq!(error["code"], "query.cancelled", "{error}");
    assert!(error["message"].as_str().unwrap().contains("may have been started"), "{error}");
}

#[test]
fn a_write_whose_returned_rows_are_not_whole_is_not_committed() {
    let (kit, calls, _server) = transactional(
        |_, _| {
            stream(vec![json!({ "metadata": metadata(&[("a", "STRING"), ("b", "STRING")]), "values": ["only one"],
                "stats": { "rowCountExact": "1" } })])
        },
        |_, _| panic!("committed"),
    );
    let error = kit.query("UPDATE t SET a = 'x' WHERE b THEN RETURN a, b").expect_err("half a row");
    assert_eq!(error["code"], "query.failed", "{error}");
    assert_eq!(verbs(&calls).last().unwrap(), "rollback");
}

#[test]
fn a_double_is_shown_and_written_back_with_every_digit() {
    let reply = r#"[{"metadata":{"rowType":{"fields":[{"name":"d","type":{"code":"FLOAT64"}},{"name":"a","type":{"code":"ARRAY","arrayElementType":{"code":"FLOAT64"}}}]}},"values":[907.3038322028689,[907.3038322028689]]}]"#;
    let (kit, _, _server) = connect(move |_, _, _| Response::pieces(vec![reply.as_bytes().to_vec()]));
    let grid = kit.query("SELECT d, a FROM t").expect("row");
    assert_eq!(grid.rows, vec![vec![Some("907.3038322028689".into()), Some("[907.3038322028689]".into())]]);

}

#[test]
fn only_an_aborted_transaction_of_this_session_is_named_as_the_previous_one() {
    let gone = || Response::json(404, json!({"error": {"code": 404, "status": "NOT_FOUND", "message": "Session not found: x"}}));
    let previous = |calls: &Calls| -> Vec<Value> {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(verb, _)| verb == "beginTransaction")
            .map(|(_, body)| body["options"]["readWrite"]["multiplexedSessionPreviousTransactionId"].clone())
            .collect()
    };
    // The session is gone in the middle of the transaction.
    let (kit, calls, _server) = transactional(move |_, number| if number == 0 { gone() } else { changed(1, 1) }, |_, _| committed());
    kit.query("UPDATE t SET a = 1 WHERE b").expect("again");
    assert_eq!(previous(&calls), [Value::Null, Value::Null]);
    // Aborted, and the session is gone when the next attempt begins.
    let aborted = error_reply(409, "ABORTED", "Transaction was aborted.");
    let (kit, calls, _server) = connect(move |verb, _, number| match (verb, number) {
        ("beginTransaction", 1) => gone(),
        ("beginTransaction", _) => Response::json(200, json!({ "id": format!("t{number}") })),
        ("executeStreamingSql", 0) => aborted.clone(),
        ("executeStreamingSql", _) => changed(1, 1),
        ("commit", _) => committed(),
        _ => Response::json(200, json!({})),
    });
    kit.query("UPDATE t SET a = 1 WHERE b").expect("again");
    assert_eq!(previous(&calls), [Value::Null, json!("t0"), Value::Null]);
}

#[test]
fn a_change_without_a_row_count_is_not_committed() {
    for sql in ["UPDATE t SET a = 1 WHERE b", "DELETE FROM t WHERE b", "INSERT INTO t (a) VALUES (1) THEN RETURN a"] {
        let returns = sql.contains("RETURN");
        let (kit, calls, _server) = transactional(
            move |_, _| match returns {
                true => stream(vec![json!({ "metadata": metadata(&[("a", "INT64")]), "values": ["1"] })]),
                false => stream(vec![json!({ "metadata": { "rowType": {} }, "stats": {} })]),
            },
            |_, _| panic!("committed"),
        );
        let error = kit.query(sql).expect_err(sql);
        assert_eq!(error["code"], "query.failed", "{error}");
        assert!(error["message"].as_str().unwrap().contains("how many rows"), "{error}");
        assert_eq!(verbs(&calls).last().unwrap(), "rollback");
    }
    // A `CALL` changes no rows of its own.
    let (kit, _, _server) = transactional(|_, _| stream(vec![json!({ "metadata": { "rowType": {} } })]), |_, _| committed());
    assert_eq!(kit.query("CALL cancel_query('1')").expect("call").page["total_count"], 0);
}

/// What the emulator never does and the REST reference allows: fields left out when they are the
/// default, parts that hold nothing but a token or the statistics, and fields this build does not know.
#[test]
fn a_reply_with_parts_and_fields_left_out_or_added_is_read_whole() {
    let (kit, _, _server) = connect(|_, _, _| {
        stream(vec![
            json!({ "resumeToken": "a", "somethingNew": 1 }),
            json!({ "metadata": { "rowType": { "fields": [{ "type": { "code": "INT64" } }, { "name": "b", "type": { "code": 99 } }] }, "transaction": {} } }),
            json!({ "values": ["1"] }),
            json!({ "values": [], "chunkedValue": false }),
            json!({ "values": ["x"], "last": true }),
            json!({ "stats": { "queryStats": {} }, "precommitToken": {} }),
        ])
    });
    let grid = kit.query("SELECT a, b FROM t").expect("whole");
    assert_eq!((grid.names(), grid.types()), (vec!["$col1", "b"], vec!["INT64", "99 (read-only)"]));
    assert_eq!(grid.rows, vec![vec![Some("1".into()), Some("x".into())]]);
}

#[test]
fn a_server_may_name_sessions_and_operations_in_its_own_way() {
    // The project written as its number, which is not how the address wrote it.
    let server = serve(|request| {
        let base = "projects/123456/instances/dev/databases/db";
        if request.method == "GET" && request.path.ends_with("/databases/db") {
            return Response::json(200, json!({ "name": base }));
        }
        if request.path.ends_with("/sessions") {
            return Response::json(200, json!({ "name": format!("{base}/sessions/s1") }));
        }
        if request.path.ends_with("/ddl") {
            return Response::json(200, json!({ "name": format!("{base}/operations/o1"), "done": true }));
        }
        Response::json(404, json!({}))
    });
    let kit = Kit::connect(&format!("spanner://tablex-test/dev/db?endpoint={}", server.url)).expect("connect");
    kit.query("CREATE TABLE t (a INT64) PRIMARY KEY (a)").expect("done");
    // A name that would leave the API's path is not used.
    for name in ["https://example.com/x", "projects/p/sessions/s?x=1", "projects/p/../../v2/sessions/s", "v1/sessions/s"] {
        let server = serve(move |request| {
            if request.method == "GET" {
                return Response::json(200, json!({}));
            }
            Response::json(200, json!({ "name": name }))
        });
        assert!(Kit::connect(&format!("spanner://p/i/db?endpoint={}", server.url)).is_err(), "{name}");
    }
}

#[test]
fn a_commit_asked_for_again_and_again_is_given_up_not_called_aborted() {
    let (kit, calls, _server) = transactional(
        |_, _| changed(1, 1),
        |_, number| Response::json(200, json!({ "precommitToken": { "precommitToken": "n", "seqNum": number } })),
    );
    let error = kit.query("UPDATE t SET a = 1 WHERE b").expect_err("never committed");
    assert_eq!(error["code"], "query.failed", "{error}");
    let verbs = verbs(&calls);
    // No second transaction that would name this one as aborted, and its locks are let go.
    assert_eq!(verbs.iter().filter(|verb| *verb == "beginTransaction").count(), 1, "{verbs:?}");
    assert_eq!(verbs.last().unwrap(), "rollback");
}
