//! LIVE check of the agent write policy through the REAL `tablex-mcp` binary over stdio JSON-RPC,
//! against running PostgreSQL, MySQL and MariaDB servers. Ignored: it needs servers, the three real
//! drivers (built with `--features abi-v2`) and a `tablex-mcp` built WITHOUT the `test-credentials`
//! feature (`cargo build -p tablex-mcp`), so the app launcher is the production one.
//!
//! Environment (all required):
//! * `TABLEX_LIVE_MCP_BIN`: path of the `tablex-mcp` binary to drive.
//! * `TABLEX_LIVE_DRIVER_DIR`: folder holding `libdbengine_{postgres,mysql,mariadb}.so` (`.dylib`).
//! * `TABLEX_TEST_PG_URI`, `TABLEX_TEST_MYSQL_URI`, `TABLEX_TEST_MARIADB_URI`: the servers
//!   (`postgres://user:password@host:port/db`).
//!
//! Everything lives in a temporary `TABLEX_DATA_DIR` (own connection store, `settings.json`, audit
//! log, driver store); the user's keychain and stores are never read. The saved connections hold the
//! test password in their URI (`save_password` off), so no credential store is needed. The MCP client
//! here declares NO elicitation capability and no tablex app is running, so a question cannot be
//! put to anybody.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

use engine_agent::ports::RunRequest;
use engine_agent::{CancelToken, DriverSessionAdapter, Language, Limits, Session};
use engine_connect::connect::{Connector, RefusePrompts, TunnelPrompts};
use engine_driver_host::{InstalledDriverRecord, InstalledDriverStore};
use engine_storage::connection::{upsert_connection, SavedConnectionRecord};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const SCHEMA: &str = "tx_live_pol";

struct Reply {
    is_error: bool,
    /// The parsed text of the first content block (JSON for most results).
    body: Value,
    text: String,
}

impl Reply {
    fn code(&self) -> String {
        if !self.is_error {
            return "ok".into();
        }
        self.body["error"]["code"].as_str().unwrap_or("?").to_owned()
    }
    fn message(&self) -> String {
        self.body["error"]["message"].as_str().unwrap_or(&self.text).to_owned()
    }
    /// The value of the first cell of the first row.
    fn cell(&self) -> String {
        match &self.body["rows"][0][0] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        }
    }
}

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Value>,
    next: u64,
}

impl Mcp {
    fn start(bin: &str, data_dir: &Path, driver_dir: &Path, stderr: &Path) -> Self {
        let mut child = Command::new(bin)
            .env("TABLEX_DATA_DIR", data_dir)
            .env("TABLEX_DRIVER_DATA_DIR", driver_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(stderr).unwrap())
            .spawn()
            .expect("start tablex-mcp");
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if sender.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        let mut mcp = Self { child, stdin, lines, next: 1 };
        // No elicitation capability: this client cannot be asked anything.
        let init = mcp.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "live-policy", "version": "0"}}),
        );
        assert!(init.get("result").is_some(), "initialize: {init}");
        mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        mcp
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let message = self
                .lines
                .recv_timeout(Duration::from_secs(120))
                .expect("a response within 120 s");
            if message["id"] == json!(id) && message.get("method").is_none() {
                return message;
            }
            // A request or notification from the server: this client answers nothing.
        }
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Reply {
        let response = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        let result = response.get("result").unwrap_or_else(|| panic!("{tool}: {response}"));
        let text = result["content"][0]["text"].as_str().unwrap_or_default().to_owned();
        let mut body = serde_json::from_str(&text).unwrap_or(Value::Null);
        if body.is_null() {
            body = result.get("structuredContent").cloned().unwrap_or(Value::Null);
        }
        Reply { is_error: result["isError"] == json!(true), body, text }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct Report(Vec<(String, bool, String)>);

impl Report {
    fn check(&mut self, name: &str, ok: bool, evidence: impl Into<String>) {
        let evidence = evidence.into();
        eprintln!("{} {name}: {evidence}", if ok { "PASS" } else { "FAIL" });
        self.0.push((name.to_owned(), ok, evidence));
    }
}

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

fn dylib(dir: &Path, package: &str) -> PathBuf {
    dir.join(format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        package,
        std::env::consts::DLL_SUFFIX
    ))
}

fn private_dir() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    builder.prefix("txlive");
    builder.permissions(<std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700));
    builder.tempdir().unwrap()
}

