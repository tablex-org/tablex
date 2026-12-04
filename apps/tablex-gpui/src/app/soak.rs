//! Memory soak of the real app (`--features soak`, `scripts/soak.sh`; never in a shipped build).
//!
//! With `TABLEX_SOAK=<minutes>` the real app (its window, renderer and drivers) runs a scripted loop of what a user does: connects to
//! SQLite and DuckDB fixture files, opens tables, runs queries, scrolls the grids, opens the value panel and the command palette,
//! runs Find Data, Schema Compare and Data Compare, moves results to a window of their own, closes and reopens tabs, disconnects and
//! reconnects. Every step goes through the method the UI calls for it. Each iteration ends in the state it started in; the process's
//! memory, threads, handles and the app's registries are sampled every 10 s and at the end of each iteration
//! (`crate::soak_report`), and a summary with a verdict is written when the time is up.
//!
//! Environment: `TABLEX_SOAK` (minutes), `TABLEX_SOAK_OUT` (where the CSV and the summary go), `TABLEX_SOAK_DRIVERS` (a folder with the
//! SQLite and DuckDB driver libraries) and `TABLEX_DATA_DIR` (a scratch data directory: the run refuses to start without one).

use super::*;
use crate::soak_report::{process_metrics, Phase, Recorder, Row};
use gpui::{AsyncWindowContext, Entity};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

const TICK: Duration = Duration::from_secs(10);

pub(crate) struct Config {
    minutes: f64,
    out: PathBuf,
    drivers: PathBuf,
}

static CONFIG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
/// When `main` reached `prepare`: the start of the process, for the start-up timings.
static PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Reads the environment before the app starts: `Ok(false)` when no soak was asked for. Makes secrets in-memory, installs the two
/// drivers in the scratch driver store and turns the update check off (the soak must not talk to the network).
pub(crate) fn prepare() -> Result<bool, String> {
    let _ = PROCESS_START.set(Instant::now());
    let Some(minutes) = std::env::var("TABLEX_SOAK").ok().filter(|value| !value.is_empty()) else { return Ok(false) };
    let minutes: f64 = minutes.parse().map_err(|_| format!("TABLEX_SOAK is minutes, not {minutes:?}"))?;
    let out = std::env::var_os("TABLEX_SOAK_OUT").map(PathBuf::from).filter(|path| path.is_absolute()).ok_or("TABLEX_SOAK_OUT must be an absolute path")?;
    let drivers = std::env::var_os("TABLEX_SOAK_DRIVERS").map(PathBuf::from).filter(|path| path.is_absolute()).ok_or("TABLEX_SOAK_DRIVERS must be an absolute path")?;
    // A scratch data directory, never the user's.
    let data = engine_storage::paths::data_dir_override().ok_or("TABLEX_DATA_DIR must name an absolute scratch directory")?;
    if dirs::data_dir().is_some_and(|real| real == data) || dirs::config_dir().is_some_and(|real| real == data) {
        return Err("TABLEX_DATA_DIR is the real data directory".into());
    }
    engine_connect::credentials::keep_secrets_in_memory();
    if let Err(error) = engine_connect::platform::ensure_private_dirs() {
        return Err(format!("the data directory cannot be made private: {error}"));
    }
    std::fs::create_dir_all(&out).map_err(|error| format!("{}: {error}", out.display()))?;
    let store_dir = crate::drivers::resolve_driver_data_dir().path;
    let store = engine_driver_host::InstalledDriverStore::new(&store_dir);
    let target = store_dir.join("soak-drivers");
    std::fs::create_dir_all(&target).map_err(|error| format!("{}: {error}", target.display()))?;
    for (id, library, schemes) in [("sqlite", "dbengine_sqlite", &["sqlite"][..]), ("duckdb", "dbengine_duckdb", &["duckdb"][..])] {
        let file = format!("{}{library}{}", std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
        let source = drivers.join(&file);
        let path = target.join(&file);
        std::fs::copy(&source, &path).map_err(|error| format!("{}: {error}", source.display()))?;
        let bytes = std::fs::read(&path).map_err(|error| error.to_string())?;
        use sha2::Digest;
        store
            .save(engine_driver_host::InstalledDriverRecord {
                id: id.into(),
                version: "0.0.0-soak".into(),
                sha256: hex::encode(sha2::Sha256::digest(&bytes)),
                path,
                team_id: "SOAK".into(),
                installed_at: "2026-11-29T00:00:00Z".into(),
                app_abi_version: 2,
                uri_schemes: schemes.iter().map(|scheme| scheme.to_string()).collect(),
                license: "MIT".into(),
                ..Default::default()
            })
            .map_err(|error| error.to_string())?;
    }
    if let Some(settings) = engine_connect::profile::default_settings_path().filter(|path| !path.exists()) {
        let _ = std::fs::create_dir_all(settings.parent().unwrap_or(Path::new(".")));
        // Exports go to the output folder, never to the user's Downloads.
        let text = serde_json::json!({
            "schema_version": crate::settings::SCHEMA_VERSION,
            "updates": { "check_automatically": false },
            "results": { "export": { "folder": out.join("exports").to_string_lossy() } },
        });
        std::fs::write(&settings, text.to_string()).map_err(|error| format!("{}: {error}", settings.display()))?;
    }
    let _ = CONFIG.set(Config { minutes, out, drivers });
    Ok(true)
}

/// Called with the first window of the app: starts the loop and the sampler on it.
pub(super) fn start(view: &Entity<AppRoot>, window: &mut Window, cx: &mut gpui::App) {
    let Some(config) = CONFIG.get() else { return };
    let recorder = match Recorder::create(&config.out) {
        Ok(recorder) => Rc::new(RefCell::new(recorder)),
        Err(error) => {
            eprintln!("soak: cannot write to {}: {error}", config.out.display());
            std::process::exit(2);
        }
    };
    let started = Instant::now();
    let iteration = Rc::new(std::cell::Cell::new(0u32));
    let sampler = Sampler { view: view.clone(), recorder: recorder.clone(), started, iteration: iteration.clone() };
    window.spawn(cx, { let sampler = sampler.clone(); async move |cx| sampler.ticks(cx).await }).detach();
    let view = view.clone();
    window.spawn(cx, async move |cx| run(view, config, recorder, sampler, iteration, started, cx).await).detach();
}

#[derive(Clone)]
struct Sampler {
    view: Entity<AppRoot>,
    recorder: Rc<RefCell<Recorder>>,
    started: Instant,
    iteration: Rc<std::cell::Cell<u32>>,
}

impl Sampler {
    async fn ticks(&self, cx: &mut AsyncWindowContext) {
        loop {
            cx.background_executor().timer(TICK).await;
            self.sample(Phase::Tick, cx);
        }
    }

    fn sample(&self, phase: Phase, cx: &mut AsyncWindowContext) {
        let Some(metrics) = process_metrics() else { return };
        let counts = self.view.update_in(cx, |this, _, cx| this.soak_counts(cx)).unwrap_or_default();
        self.recorder.borrow_mut().record(Row { t_secs: self.started.elapsed().as_secs_f64(), iteration: self.iteration.get(), phase, metrics, counts });
    }
}

/// One fixture database: a saved connection on a file.
#[derive(Clone)]
struct Fixture {
    key: String,
    kind: ConnectionKind,
    path: PathBuf,
    database: String,
    schema: String,
    /// Differs from the other of its pair (a column and a table less, rows changed), for the compares.
    variant_b: bool,
}

impl Fixture {
    fn node(&self) -> NavigatorNodeId {
        NavigatorNodeId::Connection { connection: self.key.clone() }
    }
    fn database_node(&self) -> NavigatorNodeId {
        NavigatorNodeId::Database { connection: self.key.clone(), database: self.database.clone() }
    }
    fn schema_node(&self) -> NavigatorNodeId {
        NavigatorNodeId::Schema { connection: self.key.clone(), database: self.database.clone(), schema: self.schema.clone() }
    }
    fn tables_node(&self) -> NavigatorNodeId {
        crate::navigator::object_group_id(&self.key, &self.database, &self.schema, crate::navigator::ObjectGroup::Tables)
    }
    fn namespace(&self) -> super::data_transfer::Namespace {
        super::data_transfer::Namespace { connection: self.key.clone(), database: self.database.clone(), schema: self.schema.clone() }
    }
}

struct Run<'a> {
    view: &'a Entity<AppRoot>,
    recorder: &'a Rc<RefCell<Recorder>>,
    iteration: &'a std::cell::Cell<u32>,
}

