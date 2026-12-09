//! One slow query must not delay another connection, nor another tab of its own connection. The
//! real MongoDB and SQLite drivers loaded through the host, against a live disposable mongod.
//!
//! Opt-in:
//!
//! ```text
//! cargo build -p dbengine-mongo -p dbengine-sqlite --features abi-v2
//! TABLEX_TEST_MONGO_URI=mongodb://127.0.0.1:27977 \
//! TABLEX_TEST_MONGO_DYLIB=<target>/debug/libdbengine_mongo.so \
//! TABLEX_TEST_SQLITE_DYLIB=<target>/debug/libdbengine_sqlite.so \
//!   cargo test -p engine-driver-host --test concurrent_connections_live -- --ignored --nocapture
//! ```
use engine_driver_api::{MutationRequest, OperationId};
use engine_driver_host::{DriverLoader, DriverSession, LoaderError, QueryRunner};
use serde_json::json;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// How long the slow query runs on the server.
const SLOW: Duration = Duration::from_secs(8);
/// What a fast query may take while the slow one runs.
const FAST_LIMIT: Duration = Duration::from_secs(3);

fn stage(dylib: &str, temp: &TempDir) -> PathBuf {
    let dylib = PathBuf::from(dylib);
    let staged = temp.path().join(dylib.file_name().unwrap());
    std::fs::copy(&dylib, &staged).expect("stage driver");
    staged
}

fn find(operation: u64, database: &str, collection: &str, filter: &str) -> String {
    json!({
        "kind": "mongo_find", "operation_id": operation, "database": database, "object": collection,
        "offset": 0, "limit": 50,
        "payload": { "filter": filter, "sort": "{\"_id\":1}", "project": "" }
    })
    .to_string()
}

fn sql(operation: u64) -> String {
    json!({
        "kind": "sql", "operation_id": operation, "database": null, "object": null,
        "offset": 0, "limit": 100, "payload": { "sql": "SELECT 1", "confirmed": true }
    })
    .to_string()
}

type Finished = (Duration, Result<u64, LoaderError>);

/// Runs the request on its own thread, so a hung call cannot hang the test.
fn spawn_query(runner: QueryRunner, request: String) -> Receiver<Finished> {
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        let started = Instant::now();
        let result = runner.open_query(&request).map(|page| {
            runner.release_page(page.page_id);
            page.row_count
        });
        let _ = sender.send((started.elapsed(), result));
    });
    receiver
}

fn write_payload(session: &mut DriverSession, kind: &str, database: &str, object: Option<&str>, payload: serde_json::Value) {
    session
        .mutate(&MutationRequest {
            operation_id: OperationId(1),
            kind: kind.into(),
            database: Some(database.into()),
            object: object.map(str::to_string),
            identity: serde_json::Value::Null,
            payload,
        })
        .expect("write");
}

fn write(session: &mut DriverSession, kind: &str, database: &str, object: Option<&str>) {
    let payload = if kind == "insert" { json!({ "_id": 1 }) } else { json!({}) };
    write_payload(session, kind, database, object, payload);
}