fn record(id: &str, name: &str, db_type: &str, uri: &str, connection_type: &str) {
    upsert_connection(&SavedConnectionRecord {
        id: id.into(),
        name: name.into(),
        uri: uri.into(),
        db_type: db_type.into(),
        color_hex: "#34C759".into(),
        // The password is in the URI (a test server's); nothing is read from a credential store.
        save_password: false,
        save_proxy_password: false,
        network_settings_json: "{}".into(),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: connection_type.into(),
        overrides_json: json!({"agent.access": "read_write"}).to_string(),
    })
    .unwrap();
}

/// Runs statements through the connector itself, outside the agent policy (set-up and clean-up only).
fn admin(connector: &Connector, id: &str, statements: &[&str]) {
    let prompts: Arc<dyn TunnelPrompts> = Arc::new(RefusePrompts);
    let engine_connect::connect::OpenedConnection { session, handle, .. } =
        connector.open(id, &prompts).expect("admin session").into_parts();
    let adapter = DriverSessionAdapter::new(handle, session).expect("adapter");
    let limits = Limits::default();
    for sql in statements {
        let result = adapter.run(
            &RunRequest {
                language: Language::Sql,
                text: sql,
                database: None,
                limits: &limits,
                row_limit: 10,
                confirmed: true,
                read_only: false,
            },
            &CancelToken::new(),
        );
        if let Err(error) = result {
            eprintln!("admin `{sql}`: {error}");
        }
    }
    adapter.disconnect();
}

