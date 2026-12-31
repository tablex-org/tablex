//! What each driver says when its server goes away under a live session, and how long it takes to say it.
//!
//! The driver talks to the server through a proxy of this test, so the server itself is never stopped. Three ways to lose it:
//! `closed` (the connections are closed, the server still answers new ones: a restart, an idle timeout), `down` (they are closed
//! and new ones are refused) and `silent` (nothing is closed and nothing comes back: a VPN or a network that went away).
//!
//! ```text
//! TABLEX_CUT_POSTGRES='postgres://tablex:tablex@{addr}/tablex|127.0.0.1:55432' \
//!   cargo test -p engine-driver-conformance --test cut -- --ignored --nocapture
//! ```
//!
//! The variable is `TABLEX_CUT_<ENGINE>`: the URI with `{addr}` where the proxy's address goes, then the server's address. A third
//! part fixes the proxy's port, for a server that tells its clients which address to use (Kafka, Cassandra).

use engine_driver_api::CancelRequest;
use engine_driver_conformance::build_release_dylib;
use engine_driver_host::{DriverHandle, DriverLoader, LoaderError};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Past this a call to a silent server is cancelled, as the user would.
const PATIENCE: Duration = Duration::from_secs(35);
/// How long a cancelled call may take to come back.
const CANCEL_WAIT: Duration = Duration::from_secs(35);