#[test]
#[ignore = "needs TABLEX_TEST_MONGO_URI, TABLEX_TEST_MONGO_DYLIB and TABLEX_TEST_SQLITE_DYLIB"]
fn a_slow_query_delays_no_other_connection_or_tab() {
    let uri = std::env::var("TABLEX_TEST_MONGO_URI").expect("TABLEX_TEST_MONGO_URI");
    let mongo_dir = TempDir::new().unwrap();
    let mongo = DriverLoader
        .load(&stage(&std::env::var("TABLEX_TEST_MONGO_DYLIB").expect("TABLEX_TEST_MONGO_DYLIB"), &mongo_dir))
        .expect("load mongo");
    let sqlite_dir = TempDir::new().unwrap();
    let sqlite = DriverLoader
        .load(&stage(&std::env::var("TABLEX_TEST_SQLITE_DYLIB").expect("TABLEX_TEST_SQLITE_DYLIB"), &sqlite_dir))
        .expect("load sqlite");
    let connect = |name: &str| json!({ "uri": uri, "name": name }).to_string();
    let mut a = mongo.connect(&connect("a")).expect("connect a");
    let b = mongo.connect(&connect("b")).expect("connect b");
    let lite = sqlite
        .connect(&json!({ "uri": "sqlite://:memory:" }).to_string())
        .expect("connect sqlite");
    let database = format!("tablex_conc_{}", std::process::id());
    write(&mut a, "insert", &database, Some("slow"));
    write(&mut a, "insert", &database, Some("fast"));

    // The slow tab: one document and a filter that sleeps `SLOW` per document (the find and its
    // total count each run it).
    let slow_filter = format!(
        "{{\"$expr\":{{\"$function\":{{\"body\":\"function() {{ sleep({}); return true }}\",\"args\":[],\"lang\":\"js\"}}}}}}",
        SLOW.as_millis()
    );
    let slow_runner = a.query_runner().expect("runner");
    let slow_request = find(slow_runner.operation_id().0, &database, "slow", &slow_filter);
    let slow = spawn_query(slow_runner, slow_request);
    std::thread::sleep(Duration::from_millis(1000));
    if let Ok(done) = slow.try_recv() {
        panic!("the slow query ended at once: {done:?}");
    }

    let mut waits = Vec::new();
    for (label, session) in [("tab 2 of connection A", &a), ("connection B (same server)", &b)] {
        let runner = session.query_runner().expect("runner");
        let request = find(runner.operation_id().0, &database, "fast", "{}");
        let (took, result) = spawn_query(runner, request)
            .recv_timeout(SLOW * 2)
            .expect("the fast query ends");
        println!("{label}: {took:?} {result:?}");
        waits.push((label, took, result.is_ok()));
    }
    let runner = lite.query_runner().expect("runner");
    let request = sql(runner.operation_id().0);
    let (took, result) = spawn_query(runner, request)
        .recv_timeout(SLOW * 2)
        .expect("the sqlite query ends");
    println!("sqlite connection: {took:?} {result:?}");
    waits.push(("sqlite connection", took, result.is_ok()));

    let still_running = slow.try_recv().is_err();
    let (slow_took, slow_result) = slow.recv_timeout(SLOW * 4).expect("the slow query ends");
    println!(
        "slow query: {slow_took:?} {:?} (still running when the fast ones ended: {still_running})",
        slow_result.as_ref().map(|_| ())
    );
    write(&mut a, "drop_database", &database, None);
    for (label, took, ok) in &waits {
        assert!(*ok, "{label} failed");
        assert!(*took < FAST_LIMIT, "{label} waited {took:?} behind the slow query");
    }
    assert!(slow_result.is_ok());
}

/// A result page of wide documents (many different field names, as a collection of dynamic keys
/// has) is built by the driver after the server answered. That CPU work must not hold what every
/// other MongoDB connection needs.
#[test]
#[ignore = "needs TABLEX_TEST_MONGO_URI and TABLEX_TEST_MONGO_DYLIB (a release build: the page is built fast enough to measure)"]
fn building_a_wide_result_page_delays_no_other_connection() {
    const DOCUMENTS: usize = 200;
    const FIELDS: usize = 500;
    let uri = std::env::var("TABLEX_TEST_MONGO_URI").expect("TABLEX_TEST_MONGO_URI");
    let mongo_dir = TempDir::new().unwrap();
    let mongo = DriverLoader
        .load(&stage(&std::env::var("TABLEX_TEST_MONGO_DYLIB").expect("TABLEX_TEST_MONGO_DYLIB"), &mongo_dir))
        .expect("load mongo");
    let connect = |name: &str| json!({ "uri": uri, "name": name }).to_string();
    let mut a = mongo.connect(&connect("a")).expect("connect a");
    let b = mongo.connect(&connect("b")).expect("connect b");
    let database = format!("tablex_wide_{}", std::process::id());
    write(&mut a, "insert", &database, Some("fast"));
    for document in 0..DOCUMENTS {
        let mut fields = serde_json::Map::new();
        fields.insert("_id".into(), document.into());
        for field in 0..FIELDS {
            fields.insert(format!("k{document}_{field}"), field.into());
        }
        write_payload(&mut a, "insert", &database, Some("wide"), fields.into());
    }

    let runner = a.query_runner().expect("runner");
    let request = find(runner.operation_id().0, &database, "wide", "{}")
        .replace("\"limit\":50", "\"limit\":200");
    let wide = spawn_query(runner, request);
    // Fast queries on the other connection while the wide page is being read and built.
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    let mut asked = 0;
    while wide.try_recv().is_err() && started.elapsed() < Duration::from_secs(120) {
        let runner = b.query_runner().expect("runner");
        let request = find(runner.operation_id().0, &database, "fast", "{}");
        let (took, result) = spawn_query(runner, request).recv_timeout(Duration::from_secs(120)).expect("fast query ends");
        assert!(result.is_ok(), "{result:?}");
        slowest = slowest.max(took);
        asked += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("{asked} fast queries on B while the wide page was built; slowest {slowest:?}; wide run took {:?}", started.elapsed());
    write(&mut a, "drop_database", &database, None);
    assert!(slowest < Duration::from_secs(1), "a fast query on connection B waited {slowest:?} for the wide page of connection A");
}