impl Run<'_> {
    async fn pause(&self, cx: &mut AsyncWindowContext, millis: u64) {
        cx.background_executor().timer(Duration::from_millis(millis)).await;
    }

    /// Calls `step` until it says it is done (it may update any entity but the app itself, which `until` is for); a step that
    /// does not finish in `secs` is a failure of the run.
    async fn until_cx(&self, cx: &mut AsyncWindowContext, label: &str, secs: u64, mut step: impl FnMut(&mut AsyncWindowContext) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if step(cx) {
                return true;
            }
            if Instant::now() > deadline {
                self.fail(format!("{label}: not finished after {secs} s"));
                return false;
            }
            self.pause(cx, 10).await;
        }
    }

    /// Calls `step` on the app until it says it is done; a step that does not finish in `secs` is a failure of the run.
    async fn until(&self, cx: &mut AsyncWindowContext, label: &str, secs: u64, mut step: impl FnMut(&mut AppRoot, &mut Window, &mut Context<AppRoot>) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if self.view.update_in(cx, |this, window, cx| step(this, window, cx)).unwrap_or(true) {
                return true;
            }
            if Instant::now() > deadline {
                self.fail(format!("{label}: not finished after {secs} s"));
                return false;
            }
            self.pause(cx, 10).await;
        }
    }

    /// The timing of a step (`steps.csv`).
    fn log_step(&self, name: &str, started: Instant, extra: f64) {
        self.recorder.borrow_mut().step(self.iteration.get(), name, started.elapsed().as_secs_f64() * 1000.0, extra);
    }

    fn fail(&self, message: String) {
        let message = format!("iteration {}: {message}", self.iteration.get());
        eprintln!("soak: FAILED {message}");
        self.recorder.borrow_mut().failures.push(message);
    }

    async fn run_on_session(&self, cx: &mut AsyncWindowContext, fixture: &Fixture, script: String) -> bool {
        let session = self.view.update_in(cx, |this, _, _| this.driver_runtime.sessions.get(&fixture.key).cloned()).ok().flatten();
        let Some(session) = session else { return false };
        cx.background_executor().spawn(async move { smol::unblock(move || soak_exec(&session, &script)).await }).await
    }

    /// Expands the fixture's tree down to its tables (what the sidebar shows after a user opens the connection).
    async fn expand(&self, cx: &mut AsyncWindowContext, fixture: &Fixture) {
        for node in [fixture.node(), fixture.database_node(), fixture.schema_node(), fixture.tables_node()] {
            let id = node.clone();
            let label = format!("expanding {node:?}");
            self.until(cx, &label, 60, move |this, _, cx| {
                if this.navigator.has_loaded_children(&id) {
                    let expanded = this.navigator.visible_index(&id).and_then(|index| this.navigator.visible_row_at(index)).is_some_and(|row| row.expanded);
                    if !expanded {
                        if let Some(request) = this.navigator.toggle_expansion(&id).request {
                            this.ensure_connected_then_load(request, cx);
                        }
                    }
                    return true;
                }
                let loading = this.navigator.visible_index(&id).and_then(|index| this.navigator.visible_row_at(index)).is_some_and(|row| matches!(row.load, Some(crate::navigator::NodeLoadState::Loading)));
                if !loading {
                    if let Some(request) = this.navigator.toggle_expansion(&id).request {
                        this.ensure_connected_then_load(request, cx);
                    }
                }
                false
            })
            .await;
        }
    }

    async fn connect(&self, cx: &mut AsyncWindowContext, fixture: &Fixture) -> bool {
        let key = fixture.key.clone();
        let started = self.view.update_in(cx, |this, _, cx| this.ensure_connected(key.clone(), None, cx)).is_ok();
        let key = fixture.key.clone();
        started
            && self
                .until(cx, "connecting", 90, move |this, _, _| match this.sessions.status(&key) {
                    ConnectionStatus::Connected => true,
                    ConnectionStatus::Failed(message) => {
                        eprintln!("soak: connect failed: {message}");
                        true
                    }
                    _ => false,
                })
                .await
    }

    /// The query tab of `tab` has finished (rows or an error).
    async fn tab_done(&self, cx: &mut AsyncWindowContext, label: &str, tab: u64, secs: u64) -> bool {
        self.until(cx, label, secs, move |this, _, _| this.workspace.runtime(tab).is_some_and(|runtime| runtime.has_run() && runtime.query.can_run())).await
    }

    fn rows(&self, cx: &mut AsyncWindowContext, tab: u64) -> usize {
        self.view.update_in(cx, |this, _, _| this.grid(tab).row_count()).unwrap_or(0)
    }

    fn active(&self, cx: &mut AsyncWindowContext) -> u64 {
        self.view.update_in(cx, |this, _, _| this.workspace.active_tab().map(|tab| tab.id).unwrap_or_default()).unwrap_or_default()
    }

    /// Opens a table's data tab from the sidebar tree and waits for its first page.
    async fn open_table(&self, cx: &mut AsyncWindowContext, fixture: &Fixture, table: &str) -> u64 {
        let (f, table_name) = (fixture.clone(), table.to_owned());
        let _ = self.view.update_in(cx, |this, _, cx| this.open_sql_object_tab(&table_name, &f.key, &f.database, &f.schema, &table_name, cx));
        let tab = self.active(cx);
        self.tab_done(cx, &format!("opening {table}"), tab, 120).await;
        tab
    }

    /// A new SQL tab on the fixture's schema (the sidebar's New Query), running `sql` with room for `limit` rows.
    async fn run_sql(&self, cx: &mut AsyncWindowContext, fixture: &Fixture, sql: &str, limit: i64) -> u64 {
        let (f, sql) = (fixture.clone(), sql.to_owned());
        let _ = self.view.update_in(cx, |this, _, cx| {
            this.open_new_query_for_node(&f.schema_node(), cx);
            if let Some(tab) = this.workspace.active_tab().map(|tab| tab.id) {
                if let Some(entry) = this.workspace.tab_mut(tab) {
                    entry.sql = sql;
                    entry.output_limit = limit;
                }
                if let Some(runtime) = this.workspace.runtime_mut(tab) {
                    runtime.pagination = crate::query::PaginationState::new(limit);
                }
                this.run_active_tab_query(cx);
            }
        });
        let tab = self.active(cx);
        self.tab_done(cx, "running SQL", tab, 180).await;
        tab
    }

    /// Scrolls the grid of `tab` down, across and back the way a user drags the scrollbars.
    async fn scroll(&self, cx: &mut AsyncWindowContext, tab: u64, label: &str) {
        let (started, frames) = (Instant::now(), frame_count());
        self.scroll_steps(cx, tab).await;
        // The frames drawn while scrolling: the scroll takes the same time every run, so the count is the frame rate.
        self.log_step(label, started, (frame_count() - frames) as f64);
    }

    async fn scroll_steps(&self, cx: &mut AsyncWindowContext, tab: u64) {
        let rows = self.rows(cx, tab);
        for row in [0, rows / 4, rows / 2, rows.saturating_sub(1), rows / 3, 0] {
            let _ = self.view.update_in(cx, |this, _, cx| {
                this.view(tab).grid_scroll.scroll_to_item(row, gpui::ScrollStrategy::Top);
                this.notify_tab(tab, cx);
            });
            self.pause(cx, 250).await;
        }
        let columns = self.view.update_in(cx, |this, _, _| this.display_column_count(tab)).unwrap_or(0);
        for column in [columns / 2, columns.saturating_sub(1), columns / 3, 0] {
            let _ = self.view.update_in(cx, |this, _, cx| {
                this.view_mut(tab).scroll_to_column(column);
                this.notify_tab(tab, cx);
            });
            self.pause(cx, 250).await;
        }
    }

    /// Selects cells and opens and closes the value panel on each (text, blob and JSON columns).
    async fn value_panel(&self, cx: &mut AsyncWindowContext, tab: u64) {
        let columns = self.view.update_in(cx, |this, _, _| this.display_column_count(tab)).unwrap_or(0);
        for column in 0..columns.min(6) {
            let _ = self.view.update_in(cx, |this, _, cx| {
                if this.grid(tab).row_count() == 0 {
                    return;
                }
                this.view(tab).grid_ui.selection.borrow_mut().select(CellPosition { row: 7, column });
                this.open_cell_detail_tab(tab, crate::cell_detail::CellDetailTab::Details, cx);
                this.notify_tab(tab, cx);
            });
            self.pause(cx, 300).await;
        }
        let _ = self.view.update_in(cx, |this, _, cx| {
            this.open_cell_detail_tab(tab, crate::cell_detail::CellDetailTab::Row, cx);
        });
        self.pause(cx, 300).await;
        let _ = self.view.update_in(cx, |this, _, cx| this.close_cell_detail_panel(tab, cx));
        self.pause(cx, 200).await;
    }

    async fn close(&self, cx: &mut AsyncWindowContext, tab: u64) {
        let _ = self.view.update_in(cx, |this, _, cx| this.close_tab(tab, cx));
        self.pause(cx, 300).await;
    }
}

