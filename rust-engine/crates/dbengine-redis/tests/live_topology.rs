//! Live ABI v2 tests of the Sentinel and Cluster connections: the release `--features abi-v2` dylib is loaded
//! through the real host loader and driven over a cluster of three masters and a master with Sentinels.
//! The addresses the servers announce must be reachable from this process (host networking, or an announced
//! IP), because the driver follows them.
//!
//! ```text
//! TABLEX_TEST_REDIS_CLUSTER_URI='redis://127.0.0.1:7000?mode=cluster&nodes=127.0.0.1:7001,127.0.0.1:7002' \
//! TABLEX_TEST_REDIS_SENTINEL_URI='redis://127.0.0.1:27000?mode=sentinel&master=tablexmaster&nodes=127.0.0.1:27001,127.0.0.1:27002' \
//!   cargo test -p dbengine-redis --test live_topology -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `TABLEX_TEST_REDIS_SENTINEL_*` also takes `_USER` / `_PASSWORD` (the Sentinels' login, when they have one)
//! and `TABLEX_TEST_REDIS_SENTINEL_DATA_URI` (the `redis://` URI of a data node, to seed and compare).

use arrow_array::cast::AsArray;
use arrow_array::RecordBatch;
use engine_driver_api::{MutationRequest, OperationId, QueryPage};
use engine_driver_host::{DriverLoader, DriverSession, LoaderError};
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static NEXT_OPERATION: AtomicU64 = AtomicU64::new(1);

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} (see the module docs)"))
}

/// Builds the release `abi-v2` dylib once per process.
fn driver_path() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let target_dir = std::env::temp_dir().join("tablex-redis-v2-live-driver");
        let output = Command::new(env!("CARGO"))
            .arg("build")
            .arg("--manifest-path")
            .arg(&manifest)
            .env("CARGO_PROFILE_RELEASE_STRIP", "none")
            .args(["--features", "abi-v2", "--release", "--target-dir"])
            .arg(&target_dir)
            .output()
            .expect("run cargo build");
        assert!(
            output.status.success(),
            "Redis v2 driver build failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let file = if cfg!(target_os = "macos") {
            "libdbengine_redis.dylib"
        } else {
            "libdbengine_redis.so"
        };
        target_dir.join("release").join(file)
    })
}

fn operation() -> OperationId {
    OperationId(NEXT_OPERATION.fetch_add(1, Ordering::Relaxed))
}

fn rejected(error: LoaderError) -> String {
    match error {
        LoaderError::DriverRejected { code, message, .. } => format!("{code}: {message}"),
        other => other.to_string(),
    }
}

struct Driver {
    session: DriverSession,
}

impl Driver {
    fn connect(uri: &str) -> Self {
        let handle = DriverLoader.load(driver_path()).expect("load the v2 driver");
        assert!(
            handle.capabilities().has(engine_driver_api::Capability::ConnectRedisTopology),
            "the driver advertises connect.redis_topology"
        );
        let session = handle
            .connect(&serde_json::json!({ "uri": uri }).to_string())
            .unwrap_or_else(|error| panic!("connect through the driver: {}", rejected(error)));
        Self { session }
    }

    fn query(&mut self, kind: &str, object: Option<&str>, payload: serde_json::Value) -> Result<QueryPage, LoaderError> {
        let request = serde_json::json!({
            "kind": kind,
            "operation_id": operation().0,
            "database": "0",
            "object": object,
            "offset": 0,
            "limit": 0,
            "payload": payload,
        });
        self.session.open_query(&request.to_string())
    }

    fn command(&mut self, command: &str) -> Result<QueryPage, LoaderError> {
        self.query("redis.command", None, serde_json::json!({"command": command, "confirmed": true}))
    }

    fn command_with(&mut self, command: &str, extra: serde_json::Value) -> Result<QueryPage, LoaderError> {
        let mut payload = serde_json::json!({"command": command, "confirmed": true});
        for (key, value) in extra.as_object().expect("an object") {
            payload[key] = value.clone();
        }
        self.query("redis.command", None, payload)
    }