/// (name, crate, features, the request's kind, its payload)
const ENGINES: &[(&str, &str, &[&str], &str, &str)] = &[
    ("POSTGRES", "postgres", &["abi-v2"], "sql", r#"{"sql":"SELECT 1"}"#),
    ("MYSQL", "mysql", &["abi-v2"], "sql", r#"{"sql":"SELECT 1"}"#),
    ("MARIADB", "mariadb", &["abi-v2"], "sql", r#"{"sql":"SELECT 1"}"#),
    ("CLICKHOUSE", "clickhouse", &[], "sql", r#"{"sql":"SELECT 1"}"#),
    ("MSSQL", "mssql", &[], "sql", r#"{"sql":"SELECT 1"}"#),
    ("ORACLE", "oracle", &[], "sql", r#"{"sql":"SELECT 1 FROM dual"}"#),
    ("DB2", "db2", &[], "sql", r#"{"sql":"SELECT 1 FROM sysibm.sysdummy1"}"#),
    ("FIREBIRD", "firebird", &[], "sql", r#"{"sql":"SELECT 1 FROM rdb$database"}"#),
    ("TRINO", "trino", &[], "sql", r#"{"sql":"SELECT 1"}"#),
    ("CASSANDRA", "cassandra", &[], "sql", r#"{"sql":"SELECT key FROM system.local"}"#),
    ("SCYLLA", "cassandra", &[], "sql", r#"{"sql":"SELECT key FROM system.local"}"#),
    ("ELASTICSEARCH", "elasticsearch", &[], "sql", r#"{"sql":"GET /_cluster/health"}"#),
    ("OPENSEARCH", "elasticsearch", &[], "sql", r#"{"sql":"GET /_cluster/health"}"#),
    ("KAFKA", "kafka", &[], "sql", r#"{"sql":"SHOW TOPICS"}"#),
    ("DYNAMODB", "dynamodb", &[], "sql", r#"{"sql":"SHOW TABLES"}"#),
    ("SPANNER", "spanner", &[], "sql", r#"{"sql":"SELECT 1"}"#),
    ("BIGQUERY", "bigquery", &[], "sql", r#"{"sql":"SELECT 1"}"#),
    ("REDIS", "redis", &["abi-v2"], "redis.command", r#"{"command":"PING"}"#),
    ("NATS", "nats", &[], "nats.streams", r#"{}"#),
    ("MONGO", "mongo", &["abi-v2"], "mongo_aggregate", r#"{"pipeline":[{"$limit":1}]}"#),
];

/// How long a server may take to start.
const START_WAIT: Duration = Duration::from_secs(120);

struct Proxy {
    addr: String,
    down: Arc<AtomicBool>,
    silent: Arc<AtomicBool>,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

impl Proxy {
    fn start(server: String, port: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("the proxy's port is free");
        let addr = listener.local_addr().unwrap().to_string();
        let (down, silent, open) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())));
        let proxy = Self { addr, down: Arc::clone(&down), silent: Arc::clone(&silent), open: Arc::clone(&open) };
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                // Leaving the loop drops the listener: from here on the port refuses.
                if down.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(upstream) = TcpStream::connect(&server) else { continue };
                open.lock().unwrap().extend([client.try_clone().unwrap(), upstream.try_clone().unwrap()]);
                pipe(client.try_clone().unwrap(), upstream.try_clone().unwrap(), Arc::clone(&silent));
                pipe(upstream, client, Arc::clone(&silent));
            }
        });
        proxy
    }

    fn close_all(&self) {
        for stream in self.open.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn lose(&self, how: &str) {
        match how {
            "silent" => self.silent.store(true, Ordering::SeqCst),
            "closed" => self.close_all(),
            _ => {
                self.down.store(true, Ordering::SeqCst);
                let _ = TcpStream::connect(&self.addr);
                self.close_all();
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

impl Drop for Proxy {
    /// Frees the port and whatever still waits.
    fn drop(&mut self) {
        self.lose("down");
    }
}

fn pipe(mut from: TcpStream, mut to: TcpStream, silent: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut buffer = [0u8; 16 * 1024];
        while let Ok(count) = from.read(&mut buffer) {
            if count == 0 {
                break;
            }
            if silent.load(Ordering::SeqCst) {
                continue;
            }
            if to.write_all(&buffer[..count]).is_err() {
                break;
            }
        }
        let _ = to.shutdown(Shutdown::Both);
        let _ = from.shutdown(Shutdown::Both);
    });
}

fn said(result: Result<(), LoaderError>) -> String {
    match result {
        Ok(()) => "ok".into(),
        Err(LoaderError::DriverRejected { code, message, .. }) => format!("{code}: {}", message.replace('\n', " / ")),
        Err(other) => format!("HOST {other}"),
    }
}

/// One way to lose the server and one call after it.
fn case(handle: &Arc<DriverHandle>, setting: &str, kind: &str, payload: &str, how: &str, call: &str) -> String {
    let mut parts = setting.split('|');
    let (uri, server) = (parts.next().unwrap(), parts.next().expect("URI|server"));
    let proxy = Proxy::start(server.into(), parts.next().map_or(0, |port| port.parse().unwrap()));
    // A server that was just started may not answer yet.
    let started = Instant::now();
    let mut session = loop {
        match handle.connect(&json!({ "uri": uri.replace("{addr}", &proxy.addr) }).to_string()) {
            Ok(session) => break session,
            Err(error) if started.elapsed() > START_WAIT => return format!("SETUP connect: {error}"),
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    };
    let payload: Value = serde_json::from_str(payload).unwrap();
    let database = (kind == "mongo_aggregate").then_some("admin");
    let object = database.map(|_| "system.version");
    let request = |id| {
        json!({"kind": kind, "operation_id": id, "database": database, "object": object, "offset": 0, "limit": 10, "payload": payload}).to_string()
    };
    let nav = json!({"parent": null, "database": null, "payload": null, "cursor": null, "limit": 5}).to_string();
    // The session works, whatever the call after the cut is.
    let warm = session.begin_operation().unwrap();
    match session.open_query(&request(warm.id())) {
        Ok(page) => drop(session.release_page(page.page_id)),
        Err(error) => return format!("SETUP query: {error}"),
    }
    drop(warm);
    proxy.lose(how);
    let started = Instant::now();
    let connection = session.connection_id();
    let (sender, answer) = mpsc::channel();
    let mut cancel = None;
    if call == "query" {
        let operation = session.begin_operation().unwrap();
        cancel = Some(operation.id());
        let runner = session.query_runner().unwrap();
        let request = request(operation.id());
        std::thread::spawn(move || {
            let result = runner.open_query(&request).map(|_| ());
            drop(operation);
            let _ = sender.send(said(result));
            std::mem::forget(session);
        });
    } else {
        std::thread::spawn(move || {
            let _ = sender.send(said(session.list_nav_nodes(&nav).map(|_| ())));
            std::mem::forget(session);
        });
    }
    let text = answer.recv_timeout(PATIENCE).unwrap_or_else(|_| {
        let Some(operation_id) = cancel else { return "NO ANSWER".into() };
        let cancelled = said(handle.cancel_operation(connection, &CancelRequest { operation_id }));
        match answer.recv_timeout(CANCEL_WAIT) {
            Ok(text) => format!("CANCELLED ({cancelled}) then {text}"),
            Err(_) => format!("NO ANSWER, even after a cancel ({cancelled})"),
        }
    });
    let answered = format!("{:>5.1}s  {text}", started.elapsed().as_secs_f32());
    answered
}

#[test]
#[ignore = "needs a server and its TABLEX_CUT_<ENGINE>"]
fn what_a_driver_says_when_its_server_goes_away() {
    for (name, krate, features, kind, payload) in ENGINES {
        let Ok(setting) = std::env::var(format!("TABLEX_CUT_{name}")) else { continue };
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../dbengine-{krate}/Cargo.toml"));
        let dylib = build_release_dylib(&manifest, &format!("dbengine_{krate}"), features).expect("build the driver");
        let handle = DriverLoader.load(&dylib).expect("the driver loads");
        let cases = ["closed", "down", "silent"].into_iter().flat_map(|how| ["query", "navigator"].map(|call| (how, call)));
        let run = |(how, call)| {
            let (handle, setting) = (Arc::clone(&handle), setting.clone());
            std::thread::spawn(move || println!("CUT {name} {how} {call}: {}", case(&handle, &setting, kind, payload, how, call)))
        };
        if setting.split('|').count() > 2 {
            // One proxy port: one at a time.
            cases.for_each(|one| run(one).join().unwrap());
        } else {
            cases.map(run).collect::<Vec<_>>().into_iter().for_each(|thread| thread.join().unwrap());
        }
    }
}