/// Runs `script` on `session` (the statements one after the other); `false` when one failed.
fn soak_exec(session: &Arc<engine_driver_host::SharedDriverSession>, script: &str) -> bool {
    let Ok(runner) = session.query_runner() else { return false };
    let request = serde_json::to_string(&engine_driver_api::QueryRequest {
        kind: "sql".into(),
        operation_id: runner.operation_id(),
        database: None,
        object: None,
        offset: 0,
        limit: 0,
        payload: serde_json::json!({ "sql": script, "confirmed": true }),
    })
    .unwrap_or_default();
    match runner.open_query(&request) {
        Ok(page) => {
            runner.release_page(page.page_id);
            true
        }
        Err(error) => {
            eprintln!("soak: fixture script failed: {error}");
            false
        }
    }
}

fn sqlite_script(variant_b: bool) -> String {
    let rows = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < ";
    let mut sql = format!(
        "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT, {bio}meta TEXT, avatar BLOB, created TEXT);
         {rows}2000) INSERT INTO customers SELECT i, 'customer '||i, 'c'||i||'@example.test', {bio_value}json_object('id', i, 'tags', json_array('a','b', i % 7), 'nested', json_object('k', i * 2)), randomblob(256), datetime('2024-01-01', '+'||i||' minutes') FROM n;
         CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), status TEXT, total REAL, note TEXT, placed TEXT);
         {rows}20000) INSERT INTO orders SELECT i, 1 + i % 2000, CASE i % 3 WHEN 0 THEN 'paid' WHEN 1 THEN 'new' ELSE 'shipped' END, i * 1.25, 'order note '||i, datetime('2024-02-01', '+'||i||' minutes') FROM n;
         CREATE TABLE big(id INTEGER PRIMARY KEY, name TEXT, note TEXT, payload BLOB, meta TEXT, amount REAL, created TEXT, flag INTEGER, c01 TEXT, c02 TEXT, c03 TEXT, c04 TEXT, c05 TEXT, c06 TEXT, c07 TEXT, c08 TEXT, c09 TEXT, c10 TEXT, c11 TEXT, c12 TEXT);
         {rows}100000) INSERT INTO big SELECT i, 'name '||i, substr(replace(hex(zeroblob(100)), '00', 'lorem ipsum '), 1, 400), randomblob(512), json_object('id', i, 'tags', json_array('x','y'), 'deep', json_object('a', json_object('b', i))), i / 7.0, datetime('2024-03-01', '+'||i||' seconds'), i % 2, 'c01-'||i, 'c02-'||i, 'c03-'||i, 'c04-'||i, 'c05-'||i, 'c06-'||i, 'c07-'||i, 'c08-'||i, 'c09-'||i, 'c10-'||i, 'c11-'||i, 'c12-'||i FROM n;
         CREATE INDEX big_name ON big(name);",
        bio = if variant_b { "" } else { "bio TEXT, " },
        bio_value = if variant_b { "" } else { "substr(replace(hex(zeroblob(60)), '00', 'lorem ipsum '), 1, 300), " },
    );
    if variant_b {
        sql.push_str("UPDATE orders SET total = total + 1 WHERE id % 400 = 0; DELETE FROM orders WHERE id % 401 = 0; INSERT INTO orders VALUES (20001, 1, 'new', 1.0, 'only here', '2025-01-01');");
    } else {
        sql.push_str("CREATE INDEX orders_customer ON orders(customer_id); CREATE TABLE tags(id INTEGER PRIMARY KEY, label TEXT); INSERT INTO tags VALUES (1,'a'),(2,'b'),(3,'c');");
    }
    sql
}