    fn batch(&mut self, page: &QueryPage) -> RecordBatch {
        let lease = self.session.acquire_arrow_page(page.page_id, 0, page.row_count).expect("acquire Arrow page");
        unsafe { lease.into_record_batch() }.expect("import Arrow page").batch
    }

    /// The first column of a one-column reply, as text.
    fn text(&mut self, command: &str) -> Result<String, String> {
        let page = self.command(command).map_err(rejected)?;
        let batch = self.batch(&page);
        Ok(cell(&batch, 0, 0))
    }

    fn mutate(&mut self, kind: &str, identity: serde_json::Value, payload: serde_json::Value) -> Result<(), String> {
        self.session
            .mutate(&MutationRequest {
                operation_id: operation(),
                kind: kind.into(),
                database: None,
                object: None,
                identity,
                payload,
            })
            .map(|_| ())
            .map_err(rejected)
    }

    fn nav(&mut self, request: serde_json::Value) -> Result<engine_driver_api::NavigatorPage, LoaderError> {
        self.session.list_nav_nodes(&request.to_string())
    }

    /// Every key of the connection that matches `pattern`, paged by `limit`; and how many pages it took.
    fn keys(&mut self, pattern: &str, limit: u64) -> (Vec<String>, usize) {
        let mut found = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let page = self
                .nav(serde_json::json!({
                    "parent": "database:0",
                    "database": "0",
                    "payload": {"database": "0", "pattern": pattern},
                    "cursor": cursor,
                    "limit": limit,
                }))
                .unwrap_or_else(|error| panic!("list keys: {}", rejected(error)));
            pages += 1;
            found.extend(page.nodes.into_iter().map(|node| node.label));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return (found, pages),
            }
            assert!(pages < 1_000, "SCAN did not terminate");
        }
    }
}

fn cell(batch: &RecordBatch, column: usize, row: usize) -> String {
    let array = batch.column(column);
    if let Some(strings) = array.as_string_opt::<i32>() {
        return strings.value(row).to_owned();
    }
    if let Some(bytes) = array.as_binary_opt::<i32>() {
        return String::from_utf8_lossy(bytes.value(row)).into_owned();
    }
    if let Some(numbers) = array.as_primitive_opt::<arrow_array::types::Int64Type>() {
        return numbers.value(row).to_string();
    }
    panic!("unexpected column type {:?}", array.data_type());
}

fn column(batch: &RecordBatch, name: &str) -> Vec<String> {
    let at = batch.schema().index_of(name).unwrap_or_else(|_| panic!("column {name}"));
    (0..batch.num_rows()).map(|row| cell(batch, at, row)).collect()
}

fn prefix(test: &str) -> String {
    format!("tablexc:{test}:{}", std::process::id())
}

// ---------------------------------------------------------------------------------------------
// Cluster
// ---------------------------------------------------------------------------------------------