fn tablex_processes() -> String {
    let out = Command::new("pgrep").args(["-x", "tablex"]).output().expect("pgrep");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_settings(path: &Path, ask_every_change: Option<bool>) {
    let mut ai = json!({"agent_access": "read_write"});
    if let Some(on) = ask_every_change {
        ai["ask_every_change"] = json!(on);
    }
    std::fs::write(path, json!({"schema_version": 7, "ai": ai}).to_string()).unwrap();
}

#[test]
#[ignore = "live: needs TABLEX_LIVE_MCP_BIN, TABLEX_LIVE_DRIVER_DIR and the three TABLEX_TEST_*_URI servers"]
fn the_real_binary_applies_the_write_policy_live() {
    let bin = env("TABLEX_LIVE_MCP_BIN");
    let drivers_from = PathBuf::from(env("TABLEX_LIVE_DRIVER_DIR"));
    let servers = [
        ("postgresql", "dbengine_postgres", env("TABLEX_TEST_PG_URI")),
        ("mysql", "dbengine_mysql", env("TABLEX_TEST_MYSQL_URI")),
        ("mariadb", "dbengine_mariadb", env("TABLEX_TEST_MARIADB_URI")),
    ];

    let root = private_dir();
    let data_dir = root.path().join("data");
    let driver_dir = root.path().join("drivers");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::env::set_var(engine_storage::paths::DATA_DIR_ENV, &data_dir);
    engine_connect::platform::ensure_private_dirs().unwrap();
    let app_dir = engine_connect::platform::app_data_dir().unwrap();
    let settings = engine_connect::profile::default_settings_path().unwrap();
    write_settings(&settings, None);

    let store = Arc::new(InstalledDriverStore::new(driver_dir.clone()));
    for (id, package, _) in &servers {
        let path = dylib(&drivers_from, package);
        let sha256 = Sha256::digest(std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        store
            .save(InstalledDriverRecord { id: (*id).into(), path, sha256, ..Default::default() })
            .unwrap();
    }
    let ids = ["00000000-0000-4000-8000-0000000000a1", "00000000-0000-4000-8000-0000000000a2", "00000000-0000-4000-8000-0000000000a3"];
    let production = "00000000-0000-4000-8000-0000000000b1";
    let (pg, my, maria) = (ids[0], ids[1], ids[2]);
    for ((id, (kind, _, uri)), name) in ids.iter().zip(&servers).zip(["live pg", "live mysql", "live mariadb"]) {
        record(id, name, kind, uri, "");
    }
    record(production, "live pg production", "postgresql", &servers[0].2, "production");
    let connector = Connector::new(Arc::clone(&store)).with_settings_path(Some(settings.clone()));

    // Clean slate (also if an earlier run died half way).
    let clean = |connector: &Connector| {
        admin(connector, pg, &[&format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE")]);
        admin(connector, my, &["DROP PROCEDURE IF EXISTS tx_live_p", "DROP PROCEDURE IF EXISTS tx_live_danger", "DROP TABLE IF EXISTS tx_live_t", "DROP TABLE IF EXISTS tx_live_other"]);
        admin(connector, maria, &["DROP PROCEDURE IF EXISTS tx_live_p", "DROP PROCEDURE IF EXISTS tx_live_danger", "DROP TABLE IF EXISTS tx_live_t", "DROP TABLE IF EXISTS tx_live_other"]);
    };
    clean(&connector);
    admin(&connector, pg, &[&format!("CREATE SCHEMA {SCHEMA}")]);

    let before = tablex_processes();
    let mut report = Report::default();
    let mut mcp = Mcp::start(&bin, &data_dir, &driver_dir, &root.path().join("mcp.stderr"));

    for id in [pg, my, maria, production] {
        let opened = mcp.call("open_session", json!({"connection_id": id}));
        report.check(&format!("open_session {id}"), !opened.is_error, format!("{} access={}", opened.code(), opened.body["access"]));
    }

    // ---------------------------------------------------------------- case 1: PostgreSQL migration
    let script = format!(
        "CREATE TABLE {SCHEMA}.t(id int primary key, v text); \
         ALTER TABLE {SCHEMA}.t ADD COLUMN updated_at timestamptz NOT NULL DEFAULT now(); \
         CREATE OR REPLACE FUNCTION {SCHEMA}.set_updated_at() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.updated_at = now(); RETURN NEW; END $$; \
         CREATE TRIGGER trg BEFORE UPDATE ON {SCHEMA}.t FOR EACH ROW EXECUTE FUNCTION {SCHEMA}.set_updated_at();"
    );
    let batch = mcp.call("execute_batch", json!({"connection_id": pg, "script": script}));
    report.check(
        "1a pg execute_batch migration runs without a question",
        !batch.is_error && batch.body["ok"] == json!(true) && batch.body["statement_count"] == json!(4),
        format!("is_error={} ok={} count={} {}", batch.is_error, batch.body["ok"], batch.body["statement_count"], if batch.is_error { batch.message() } else { String::new() }),
    );
    let insert = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("INSERT INTO {SCHEMA}.t(id, v) VALUES (1, 'a')")}));
    let first = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("SELECT updated_at::text FROM {SCHEMA}.t WHERE id = 1")}));
    std::thread::sleep(Duration::from_millis(1100));
    let update = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("UPDATE {SCHEMA}.t SET v = 'b' WHERE id = 1")}));
    let second = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("SELECT updated_at::text FROM {SCHEMA}.t WHERE id = 1")}));
    report.check(
        "1b pg trigger exists and fires (updated_at changed after UPDATE)",
        !insert.is_error && !update.is_error && first.cell() != second.cell() && first.cell() != "null",
        format!("insert={} update={} before={} after={}", insert.code(), update.code(), first.cell(), second.cell()),
    );

    // The same through begin_transaction / execute_query / commit_transaction.
    let begin = mcp.call("begin_transaction", json!({"connection_id": pg}));
    let tx = begin.body["transaction_id"].as_str().unwrap_or_default().to_owned();
    let mut steps = vec![("begin", begin.code())];
    let tx_statements = [
        format!("CREATE TABLE {SCHEMA}.t2(id int primary key, v text, updated_at timestamptz NOT NULL DEFAULT now())"),
        format!("CREATE OR REPLACE FUNCTION {SCHEMA}.set_updated_at2() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.updated_at = now() + interval '1 day'; RETURN NEW; END $$"),
        format!("CREATE TRIGGER trg2 BEFORE UPDATE ON {SCHEMA}.t2 FOR EACH ROW EXECUTE FUNCTION {SCHEMA}.set_updated_at2()"),
        format!("INSERT INTO {SCHEMA}.t2(id, v) VALUES (1, 'a')"),
    ];
    for statement in &tx_statements {
        let reply = mcp.call("execute_query", json!({"connection_id": pg, "statement": statement, "transaction_id": tx}));
        steps.push(("stmt", if reply.is_error { format!("{}: {}", reply.code(), reply.message()) } else { "ok".into() }));
    }
    let commit = mcp.call("commit_transaction", json!({"transaction_id": tx}));
    steps.push(("commit", commit.code()));
    let all_ok = steps.iter().all(|(_, code)| code == "ok");
    report.check("1c pg transaction (begin, 3 DDL incl. plpgsql function, INSERT, commit) runs without a question", all_ok && commit.body["committed"] == json!(true), format!("{steps:?} committed={}", commit.body["committed"]));
    mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("UPDATE {SCHEMA}.t2 SET v = 'b' WHERE id = 1")}));
    let fired = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("SELECT (updated_at > now() + interval '12 hours')::text FROM {SCHEMA}.t2 WHERE id = 1")}));
    report.check("1d pg committed transaction's trigger fires", fired.cell() == "true", format!("trigger-shifted={}", fired.cell()));

    let tbatch = mcp.call("execute_batch", json!({"connection_id": pg, "use_transaction": true, "script": format!("CREATE TABLE {SCHEMA}.t3(id int primary key); INSERT INTO {SCHEMA}.t3 VALUES (1), (2)")}));
    let count = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("SELECT count(*) FROM {SCHEMA}.t3")}));
    report.check("1e pg execute_batch use_transaction runs without a question", !tbatch.is_error && tbatch.body["transaction"] == json!("committed") && count.cell() == "2", format!("{} transaction={} rows={}", tbatch.code(), tbatch.body["transaction"], count.cell()));

    // ---------------------------------------------------------------- case 2: PostgreSQL refusals
    let refused = |reply: &Reply| reply.is_error;
    let py = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("CREATE FUNCTION {SCHEMA}.py() RETURNS int LANGUAGE plpython3u AS $$ return 1 $$")}));
    report.check("2a plpython3u function refused", refused(&py), format!("{}: {}", py.code(), py.message()));
    let copy = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("CREATE FUNCTION {SCHEMA}.f1() RETURNS void LANGUAGE plpgsql AS $$ BEGIN COPY (SELECT 1) TO PROGRAM 'id'; END $$")}));
    report.check("2b plpgsql body with COPY ... TO PROGRAM refused", refused(&copy), format!("{}: {}", copy.code(), copy.message()));
    let exec = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("CREATE FUNCTION {SCHEMA}.f2() RETURNS void LANGUAGE plpgsql AS $$ BEGIN EXECUTE format('DROP TABLE %I', 't'); END $$")}));
    report.check("2c plpgsql body with EXECUTE format(...) refused", refused(&exec), format!("{}: {}", exec.code(), exec.message()));
    let made = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = '{SCHEMA}' AND p.proname IN ('py', 'f1', 'f2')")}));
    report.check("2d none of the refused functions exists", made.cell() == "0", format!("count={}", made.cell()));
    let drop_plain = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("DROP TABLE {SCHEMA}.t")}));
    report.check("2e DROP TABLE without dangerous refused", refused(&drop_plain), format!("{}: {}", drop_plain.code(), drop_plain.message()));
    let drop_flag = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("DROP TABLE {SCHEMA}.t"), "dangerous": true}));
    let after = tablex_processes();
    let still = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("SELECT count(*) FROM {SCHEMA}.t")}));
    let message = drop_flag.message();
    report.check(
        "2f DROP TABLE dangerous=true is asked, refused (client cannot ask, app not running), table kept",
        refused(&drop_flag) && still.cell() == "1",
        format!("{}: {message} | rows still there={}", drop_flag.code(), still.cell()),
    );
    report.check(
        "2g the app was NOT launched (TABLEX_DATA_DIR is set)",
        before == after && message.contains("TABLEX_DATA_DIR"),
        format!("tablex pids before=[{before}] after=[{after}]; message mentions TABLEX_DATA_DIR={}", message.contains("TABLEX_DATA_DIR")),
    );

    // ---------------------------------------------------------------- case 3: MySQL and MariaDB
    for (label, id) in [("mysql", my), ("mariadb", maria)] {
        let q = |mcp: &mut Mcp, statement: &str| mcp.call("execute_query", json!({"connection_id": id, "statement": statement}));
        let create = q(&mut mcp, "CREATE TABLE tx_live_t(id int primary key, v varchar(50))");
        q(&mut mcp, "INSERT INTO tx_live_t VALUES (1, 'a')");
        let trigger = q(&mut mcp, "CREATE TRIGGER tx_live_trg BEFORE UPDATE ON tx_live_t FOR EACH ROW BEGIN SET NEW.v = CONCAT(NEW.v, '!'); END");
        let update = q(&mut mcp, "UPDATE tx_live_t SET v = 'b' WHERE id = 1");
        let value = q(&mut mcp, "SELECT v FROM tx_live_t WHERE id = 1");
        report.check(
            &format!("3a {label} CREATE TRIGGER ... BEGIN ... END is one statement and works"),
            !create.is_error && !trigger.is_error && !update.is_error && value.cell() == "b!",
            format!("create={} trigger={} update={} v={}{}", create.code(), trigger.code(), update.code(), value.cell(), if trigger.is_error { format!(" ({})", trigger.message()) } else { String::new() }),
        );
        let procedure = q(&mut mcp, "CREATE PROCEDURE tx_live_p(IN n INT) BEGIN IF n > 0 THEN BEGIN DECLARE x INT DEFAULT 0; IF n > 1 THEN SET x = n * 2; ELSE SET x = n; END IF; INSERT INTO tx_live_t(id, v) VALUES (100 + n, CONCAT('p', x)); END; ELSE INSERT INTO tx_live_t(id, v) VALUES (100, 'zero'); END IF; END");
        let call = q(&mut mcp, "CALL tx_live_p(2)");
        let result = q(&mut mcp, "SELECT v FROM tx_live_t WHERE id = 102");
        report.check(
            &format!("3b {label} CREATE PROCEDURE with nested IF/BEGIN blocks works"),
            !procedure.is_error && result.cell() == "p4",
            format!("create={}{} call={}{} v={}", procedure.code(), if procedure.is_error { format!(" ({})", procedure.message()) } else { String::new() }, call.code(), if call.is_error { format!(" ({})", call.message()) } else { String::new() }, result.cell()),
        );
        q(&mut mcp, "CREATE TABLE tx_live_other(id int)");
        let danger = "CREATE PROCEDURE tx_live_danger() BEGIN DROP TABLE tx_live_other; END";
        let plain = q(&mut mcp, danger);
        let flagged = mcp.call("execute_query", json!({"connection_id": id, "statement": danger, "dangerous": true}));
        let exists = q(&mut mcp, "SELECT count(*) FROM information_schema.routines WHERE routine_schema = DATABASE() AND routine_name = 'tx_live_danger'");
        // Information only: the same hole through a trigger and through TRUNCATE in a procedure.
        let trig_delete = q(&mut mcp, "CREATE TRIGGER tx_live_trg2 AFTER INSERT ON tx_live_other FOR EACH ROW BEGIN DELETE FROM tx_live_t; END");
        let proc_truncate = q(&mut mcp, "CREATE PROCEDURE tx_live_danger2() BEGIN TRUNCATE TABLE tx_live_other; END");
        eprintln!("INFO {label}: trigger with DELETE-without-WHERE body -> {}; procedure with TRUNCATE body -> {}", trig_delete.code(), proc_truncate.code());
        q(&mut mcp, "DROP TRIGGER IF EXISTS tx_live_trg2").code();
        report.check(
            &format!("3c {label} procedure body with DROP TABLE is dangerous: refused without the flag, asked (and refused) with it, not created"),
            plain.is_error && flagged.is_error && exists.cell() == "0",
            format!("plain={}: {} | flagged={}: {} | created={}", plain.code(), plain.message(), flagged.code(), flagged.message(), exists.cell()),
        );
    }

    // ---------------------------------------------------------------- case 5: production type
    let prod = mcp.call("execute_query", json!({"connection_id": production, "statement": format!("INSERT INTO {SCHEMA}.t(id, v) VALUES (50, 'prod')")}));
    let prod_read = mcp.call("execute_query", json!({"connection_id": production, "statement": format!("SELECT count(*) FROM {SCHEMA}.t WHERE id = 50")}));
    report.check(
        "5 production-type connection: write refused, read still works, nothing written",
        prod.is_error && prod_read.cell() == "0",
        format!("{}: {} | read count={}", prod.code(), prod.message(), prod_read.cell()),
    );

    // ---------------------------------------------------------------- case 4: ask_every_change
    let plain_insert = format!("INSERT INTO {SCHEMA}.t(id, v) VALUES (2, 'plain')");
    let free = mcp.call("execute_query", json!({"connection_id": pg, "statement": &plain_insert}));
    write_settings(&settings, Some(true));
    let asked = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("INSERT INTO {SCHEMA}.t(id, v) VALUES (3, 'asked')")}));
    let rows = mcp.call("execute_query", json!({"connection_id": pg, "statement": format!("SELECT count(*) FROM {SCHEMA}.t WHERE id IN (2, 3)")}));
    let asked_message = asked.message();
    report.check(
        "4 ai.ask_every_change=true: plain INSERT refused with the cannot-ask message (before: ran)",
        !free.is_error && asked.is_error && rows.cell() == "1",
        format!("before={} after={}: {asked_message} | rows (2,3) present={}", free.code(), asked.code(), rows.cell()),
    );
    report.check(
        "4b still no app launched",
        tablex_processes() == before,
        format!("tablex pids=[{}]", tablex_processes()),
    );
    write_settings(&settings, None);

    // ---------------------------------------------------------------- audit
    std::thread::sleep(Duration::from_millis(700));
    let audit = std::fs::read_to_string(app_dir.join("audit.jsonl")).unwrap_or_default();
    let entries: Vec<Value> = audit.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
    let not_asked = entries.iter().filter(|e| e["approval"].as_str().is_some_and(|a| a.starts_with("not asked (access read_write)"))).count();
    let unasked_script = entries.iter().any(|e| {
        e["tool"] == json!("execute_batch")
            && e["approval"].as_str().is_some_and(|a| a.starts_with("not asked (access read_write)"))
    });
    report.check(
        "1f audit says `not asked (access read_write)` for the writes (incl. the batch)",
        not_asked >= 8 && unasked_script,
        format!("{not_asked} entries, execute_batch among them={unasked_script}; file {}", app_dir.join("audit.jsonl").display()),
    );
    for entry in entries.iter().filter(|e| e["approval"].is_string()) {
        eprintln!("AUDIT {} {} approval={} outcome={} stmt={}", entry["tool"], entry["connection_id"], entry["approval"], entry["outcome"], entry["statement"].as_str().unwrap_or("").chars().take(70).collect::<String>());
    }
    let stderr = std::fs::read_to_string(root.path().join("mcp.stderr")).unwrap_or_default();
    eprintln!("MCP STDERR:\n{stderr}");
    report.check(
        "0 the driven binary is the production build (no test-credentials) on the isolated data dir",
        !stderr.contains("TEST BUILD") && stderr.contains("using the data directory"),
        stderr.lines().take(3).collect::<Vec<_>>().join(" | "),
    );

    // ---------------------------------------------------------------- clean-up
    drop(mcp);
    clean(&connector);
    admin(&connector, my, &["DROP PROCEDURE IF EXISTS tx_live_danger2", "DROP TRIGGER IF EXISTS tx_live_trg", "DROP TRIGGER IF EXISTS tx_live_trg2"]);
    admin(&connector, maria, &["DROP PROCEDURE IF EXISTS tx_live_danger2", "DROP TRIGGER IF EXISTS tx_live_trg", "DROP TRIGGER IF EXISTS tx_live_trg2"]);
    // Nothing is left behind (checked through a fresh server process, read-only queries).
    let mut check = Mcp::start(&bin, &data_dir, &driver_dir, &root.path().join("mcp2.stderr"));
    for id in [pg, my, maria] {
        check.call("open_session", json!({"connection_id": id}));
    }
    let left_pg = check.call("execute_query", json!({"connection_id": pg, "statement": format!("SELECT count(*) FROM pg_namespace WHERE nspname = '{SCHEMA}'")})).cell();
    let sql = "SELECT (SELECT count(*) FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name LIKE 'tx\\_live%') + (SELECT count(*) FROM information_schema.routines WHERE routine_schema = DATABASE() AND routine_name LIKE 'tx\\_live%') + (SELECT count(*) FROM information_schema.triggers WHERE trigger_schema = DATABASE() AND trigger_name LIKE 'tx\\_live%')";
    let left_my = check.call("execute_query", json!({"connection_id": my, "statement": sql})).cell();
    let left_maria = check.call("execute_query", json!({"connection_id": maria, "statement": sql})).cell();
    report.check("6 clean-up: no scratch schema/table/trigger/procedure left (pg schemas, mysql objects, mariadb objects)", left_pg == "0" && left_my == "0" && left_maria == "0", format!("pg={left_pg} mysql={left_my} mariadb={left_maria}"));
    drop(check);
    let failed: Vec<_> = report.0.iter().filter(|(_, ok, _)| !ok).map(|(name, _, evidence)| format!("{name}: {evidence}")).collect();
    assert!(failed.is_empty(), "failed checks:\n{}", failed.join("\n"));
}