fn duckdb_script(variant_b: bool, json: bool) -> String {
    let (json_type, json_value) = if json {
        ("JSON", "json_object('id', i, 'tags', json_array('a','b', i % 7), 'nested', json_object('k', i * 2))")
    } else {
        ("VARCHAR", "'{\"id\":' || i || ',\"tags\":[\"a\",\"b\"]}'")
    };
    let mut sql = format!(
        "CREATE TABLE customers(id INTEGER PRIMARY KEY, name VARCHAR NOT NULL, email VARCHAR, {bio}meta {json_type}, avatar BLOB, created TIMESTAMP);
         INSERT INTO customers SELECT i, 'customer '||i, 'c'||i||'@example.test', {bio_value}{json_value}, encode(repeat('x', 200) || i::VARCHAR), TIMESTAMP '2024-01-01' + to_minutes(i::BIGINT) FROM range(1, 2001) t(i);
         CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), status VARCHAR, total DOUBLE, note VARCHAR, placed TIMESTAMP);
         INSERT INTO orders SELECT i, 1 + i % 2000, CASE i % 3 WHEN 0 THEN 'paid' WHEN 1 THEN 'new' ELSE 'shipped' END, i * 1.25, 'order note '||i, TIMESTAMP '2024-02-01' + to_minutes(i::BIGINT) FROM range(1, 20001) t(i);
         CREATE TABLE big(id INTEGER PRIMARY KEY, name VARCHAR, note VARCHAR, payload BLOB, meta {json_type}, amount DOUBLE, created TIMESTAMP, flag INTEGER, c01 VARCHAR, c02 VARCHAR, c03 VARCHAR, c04 VARCHAR, c05 VARCHAR, c06 VARCHAR, c07 VARCHAR, c08 VARCHAR, c09 VARCHAR, c10 VARCHAR, c11 VARCHAR, c12 VARCHAR);
         INSERT INTO big SELECT i, 'name '||i, repeat('lorem ipsum ', 33), encode(repeat('p', 500) || i::VARCHAR), {json_value}, i / 7.0, TIMESTAMP '2024-03-01' + to_seconds(i::BIGINT), i % 2, 'c01-'||i, 'c02-'||i, 'c03-'||i, 'c04-'||i, 'c05-'||i, 'c06-'||i, 'c07-'||i, 'c08-'||i, 'c09-'||i, 'c10-'||i, 'c11-'||i, 'c12-'||i FROM range(1, 100001) t(i);",
        bio = if variant_b { "" } else { "bio VARCHAR, " },
        bio_value = if variant_b { "" } else { "repeat('lorem ipsum ', 20), " },
    );
    if variant_b {
        sql.push_str("UPDATE orders SET total = total + 1 WHERE id % 400 = 0; DELETE FROM orders WHERE id % 401 = 0; INSERT INTO orders VALUES (20001, 1, 'new', 1.0, 'only here', TIMESTAMP '2025-01-01');");
    } else {
        sql.push_str("CREATE TABLE tags(id INTEGER PRIMARY KEY, label VARCHAR); INSERT INTO tags VALUES (1,'a'),(2,'b'),(3,'c');");
    }
    sql
}