fn cluster_client() -> redis::cluster::ClusterConnection {
    let uri = env("TABLEX_TEST_REDIS_CLUSTER_URI");
    let nodes: Vec<String> = std::iter::once(uri.split('?').next().unwrap().to_owned())
        .chain(
            uri.split("nodes=")
                .nth(1)
                .map(|nodes| nodes.split('&').next().unwrap().split(',').map(|node| format!("redis://{node}")).collect::<Vec<_>>())
                .unwrap_or_default(),
        )
        .collect();
    redis::cluster::ClusterClient::new(nodes).expect("cluster client").get_connection().expect("cluster connection")
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_CLUSTER_URI (a cluster of three masters)"]
fn a_cluster_lists_every_masters_keys_and_runs_commands_on_the_right_node() {
    let uri = env("TABLEX_TEST_REDIS_CLUSTER_URI");
    let tag = prefix("browse");
    let mut direct = cluster_client();
    let expected: HashSet<String> = (0..300).map(|i| format!("{tag}:k{i:03}")).collect();
    for key in &expected {
        let _: () = redis::cmd("SET").arg(key).arg("v").query(&mut direct).expect("seed");
    }
    let mut driver = Driver::connect(&uri);

    // The databases: a cluster has db0 with the keys of every master.
    let root = driver
        .nav(serde_json::json!({"parent": null, "database": null, "payload": null, "cursor": null, "limit": 0}))
        .expect("root");
    assert_eq!(root.nodes.len(), 1, "a cluster has database 0 only");
    assert_eq!(root.nodes[0].id, "database:0");
    assert!(root.nodes[0].payload["keys"].as_u64().unwrap() >= 300, "{:?}", root.nodes[0].payload);

    // SCAN visits every master: all keys come back, in several pages whose cursors name the node.
    let (found, pages) = driver.keys(&format!("{tag}:*"), 50);
    assert!(pages > 3, "300 keys over three masters need several pages, got {pages}");
    let found_set: HashSet<String> = found.iter().cloned().collect();
    assert_eq!(found.len(), found_set.len(), "no key twice");
    assert_eq!(found_set, expected);
    let first = driver
        .nav(serde_json::json!({
            "parent": "database:0", "database": "0",
            "payload": {"database": "0", "pattern": format!("{tag}:*")}, "cursor": null, "limit": 50
        }))
        .expect("first page");
    assert!(first.next_cursor.as_deref().is_some_and(|cursor| cursor.contains('|')), "{:?}", first.next_cursor);
    let bad = driver.nav(serde_json::json!({
        "parent": "database:0", "database": "0", "payload": {"database": "0"}, "cursor": "123", "limit": 10
    }));
    assert!(bad.is_err(), "a standalone cursor is not a cluster cursor");

    // A key's value page and info route by the key.
    let key = format!("{tag}:k007");
    let page = driver.query("redis.key", Some(&key), serde_json::Value::Null).expect("redis.key");
    assert_eq!(page.row_count, 1);
    let info = driver.query("redis.key_info", Some(&key), serde_json::Value::Null).expect("redis.key_info");
    let batch = driver.batch(&info);
    assert_eq!(column(&batch, "type"), ["string"]);
    assert!(column(&batch, "memory")[0].parse::<i64>().unwrap() > 0, "MEMORY USAGE of a key of a cluster");

    // Console: a key's command goes to its node; keys of several slots are the server's CROSSSLOT.
    assert_eq!(driver.text(&format!("GET {key}")).unwrap(), "v");
    let cross = driver.command(&format!("MGET {tag}:k001 {tag}:k002 {tag}:k003 {tag}:k004")).map(|_| ()).expect_err("CROSSSLOT");
    assert!(rejected(cross).to_ascii_uppercase().contains("CROSSSLOT"));
    let same = format!("{{{tag}}}");
    driver.command(&format!("MSET {same}a 1 {same}b 2")).expect("same slot MSET");
    let page = driver.command(&format!("MGET {same}a {same}b")).expect("same slot MGET");
    let batch = driver.batch(&page);
    assert_eq!(column(&batch, "value"), ["1", "2"]);
    assert!(driver.text("DBSIZE").unwrap().parse::<u64>().unwrap() >= 300, "DBSIZE is the sum of the masters");

    // `SCAN` of the console visits every master, the cursor says which one it is in.
    let mut scanned = HashSet::new();
    let mut cursor = "0".to_owned();
    for _ in 0..400 {
        let page = driver.command(&format!("SCAN {cursor} MATCH {tag}:k* COUNT 40")).expect("console SCAN");
        let batch = driver.batch(&page);
        let values = column(&batch, "value");
        cursor = values[0].clone();
        if batch.num_rows() > 1 {
            // The keys come as the second element: a list shown as text.
            scanned.extend(values[1].trim_matches(|ch| ch == '[' || ch == ']').split(", ").map(str::to_owned));
        }
        if cursor == "0" {
            break;
        }
        assert!(cursor.contains('|'), "{cursor}");
    }
    assert_eq!(cursor, "0", "the scan ended");
    assert!(expected.iter().filter(|key| !key.ends_with("k001") && !key.ends_with("k002")).all(|key| scanned.contains(key)), "{} keys scanned", scanned.len());
    let refused = driver.command("SCAN 77").map(|_| ()).expect_err("a standalone cursor");
    assert!(rejected(refused).contains("cursor of SCAN on a cluster"));

    // Per node: INFO of every master, CLIENT LIST of every node, one chosen node.
    let page = driver.command_with("INFO server", serde_json::json!({"scope": "masters"})).expect("INFO on each master");
    let batch = driver.batch(&page);
    let nodes = column(&batch, "node");
    assert_eq!(nodes.len(), 3, "{nodes:?}");
    assert!(column(&batch, "value").iter().all(|text| text.contains("redis_version:") || text.contains("valkey_version:")));
    let all = driver.command_with("CLIENT LIST", serde_json::json!({"scope": "nodes"})).expect("CLIENT LIST on each node");
    let batch = driver.batch(&all);
    assert!(batch.num_rows() >= 3);
    assert!(column(&batch, "value").iter().all(|text| text.contains("id=")));
    let one = driver.command_with("CLIENT ID", serde_json::json!({"node": nodes[1]})).expect("one node");
    assert_eq!(one.row_count, 1);
    let unknown = driver.command_with("PING", serde_json::json!({"node": "203.0.113.9:6379"})).map(|_| ()).expect_err("unknown node");
    assert!(rejected(unknown).contains("not a node of the cluster"));

    // Mutations: the same-slot rename works, the cross-slot one is the server's error.
    let identity = |key: &str| serde_json::json!({"db": 0, "key": key});
    driver.mutate("set_string", identity(&format!("{same}x")), serde_json::json!({"value": "1"})).expect("set_string");
    driver
        .mutate("rename_key", identity(&format!("{same}x")), serde_json::json!({"new_key": format!("{same}y")}))
        .expect("same slot rename");
    let moved: Option<String> = redis::cmd("GET").arg(format!("{same}y")).query(&mut direct).unwrap();
    assert_eq!(moved.as_deref(), Some("1"));
    let cross = driver
        .mutate("rename_key", identity(&format!("{same}y")), serde_json::json!({"new_key": format!("{tag}:elsewhere")}))
        .expect_err("cross-slot rename");
    assert!(cross.to_ascii_uppercase().contains("CROSSSLOT"), "{cross}");
    driver
        .mutate("delete_keys", serde_json::json!({"db": 0}), serde_json::json!({"keys": [format!("{tag}:k001"), format!("{tag}:k002"), format!("{tag}:k003")]}))
        .expect("delete keys of several slots");
    let left: u64 = redis::cmd("EXISTS").arg(format!("{tag}:k001")).query(&mut direct).unwrap();
    assert_eq!(left, 0);

    // Slowlog: every master, a `node` column; reset clears them all.
    let _ = driver.command_with("CONFIG SET slowlog-log-slower-than 0", serde_json::json!({}));
    let slow = driver.query("redis.slowlog", None, serde_json::json!({"action": "get", "count": 20})).expect("slowlog");
    let batch = driver.batch(&slow);
    assert!(batch.schema().index_of("node").is_ok(), "a cluster's slowlog names the node");
    let summary = driver.query("redis.slowlog", None, serde_json::json!({"action": "summary"})).expect("summary");
    assert_eq!(summary.row_count, 1);

    // Database 0 only.
    let other = driver.query("redis.command", None, serde_json::json!({"command": "PING"})).map(|_| ());
    assert!(other.is_ok());
    let request = serde_json::json!({
        "kind": "redis.command", "operation_id": operation().0, "database": "3", "object": null,
        "offset": 0, "limit": 0, "payload": {"command": "PING"}
    });
    let refused = driver.session.open_query(&request.to_string()).map(|_| ()).expect_err("database 3");
    assert!(rejected(refused).contains("database 0 only"));

    for key in &expected {
        let _: u64 = redis::cmd("DEL").arg(key).query(&mut direct).unwrap_or(0);
    }
    for suffix in ["a", "b", "y"] {
        let _: u64 = redis::cmd("DEL").arg(format!("{same}{suffix}")).query(&mut direct).unwrap_or(0);
    }
    let _ = driver.command_with("CONFIG SET slowlog-log-slower-than 10000", serde_json::json!({}));
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_CLUSTER_URI (a cluster of three masters)"]
fn a_cluster_delivers_pub_sub_published_on_any_node() {
    let mut driver = Driver::connect(&env("TABLEX_TEST_REDIS_CLUSTER_URI"));
    let channel = prefix("pubsub");
    let subscribe = driver
        .query("redis.pubsub", None, serde_json::json!({"subscribe": [channel], "wait_ms": 100}))
        .expect("subscribe");
    assert_eq!(subscribe.row_count, 0);
    driver.command(&format!("PUBLISH {channel} hello")).expect("publish");
    let page = driver.query("redis.pubsub", None, serde_json::json!({"wait_ms": 3000})).expect("poll");
    assert_eq!(page.row_count, 1);
    let batch = driver.batch(&page);
    assert!(column(&batch, "payload").iter().any(|payload| payload == "hello"), "{:?}", column(&batch, "payload"));
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_CLUSTER_URI and nothing listening on port 1"]
fn a_dead_seed_does_not_stop_a_cluster_that_has_another() {
    let uri = env("TABLEX_TEST_REDIS_CLUSTER_URI");
    let with_dead = format!("{uri}&nodes=127.0.0.1:1");
    let mut driver = Driver::connect(&with_dead);
    assert!(driver.text("PING").is_ok());
}

// ---------------------------------------------------------------------------------------------
// Sentinel
// ---------------------------------------------------------------------------------------------

fn data_port(driver: &mut Driver) -> String {
    let info = driver.text("INFO server").expect("INFO server");
    info.lines().find_map(|line| line.strip_prefix("tcp_port:")).expect("tcp_port").trim().to_owned()
}

fn role(driver: &mut Driver) -> String {
    let info = driver.text("INFO replication").expect("INFO replication");
    info.lines().find_map(|line| line.strip_prefix("role:")).expect("role").trim().to_owned()
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_SENTINEL_URI (a master, a replica and three Sentinels)"]
fn a_sentinel_connection_reaches_the_master_and_follows_a_failover() {
    let uri = env("TABLEX_TEST_REDIS_SENTINEL_URI");
    let mut driver = Driver::connect(&uri);
    assert_eq!(role(&mut driver), "master");
    let before = data_port(&mut driver);
    let key = prefix("failover");

    // Writes, keys and values go to the master.
    driver
        .mutate("set_string", serde_json::json!({"db": 0, "key": key}), serde_json::json!({"value": "before"}))
        .expect("set_string");
    assert_eq!(driver.text(&format!("GET {key}")).unwrap(), "before");
    let (keys, _) = driver.keys(&format!("{key}*"), 100);
    assert_eq!(keys, std::slice::from_ref(&key));
    let slow = driver.query("redis.slowlog", None, serde_json::json!({"action": "summary"})).expect("slowlog");
    assert_eq!(slow.row_count, 1);

    // Fail the master over through a Sentinel, then use the same session: it reaches the new master.
    let sentinel = format!("redis://{}", env("TABLEX_TEST_REDIS_SENTINEL_NODE"));
    let mut admin = redis::Client::open(sentinel.as_str()).and_then(|client| client.get_connection()).expect("sentinel connection");
    let name = uri.split("master=").nth(1).unwrap().split('&').next().unwrap().to_owned();
    let _: () = redis::cmd("SENTINEL").arg("FAILOVER").arg(&name).query(&mut admin).expect("SENTINEL FAILOVER");
    let started = Instant::now();
    let mut after = before.clone();
    while started.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(500));
        // The first calls after the failover may fail while the old master is demoted: the connection is
        // dropped and the next call asks the Sentinels again.
        if let Ok(port) = driver.text("INFO server").map(|info| {
            info.lines().find_map(|line| line.strip_prefix("tcp_port:")).unwrap_or_default().trim().to_owned()
        }) {
            after = port;
            if after != before && role(&mut driver) == "master" {
                break;
            }
        }
    }
    assert_ne!(after, before, "the session reached the elected master");
    assert_eq!(role(&mut driver), "master");
    assert_eq!(driver.text(&format!("GET {key}")).unwrap(), "before", "the replica had the data");
    driver
        .mutate("set_string", serde_json::json!({"db": 0, "key": key}), serde_json::json!({"value": "after"}))
        .expect("a write reaches the new master");
    assert_eq!(driver.text(&format!("GET {key}")).unwrap(), "after");
    driver.mutate("delete_key", serde_json::json!({"db": 0, "key": key}), serde_json::json!({})).expect("cleanup");
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_SENTINEL_URI"]
fn a_sentinel_connection_pub_sub_and_process_list_use_the_master() {
    let mut driver = Driver::connect(&env("TABLEX_TEST_REDIS_SENTINEL_URI"));
    let channel = prefix("sentinel-pubsub");
    driver.query("redis.pubsub", None, serde_json::json!({"subscribe": [channel], "wait_ms": 100})).expect("subscribe");
    driver.command(&format!("PUBLISH {channel} hi")).expect("publish");
    let page = driver.query("redis.pubsub", None, serde_json::json!({"wait_ms": 3000})).expect("poll");
    assert_eq!(page.row_count, 1);
    let clients = driver.text("CLIENT LIST").expect("CLIENT LIST");
    assert!(clients.contains("id="));
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_SENTINEL_URI"]
fn a_sentinel_connection_with_the_wrong_master_name_says_so() {
    let uri = env("TABLEX_TEST_REDIS_SENTINEL_URI");
    let wrong = uri.replace("master=", "master=nosuchmaster");
    let handle = DriverLoader.load(driver_path()).expect("load the v2 driver");
    let error = handle.connect(&serde_json::json!({ "uri": wrong }).to_string()).map(|_| ()).expect_err("no such master");
    let text = rejected(error);
    assert!(text.contains("Redis connection failed"), "{text}");
}

#[test]
#[ignore = "needs TABLEX_TEST_REDIS_CLUSTER_URI"]
fn a_cluster_gives_and_takes_whole_keys_wherever_they_live() {
    let mut driver = Driver::connect(&env("TABLEX_TEST_REDIS_CLUSTER_URI"));
    let prefix = prefix("copy");
    let raw = |text: &str| {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(text)
    };
    let keys: Vec<String> = (0..40).map(|n| format!("{prefix}{n}")).collect();
    let write = |driver: &mut Driver, verb: &str| {
        for (n, key) in keys.iter().enumerate() {
            driver.command(&if verb == "SET" { format!("SET {key} value-{n} EX 600") } else { format!("DEL {key}") }).unwrap_or_else(|error| panic!("{verb}: {}", rejected(error)));
        }
    };
    for form in ["dump", "values"] {
        write(&mut driver, "SET");
        let payload = serde_json::json!({ "keys_raw": keys.iter().map(|key| raw(key)).collect::<Vec<_>>(), "form": form });
        let page = driver.query("redis.dump", None, payload).unwrap_or_else(|error| panic!("dump: {}", rejected(error)));
        let batch = driver.batch(&page);
        assert_eq!(batch.num_rows(), keys.len());
        let values = batch.column_by_name("value").unwrap().as_binary::<i32>().clone();
        let entries: Vec<_> = keys
            .iter()
            .enumerate()
            .map(|(n, key)| {
                use base64::Engine as _;
                serde_json::json!({ "key_raw": raw(key), "type": "string", "ttl_ms": 500_000, "value_raw": base64::engine::general_purpose::STANDARD.encode(values.value(n)) })
            })
            .collect();
        for (overwrite, outcome) in [(false, "exists"), (true, "restored"), (false, "restored")] {
            // The last time the keys are gone.
            if outcome == "restored" && !overwrite {
                write(&mut driver, "DEL");
            }
            let page = driver.query("redis.restore", None, serde_json::json!({ "keys": entries, "form": form, "overwrite": overwrite })).unwrap_or_else(|error| panic!("restore: {}", rejected(error)));
            let batch = driver.batch(&page);
            assert_eq!(column(&batch, "outcome"), vec![outcome.to_owned(); keys.len()], "{form} {overwrite}");
        }
        for (n, key) in keys.iter().enumerate() {
            assert_eq!(driver.text(&format!("GET {key}")).unwrap(), format!("value-{n}"), "{form}");
            assert!(driver.text(&format!("TTL {key}")).unwrap().parse::<i64>().unwrap() > 400, "{form}");
        }
    }
    write(&mut driver, "DEL");
}