async fn run(view: Entity<AppRoot>, config: &'static Config, recorder: Rc<RefCell<Recorder>>, sampler: Sampler, iteration: Rc<std::cell::Cell<u32>>, started: Instant, cx: &mut AsyncWindowContext) {
    let run = Run { view: &view, recorder: &recorder, iteration: &iteration };
    let deadline = started + Duration::from_secs_f64(config.minutes * 60.0);
    // The first frames and the driver store's first read.
    run.until(cx, "first frame", 60, |_, _, _| frame_count() > 0).await;
    let first_frame = PROCESS_START.get().map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0);
    recorder.borrow_mut().step(0, "start_to_first_frame", first_frame, 0.0);
    run.until(cx, "start-up", 60, |this, _, _| this.driver_ui.installed_loaded).await;
    let installed = PROCESS_START.get().map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0);
    recorder.borrow_mut().step(0, "start_to_drivers_known", installed, 0.0);
    run.pause(cx, 1500).await;

    // The fixtures: two SQLite files and two DuckDB files, the second of each pair a little different.
    let fixtures_dir = config.out.join("fixtures");
    let _ = std::fs::remove_dir_all(&fixtures_dir);
    let _ = std::fs::create_dir_all(&fixtures_dir);
    let mut fixtures = Vec::new();
    for (name, kind, variant_b) in [("soaksa", ConnectionKind::Sqlite, false), ("soaksb", ConnectionKind::Sqlite, true), ("soakda", ConnectionKind::Duckdb, false), ("soakdb", ConnectionKind::Duckdb, true)] {
        let extension = if kind == ConnectionKind::Sqlite { "sqlite" } else { "duckdb" };
        let path = fixtures_dir.join(format!("{name}.{extension}"));
        let id = uuid::Uuid::new_v4();
        let scheme = kind.expected_scheme();
        let saved = SavedConnection { id, name: name.into(), uri: format!("{scheme}://{}", path.display()), kind, save_password: false, is_pinned: false, disabled: false, ssh_tunnel: false, preset: None };
        let _ = view.update_in(cx, |this, _, cx| {
            this.saved_connections.push(saved);
            this.navigator.set_connections(this.saved_connections.clone());
            this.sync_sidebar_connections(cx);
        });
        let (database, schema) = if kind == ConnectionKind::Sqlite { ("main".to_owned(), "main".to_owned()) } else { (name.to_owned(), "main".to_owned()) };
        fixtures.push(Fixture { key: id.to_string(), kind, path, database, schema, variant_b });
    }
    for fixture in &fixtures {
        println!("soak: connecting {}, threads {:?}", fixture.path.display(), process_metrics().map(|metrics| metrics.threads));
        if !run.connect(cx, fixture).await {
            run.fail(format!("setup: {} did not connect", fixture.path.display()));
            finish(&recorder, &sampler, cx, config);
            return;
        }
        let script = match fixture.kind {
            ConnectionKind::Sqlite => sqlite_script(fixture.variant_b),
            _ => {
                let json = run.run_on_session(cx, fixture, "SELECT json_object('a', 1)".into()).await;
                duckdb_script(fixture.variant_b, json)
            }
        };
        if !run.run_on_session(cx, fixture, script).await {
            run.fail(format!("setup: seeding {} failed", fixture.path.display()));
            finish(&recorder, &sampler, cx, config);
            return;
        }
        println!("soak: seeded {}, threads {:?}", fixture.path.display(), process_metrics().map(|metrics| metrics.threads));
        run.expand(cx, fixture).await;
        println!("soak: expanded {}, threads {:?}", fixture.path.display(), process_metrics().map(|metrics| metrics.threads));
    }
    run.pause(cx, 2000).await;
    let baseline_tabs: Vec<u64> = view.update_in(cx, |this, _, _| this.workspace.tabs().iter().map(|tab| tab.id).collect()).unwrap_or_default();
    sampler.sample(Phase::Baseline, cx);
    println!("soak: setup done, baseline sampled; looping for {} min", config.minutes);

    let [sqlite_a, sqlite_b, duck_a, duck_b] = <[Fixture; 4]>::try_from(fixtures).unwrap_or_else(|_| unreachable!("four fixtures"));
    // `TABLEX_SOAK_STEPS=tables,sql,palette,find,schema,data,reopen,reconnect` (`tables` is `open`, `scroll` and `panel` together) runs some of the steps only (to tell which one grows).
    let steps: Vec<String> = std::env::var("TABLEX_SOAK_STEPS").unwrap_or_default().split(',').filter(|step| !step.is_empty()).map(str::to_owned).collect();
    let on = |step: &str| steps.is_empty() || steps.iter().any(|known| known == step);
    // `TABLEX_SOAK_HEAP_DUMPS=10,60`: a jemalloc heap profile (live allocations by call stack) at the end of those iterations, when the
    // process runs under jemalloc with profiling (`LD_PRELOAD=libjemalloc.so.2 MALLOC_CONF=prof:true,prof_active:true`); `jeprof --base`
    // between two of them shows what grows.
    let heap_dumps: Vec<u32> = std::env::var("TABLEX_SOAK_HEAP_DUMPS").unwrap_or_default().split(',').filter_map(|n| n.trim().parse().ok()).collect();
    while Instant::now() < deadline {
        iteration.set(iteration.get() + 1);
        let n = iteration.get();
        let t0 = Instant::now();

        if on("tables") || on("scroll") || on("panel") || on("open") {
            // Tables: the first page, the grid scrolled both ways, the value panel on text, blob and JSON cells.
            for fixture in [&sqlite_a, &duck_a] {
                let tab = run.open_table(cx, fixture, "big").await;
                if n == 1 {
                    println!("soak: the table tab of {} showed {} rows", fixture.database, run.rows(cx, tab));
                }
                if on("tables") || on("scroll") {
                    run.scroll(cx, tab, "scroll_table_200_rows").await;
                }
                if on("tables") || on("panel") {
                    run.value_panel(cx, tab).await;
                }
                run.close(cx, tab).await;
            }

        }
        // Finer steps to tell what a SQL tab leaves behind: `q-open` (an empty SQL tab), `q-small` (it runs a one-row query),
        // `q-big` (100k rows), `q-export` (and exports them), `q-window` (and moves them to a window).
        if on("q-open") {
            let f = sqlite_a.clone();
            let _ = view.update_in(cx, |this, _, cx| this.open_new_query_for_node(&f.schema_node(), cx));
            let tab = run.active(cx);
            run.pause(cx, 600).await;
            run.close(cx, tab).await;
        }
        if on("q-small") {
            let tab = run.run_sql(cx, &sqlite_a, "SELECT 1", 1000).await;
            run.pause(cx, 300).await;
            run.close(cx, tab).await;
        }
        if on("q-big") || on("q-export") || on("q-window") {
            let tab = run.run_sql(cx, &sqlite_a, "SELECT * FROM big", 100_000).await;
            if on("q-export") {
                let _ = view.update_in(cx, |this, window, cx| this.export_context_selection(tab, results::export::ContextExportFormat::Csv, true, window, cx));
                run.until(cx, "export", 120, |_, window, cx| window.has_active_dialog(cx)).await;
                let _ = view.update_in(cx, |_, window, cx| window.close_dialog(cx));
                let _ = std::fs::remove_dir_all(config.out.join("exports"));
                run.pause(cx, 300).await;
            }
            if on("q-window") {
                let _ = view.update_in(cx, |this, _, cx| this.set_results_place(tab, results::placement::ResultsPlace::Window, cx));
                run.pause(cx, 2000).await;
                let _ = view.update_in(cx, |this, _, cx| this.bring_results_back(tab, cx));
                run.pause(cx, 500).await;
            }
            run.close(cx, tab).await;
        }
        if on("sql") {
            // Queries with large results, and the results in a window of their own.
            let started = Instant::now();
            let tab = run.run_sql(cx, &sqlite_a, "SELECT * FROM big", 100_000).await;
            run.log_step("sqlite_100k_rows_load", started, run.rows(cx, tab) as f64);
            if n == 1 {
                println!("soak: the SQLite query showed {} rows", run.rows(cx, tab));
            }
            run.scroll(cx, tab, "scroll_100k_rows").await;
            // The whole page to a CSV file: collected on the UI thread, formatted and written on a background one.
            let started = Instant::now();
            let _ = view.update_in(cx, |this, window, cx| this.export_context_selection(tab, results::export::ContextExportFormat::Csv, true, window, cx));
            let finished = run.until(cx, "export", 120, |_, window, cx| window.has_active_dialog(cx)).await;
            run.log_step("export_csv_100k_rows", started, if finished { 1.0 } else { 0.0 });
            let _ = view.update_in(cx, |_, window, cx| window.close_dialog(cx));
            // 70 MB a file: not kept.
            let _ = std::fs::remove_dir_all(config.out.join("exports"));
            run.pause(cx, 300).await;
            let _ = view.update_in(cx, |this, _, cx| this.set_results_place(tab, results::placement::ResultsPlace::Window, cx));
            run.pause(cx, 2000).await;
            let _ = view.update_in(cx, |this, _, cx| this.bring_results_back(tab, cx));
            run.pause(cx, 500).await;
            run.close(cx, tab).await;
            let started = Instant::now();
            let tab = run.run_sql(cx, &duck_a, "SELECT * FROM big ORDER BY id DESC", 50_000).await;
            run.log_step("duckdb_50k_rows_load", started, run.rows(cx, tab) as f64);
            if n == 1 {
                println!("soak: the DuckDB query showed {} rows", run.rows(cx, tab));
            }
            run.scroll(cx, tab, "scroll_50k_rows").await;
            run.close(cx, tab).await;
        }
        if on("palette") {
            // The command palette.
            for _ in 0..3 {
                let _ = view.update_in(cx, |this, window, cx| this.toggle_command_palette(window, cx));
                run.pause(cx, 500).await;
                let _ = view.update_in(cx, |this, window, cx| this.toggle_command_palette(window, cx));
                run.pause(cx, 500).await;
            }

        }
        if on("find") {
            // Find Data on a SQLite and a DuckDB schema.
            for fixture in [&sqlite_a, &duck_a] {
                let namespace = fixture.namespace();
                let _ = view.update_in(cx, |this, window, cx| this.open_find_data(namespace, window, cx));
                let tab = run.active(cx);
                let find = view.update_in(cx, |this, _, _| this.find_datas.get(&tab).cloned()).ok().flatten();
                if let Some(find) = find {
                    let mut started = false;
                    run.until_cx(cx, "find data", 60, |cx| {
                        if !started {
                            started = find.update_in(cx, |find, window, cx| find.soak_search("customer 777", window, cx)).unwrap_or(false);
                            return false;
                        }
                        let phase = find.read_with(cx, |find, _| find.soak_phase());
                        phase == "done" || phase.starts_with("failed")
                    })
                    .await;
                }
                run.close(cx, tab).await;
            }

        }
        // Schema Compare and Data Compare of the two files of each engine.
        for (a, b) in [(&sqlite_a, &sqlite_b), (&duck_a, &duck_b)] {
            if on("schema") {
                let (source, target) = (a.namespace(), b.namespace());
                let _ = view.update_in(cx, |this, window, cx| this.open_schema_compare(source, Some(target), window, cx));
                let tab = run.active(cx);
                let compare = view.update_in(cx, |this, _, _| this.schema_compares.get(&tab).cloned()).ok().flatten();
                if let Some(compare) = compare {
                    let mut started = false;
                    let mut began = Instant::now();
                    run.until_cx(cx, "schema compare", 120, |cx| {
                        if !started {
                            let _ = compare.update(cx, |compare, cx| compare.soak_compare(cx));
                            started = true;
                            began = Instant::now();
                            return false;
                        }
                        let phase = compare.read_with(cx, |compare, _| compare.soak_phase());
                        phase == "ready" || phase.starts_with("failed")
                    })
                    .await;
                    run.log_step(&format!("schema_compare_{}", a.kind.expected_scheme()), began, 0.0);
                }
                run.pause(cx, 500).await;
                run.close(cx, tab).await;

            }
            if on("data") {
                let source = a.namespace();
                let _ = view.update_in(cx, |this, window, cx| this.open_data_compare(source, "orders".into(), window, cx));
                let tab = run.active(cx);
                let target_key = b.key.clone();
                let compare = view.update_in(cx, |this, _, _| this.data_compares.get(&tab).cloned()).ok().flatten();
                if let Some(compare) = compare {
                    let mut stage = 0;
                    let mut began = Instant::now();
                    run.until_cx(cx, "data compare", 180, |cx| {
                        let phase = compare.read_with(cx, |compare, _| compare.soak_phase());
                        match stage {
                            // Pick the other file as the target, then wait for its tables.
                            0 if phase == "ready" || phase == "loading" => {
                                let _ = compare.update_in(cx, |compare, window, cx| compare.soak_target(&target_key, window, cx));
                                stage = 1;
                                false
                            }
                            1 if phase == "ready" => {
                                let _ = compare.update_in(cx, |compare, window, cx| compare.soak_compare(window, cx));
                                stage = 2;
                                began = Instant::now();
                                false
                            }
                            2 if phase == "done" => true,
                            _ => phase.starts_with("failed") && {
                                eprintln!("soak: data compare: {phase}");
                                true
                            },
                        }
                    })
                    .await;
                    run.log_step(&format!("data_compare_orders_20k_{}", a.kind.expected_scheme()), began, 0.0);
                }
                run.pause(cx, 500).await;
                run.close(cx, tab).await;
            }
        }

        if on("reopen") {
            // Closed tabs come back (data tabs reload), and go again.
            let mut reopened = Vec::new();
            for fixture in [&sqlite_a, &duck_a] {
                let tab = run.open_table(cx, fixture, "orders").await;
                run.close(cx, tab).await;
            }
            for _ in 0..2 {
                let _ = view.update_in(cx, |this, window, cx| this.reopen_closed_tab(window, cx));
                let tab = run.active(cx);
                run.tab_done(cx, "reopened tab", tab, 120).await;
                reopened.push(tab);
            }
            for tab in reopened {
                run.close(cx, tab).await;
            }

        }
        if on("reconnect") {
            // Disconnect and reconnect one connection of the pair that is not the main one (a different one each time).
            let fixture = if n % 2 == 1 { &sqlite_b } else { &duck_b };
            let key = fixture.key.clone();
            let _ = view.update_in(cx, |this, _, cx| this.disconnect_connection(&key, cx));
            let key = fixture.key.clone();
            run.until(cx, "disconnecting", 60, move |this, _, _| matches!(this.sessions.status(&key), ConnectionStatus::Disconnected)).await;
            run.pause(cx, 800).await;
            run.connect(cx, fixture).await;
            run.expand(cx, fixture).await;

        }
        // Back to the state the iteration started in.
        let keep = baseline_tabs.clone();
        let _ = view.update_in(cx, |this, _, cx| {
            let extra: Vec<u64> = this.workspace.tabs().iter().map(|tab| tab.id).filter(|id| !keep.contains(id)).collect();
            for id in extra {
                this.close_tab_unremembered(id, cx);
            }
        });
        run.pause(cx, 4000).await;
        sampler.sample(Phase::LoopEnd, cx);
        if heap_dumps.contains(&n) {
            heap_dump(&config.out.join(format!("heap-{n}.heap")));
        }
        if let Some(row) = recorder.borrow().rows.last() {
            println!("soak: iteration {n} in {:.0} s, t={:.0} s, private {:.1} MB, rss {:.1} MB, threads {}, handles {}", t0.elapsed().as_secs_f64(), row.t_secs, row.metrics.private_mb, row.metrics.rss_mb, row.metrics.threads, row.metrics.handles);
        }
    }
    finish(&recorder, &sampler, cx, config);
}

/// Asks jemalloc (when it is the allocator) for a heap profile in `path`.
#[cfg(unix)]
fn heap_dump(path: &Path) {
    use std::ffi::{c_char, c_int, c_void, CString};
    type Mallctl = unsafe extern "C" fn(*const c_char, *mut c_void, *mut usize, *mut c_void, usize) -> c_int;
    let (Ok(path), true) = (CString::new(path.as_os_str().as_encoded_bytes()), true) else { return };
    // SAFETY: `mallctl("prof.dump", ..., &path, size_of::<*const c_char>())` is jemalloc's documented call; the symbol only exists when
    // jemalloc is loaded, and a null lookup returns without calling.
    unsafe {
        let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"mallctl".as_ptr());
        if symbol.is_null() {
            eprintln!("soak: no jemalloc, no heap profile");
            return;
        }
        let mallctl: Mallctl = std::mem::transmute(symbol);
        let mut name = path.as_ptr();
        let status = mallctl(c"prof.dump".as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), (&mut name as *mut *const c_char).cast(), std::mem::size_of::<*const c_char>());
        eprintln!("soak: heap profile {} (status {status})", path.to_string_lossy());
    }
}

#[cfg(not(unix))]
fn heap_dump(_path: &Path) {}

/// Writes the summary, says where it is and quits.
fn finish(recorder: &Rc<RefCell<Recorder>>, sampler: &Sampler, cx: &mut AsyncWindowContext, config: &Config) {
    sampler.sample(Phase::Tick, cx);
    let context = format!("platform: {} {}, build: {}, drivers: {}", std::env::consts::OS, std::env::consts::ARCH, if cfg!(debug_assertions) { "debug" } else { "optimised" }, config.drivers.display());
    let report = recorder.borrow_mut().finish(&context);
    println!("{}", report.text);
    println!("soak: csv {}", recorder.borrow().csv_path().display());
    println!("soak: summary {}", recorder.borrow().summary_path().display());
    // The exit status is the verdict (0 PASS, 1 FAIL): leave now, a normal quit would end the process with 0. Nothing is left to
    // save (the data directory is a scratch one).
    std::process::exit(if report.pass { 0 } else { 1 });
}

impl AppRoot {
    /// What the app holds that must come back to its baseline after each iteration (the process's own numbers are in `Metrics`).
    fn soak_counts(&self, cx: &gpui::App) -> Vec<(&'static str, u64)> {
        let mut handles: Vec<&Arc<engine_driver_host::DriverHandle>> = self.driver_ui.handles.values().collect();
        handles.sort_by_key(|handle| Arc::as_ptr(handle) as usize);
        handles.dedup_by_key(|handle| Arc::as_ptr(handle) as usize);
        let owners: Vec<_> = handles.iter().map(|handle| handle.owners()).collect();
        let sum = |field: fn(&engine_driver_host::DriverOwners) -> usize| owners.iter().map(|owner| field(owner) as u64).sum::<u64>();
        vec![
            ("windows", cx.windows().len() as u64),
            ("tabs", self.workspace.tabs().len() as u64),
            ("tab_views", self.tab_views.len() as u64),
            ("pane_views", self.pane_views.len() as u64),
            ("find_datas", self.find_datas.len() as u64),
            ("schema_compares", self.schema_compares.len() as u64),
            ("data_compares", self.data_compares.len() as u64),
            ("diagram_views", self.diagram_views.len() as u64),
            ("columns_filter_inputs", self.columns_filter_inputs.len() as u64),
            ("query_tasks", self.query_tasks.tasks.len() as u64),
            ("pending_runs", self.query_tasks.pending_runs.len() as u64),
            ("query_operations", self.driver_runtime.query_operations.len() as u64),
            ("tab_sessions", self.driver_runtime.tab_sessions.len() as u64),
            ("connected_sessions", self.driver_runtime.sessions.len() as u64),
            ("connection_ids", self.driver_runtime.connection_ids.len() as u64),
            ("session_handles", self.driver_runtime.session_handles.len() as u64),
            ("driver_sessions", sum(|owner| owner.sessions)),
            ("driver_pending_connects", sum(|owner| owner.pending_connects)),
            ("driver_pages", sum(|owner| owner.pages)),
            ("driver_batches", sum(|owner| owner.batches)),
            ("driver_operations", sum(|owner| owner.operations)),
            ("driver_leases", sum(|owner| owner.leases)),
        ]
    }
}
