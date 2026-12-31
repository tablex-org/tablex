//! The app side of a backup or restore: opening the tab, the gates (read-only, Production), the worker thread of the run and
//! what follows it.
//!
//! The run happens on a worker thread; the window stays free. The worker tells at most every ~120 ms through a channel and the
//! window reads the counters when it hears. Backup is a read and is allowed on a read-only connection; a restore is a write: a
//! read-only connection refuses it and a Production one asks first, and both are looked at again the moment the run starts.

use crate::app::run_notice::RunEnd;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use engine_connect::preset::Quirk;
use gpui::{Context, Entity, Window};

use super::super::data_import::Gate;
use super::super::data_transfer::{Namespace, TableNames, TargetConnection};
use super::super::*;
use super::model::Mode;
use super::view::{BackupInit, BackupView};
use crate::backup::job::{self, BackupJob, DumpOptions, Operation, Outcome, Report, RestoreJob, RestoreOptions, ToolConnection};
use crate::backup::process::{CancelToken, RunState};
use crate::backup::toc::Toc;
use crate::backup::secrets::PrivateDirs;
use crate::backup::tools::{Locator, ToolPaths};

/// How long closing the window or quitting waits for the tools to be stopped and cleaned up after.
const BACKUP_STOP_STEP: std::time::Duration = std::time::Duration::from_millis(50);
const BACKUP_STOP_POLLS: u32 = 100;
/// The platform lets a quit wait 200 ms: shorter than that.
const BACKUP_QUIT_STEP: std::time::Duration = std::time::Duration::from_millis(10);
const BACKUP_QUIT_POLLS: u32 = 15;

/// Counts a worker thread of a backup or restore for as long as it lives (what a quit waits for).
struct WorkerGuard(Arc<std::sync::atomic::AtomicUsize>);

impl WorkerGuard {
    fn new(count: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(count.clone())
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// What a run does.
pub(in crate::app) enum Work {
    Backup { options: DumpOptions, output: PathBuf },
    Restore { archive: PathBuf, options: RestoreOptions, selection: Option<(Arc<Toc>, HashSet<u32>)> },
}

impl Work {
    pub(in crate::app) fn mode(&self) -> Mode {
        match self {
            Self::Backup { .. } => Mode::Backup,
            Self::Restore { .. } => Mode::Restore,
        }
    }
}

/// The tool of a backup or restore, start to end. Blocking: call it off the UI thread.
#[allow(clippy::too_many_arguments)]
fn run_backup_work(work: Work, connection: ToolConnection, database: String, paths: ToolPaths, server_major: Option<u32>, dirs: PrivateDirs, state: &Arc<RunState>, cancel: &Arc<CancelToken>, notify: &dyn Fn()) -> Report {
    let started = std::time::Instant::now();
    let mode = work.mode();
    let locator = Locator::system();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match work {
        Work::Backup { options, output } => job::run_backup(BackupJob { connection, database, options, output, paths, server_major, dirs }, &locator, state, cancel, notify),
        Work::Restore { archive, options, selection } => {
            let selection = selection.map(|(toc, wanted)| ((*toc).clone(), wanted));
            job::run_restore(RestoreJob { connection, database, archive, options, selection, paths, server_major, dirs }, &locator, state, cancel, notify)
        }
    }))
    .unwrap_or_else(|_| Report::panicked(if mode == Mode::Backup { Operation::Backup } else { Operation::Restore }, started))
}

/// Everything a run needs, captured when it is started.
pub(super) struct RunRequest {
    pub(super) tab_id: u64,
    pub(super) target: Namespace,
    pub(super) work: Work,
    /// What the user will see run: for the confirmation of a Production connection.
    pub(super) summary: String,
}

/// The wizard's entity of a backup or restore tab.
pub(in crate::app) type BackupViews = HashMap<u64, Entity<BackupView>>;

/// Why a connection cannot be backed up or restored.
#[derive(Debug)]
pub(in crate::app) enum GateError {
    Gone,
    /// Only PostgreSQL, MySQL, MariaDB, MongoDB and Firebird have native tools here.
    Unsupported(ConnectionKind),
    /// The database on top of the kind has no native dump tool that reads it (see `Quirk::NoBackup`).
    NoDumpTool(&'static str),
    /// A restore on a read-only connection: the message says why and where to change it.
    ReadOnly(String),
    NotOpen,
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone => f.write_str(&t!("backup.this_connection_no_longer_exists")),
            Self::Unsupported(ConnectionKind::Sqlite) => f.write_str(&t!("backup.backup_uses_the_server_s_own_tools_2")),
            Self::Unsupported(ConnectionKind::Duckdb) => f.write_str(&t!("backup.backup_uses_the_server_s_own_tools")),
            Self::Unsupported(_) => f.write_str(&t!("backup.backup_and_restore_use_the_native")),
            Self::NoDumpTool(label) => f.write_str(&t!("backup.no_dump_tool_reads", database = *label)),
            Self::ReadOnly(message) => f.write_str(message),
            Self::NotOpen => f.write_str(&t!("backup.the_connection_is_not_open")),
        }
    }
}

impl std::error::Error for GateError {}

/// Whether a native backup tool exists for `kind`.
pub(in crate::app) fn tools_exist(kind: ConnectionKind) -> bool {
    matches!(kind, ConnectionKind::Postgres | ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Mongodb | ConnectionKind::Firebird)
}

impl AppRoot {
    /// Whether the connection can be backed up (its kind has native tools).
    pub(in crate::app) fn backup_supported(&self, connection: &str) -> bool {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| tools_exist(saved.kind) && !saved.has_quirk(Quirk::NoBackup))
    }

    /// What the connection allows, or why it cannot be backed up (`Mode::Backup`) or restored into.
    pub(in crate::app) fn backup_gate(&self, connection: &str, mode: Mode) -> Result<Gate, GateError> {
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).ok_or(GateError::Gone)?;
        if !tools_exist(saved.kind) {
            return Err(GateError::Unsupported(saved.kind));
        }
        if let Some(preset) = saved.preset.filter(|preset| preset.has(Quirk::NoBackup)) {
            return Err(GateError::NoDumpTool(preset.label));
        }
        if mode == Mode::Restore {
            if let Some(message) = self.read_only_connection_message(connection, tstatic!("backup.restoring_a_backup_is")) {
                return Err(GateError::ReadOnly(message));
            }
        }
        if self.scenario_ui.service.is_none() && !self.driver_runtime.sessions.contains_key(connection) {
            return Err(GateError::NotOpen);
        }
        let effective = self.effective_for(connection);
        // A backup only reads: it never asks.
        let confirm = mode == Mode::Restore && (effective.confirm_execute || effective.connection_type.as_ref().is_some_and(|ty| ty.is_production()));
        Ok(Gate { kind: saved.kind, confirm, subject: self.connection_subject(connection, &effective) })
    }

    /// The connections a backup can be made of: the open ones whose server has native tools, and `current` (it may be about to connect).
    fn backup_connections(&self, current: &str) -> Vec<TargetConnection> {
        let mut connections = self.transfer_connections();
        connections.retain(|connection| tools_exist(connection.kind));
        // MongoDB has no SQL dialect, so the transfers do not list it: its open connections are added here.
        let open = |id: &str| self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(id);
        let mongo = self.saved_connections.iter().filter(|saved| saved.kind == ConnectionKind::Mongodb && open(&saved.id.to_string())).map(|saved| TargetConnection { id: saved.id.to_string(), name: saved.name.clone().into(), kind: saved.kind });
        connections.extend(mongo);
        if !connections.iter().any(|connection| connection.id == current) {
            if let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(current) && tools_exist(saved.kind)) {
                connections.insert(0, TargetConnection { id: saved.id.to_string(), name: saved.name.clone().into(), kind: saved.kind });
            }
        }
        connections
    }

    /// The major version of the server of `connection` (PostgreSQL's `pg_dump` may not be older), when it told.
    pub(in crate::app) fn backup_server_major(&self, connection: &str) -> Option<u32> {
        self.driver_runtime.server_versions.get(connection).map(|version| version / 10_000)
    }

    /// The Firebird connection asks for `wire_crypt=required`: `gbak` does not apply it, and the backup panel says so.
    pub(in crate::app) fn backup_requires_wire_crypt(&self, connection: &str) -> bool {
        self.saved_connections
            .iter()
            .find(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Firebird)
            .and_then(|saved| crate::backup::endpoint::Endpoint::parse(saved.kind, &saved.uri).ok())
            .is_some_and(|endpoint| crate::backup::command::gbak_wire_crypt_required(&endpoint))
    }

    /// The database nodes the navigator lists under a MongoDB connection, with their names.
    fn mongo_database_nodes(&self, connection: &str) -> Vec<(NavigatorNodeId, String)> {
        let root = NavigatorNodeId::Connection { connection: connection.to_owned() };
        self.navigator
            .loaded_children(&root)
            .into_iter()
            .flatten()
            .filter_map(|id| {
                let node = self.navigator.provider_node(id).filter(|node| node.kind == "database")?;
                Some((id.clone(), node.payload.get("database")?.as_str()?.to_owned()))
            })
            .collect()
    }

    /// The databases the wizard offers for `connection`, `current` included: the navigator's namespaces of a SQL server, the
    /// databases of a MongoDB one (it has no schemas).
    fn backup_namespaces(&self, connection: &str, current: &Namespace, kind: ConnectionKind) -> Vec<Namespace> {
        if kind != ConnectionKind::Mongodb {
            return self.transfer_namespaces(connection, current);
        }
        let mut namespaces: Vec<Namespace> = self.mongo_database_nodes(connection).into_iter().map(|(_, database)| Namespace { connection: connection.to_owned(), database, schema: String::new() }).collect();
        if current.connection == connection && !current.database.is_empty() && !namespaces.contains(current) {
            namespaces.insert(0, current.clone());
        }
        namespaces
    }

    /// Asks for the tables of `ns` (the collections of a MongoDB database) to be loaded in the navigator.
    pub(in crate::app) fn backup_load_tables(&mut self, ns: &Namespace, kind: ConnectionKind, cx: &mut Context<Self>) {
        if kind != ConnectionKind::Mongodb {
            return self.transfer_load_tables(ns, cx);
        }
        // The scenario fixture's trees are loaded by the scenario, as for the SQL lists.
        if self.scenario_ui.service.is_some() {
            return;
        }
        let Some((node, _)) = self.mongo_database_nodes(&ns.connection).into_iter().find(|(_, database)| *database == ns.database) else { return };
        if let Some(request) = self.navigator.begin_background_load(&node) {
            self.navigator_ui.generation = self.navigator.generation();
            self.ensure_connected_then_load(request, cx);
        }
    }

    /// The tables of `ns` the navigator lists (the collections of a MongoDB database). A MongoDB list with a Load More row is
    /// refused: a dump of a subset leaves out the collections it does not list, so it needs them all.
    pub(in crate::app) fn backup_table_names(&self, ns: &Namespace, kind: ConnectionKind) -> TableNames {
        if kind != ConnectionKind::Mongodb {
            return self.transfer_table_names(ns);
        }
        let Some((node, _)) = self.mongo_database_nodes(&ns.connection).into_iter().find(|(_, database)| *database == ns.database) else {
            return TableNames::Failed(t!("backup.expand_the_connection_first").into_owned());
        };
        match self.navigator.loaded_children(&node) {
            Some(children) if children.iter().any(crate::navigator::NavigatorState::is_load_more) => TableNames::Failed(t!("backup.too_many_collections_for_a_list").into_owned()),
            Some(children) => {
                let mut names: Vec<String> = children
                    .iter()
                    .filter_map(|id| {
                        let provider = self.navigator.provider_node(id).filter(|provider| provider.kind == "collection" && provider.payload.get("group").is_none())?;
                        Some(provider.payload.get("collection")?.as_str()?.to_owned())
                    })
                    .collect();
                names.sort_unstable();
                TableNames::Loaded(names)
            }
            None => match self.navigator.load_state(&node) {
                Some(crate::navigator::NodeLoadState::Failed(message)) => TableNames::Failed(message.clone()),
                _ => TableNames::Loading,
            },
        }
    }

    /// "Backup…" / "Restore…": opens the wizard on `init`.
    pub(in crate::app) fn open_backup(&mut self, mut init: BackupInit, window: &mut Window, cx: &mut Context<Self>) {
        let gate = match self.backup_gate(&init.target.connection, init.mode) {
            Ok(gate) => gate,
            Err(error) => {
                self.sidebar.notice = Some(error.to_string());
                return cx.notify();
            }
        };
        // MongoDB has no schemas.
        if gate.kind == ConnectionKind::Mongodb {
            init.target.schema.clear();
        }
        let target = init.target.clone();
        let schema = Some(target.schema.as_str()).filter(|schema| !schema.is_empty());
        let title = format!("{} {}", init.mode.title(), if target.database.is_empty() { "database" } else { target.database.as_str() });
        let tab_id = self.workspace.open_backup_tab(init.mode == Mode::Restore, &target.connection, &target.database, schema, &title);
        let connections = self.backup_connections(&target.connection);
        let mut namespaces = self.backup_namespaces(&target.connection, &target, gate.kind);
        if !namespaces.contains(&target) {
            namespaces.insert(0, target.clone());
        }
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| BackupView::new(root, tab_id, init, gate.kind, connections, namespaces, window, cx));
        self.backups.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        // After this update ends: the wizard reads its lists, or asks for the backup to restore.
        window.defer(cx, move |window, cx| view.update(cx, |view, cx| view.start(window, cx)));
        cx.notify();
    }

    /// "Backup…" / "Restore…" on a navigator row: the namespace of the row, and for a table row that table.
    pub(in crate::app) fn open_backup_for_node(&mut self, mode: Mode, id: &NavigatorNodeId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(origin) = self.object_origin(id) else { return };
        let tables = Some(origin.object.clone()).filter(|table| !table.is_empty()).into_iter().collect();
        let target = Namespace { connection: origin.connection, database: origin.database, schema: origin.schema };
        self.open_backup(BackupInit { mode, target, tables, archive: None }, window, cx);
    }

    /// "Backup…" / "Restore…" on a connection's own menu.
    pub(in crate::app) fn open_backup_for_connection(&mut self, mode: Mode, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mongo = self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Mongodb);
        let mut target = if mongo {
            let database = self.mongo_database_nodes(connection).into_iter().next().map(|(_, database)| database).unwrap_or_default();
            Namespace { connection: connection.to_owned(), database, schema: String::new() }
        } else {
            self.file_run_target_of_connection(connection)
        };
        // The navigator has not listed the databases yet (the connection was never expanded): the one the address names.
        if target.database.is_empty() {
            target.database = self.address_database(connection);
        }
        self.open_backup(BackupInit { mode, target, tables: Vec::new(), archive: None }, window, cx);
    }

    /// The database a connection's saved address names (it holds no password), or none.
    fn address_database(&self, connection: &str) -> String {
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(connection)) else { return String::new() };
        if saved.kind == ConnectionKind::Mongodb {
            return engine_connect::tool_endpoint::split_mongo_database(&saved.uri).1;
        }
        crate::backup::endpoint::Endpoint::parse(saved.kind, &saved.uri).map(|endpoint| endpoint.database).unwrap_or_default()
    }

    /// The File menu's and the palette's: the connection of the active tab, else of the row selected in the navigator.
    pub(in crate::app) fn open_backup_from_context(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.workspace.active_tab().map(|tab| tab.id);
        // A MongoDB database or collection row selected in the navigator (it has no SQL origin to read a namespace from).
        let mongo_row = self.navigator.selected().cloned().and_then(|id| self.mongo_node_target(&id));
        match self.namespace_from_context(tab).or_else(|| mongo_row.as_ref().map(|row| Namespace { connection: row.connection.clone(), database: row.database.clone(), schema: String::new() })) {
            Some(target) => {
                let tables = mongo_row.filter(|row| row.connection == target.connection && row.database == target.database).and_then(|row| row.collection).into_iter().collect();
                self.open_backup(BackupInit { mode, target, tables, archive: None }, window, cx)
            }
            None => {
                self.sidebar.notice = Some(t!("backup.select_a_connection_a_schema_or_a").into_owned());
                cx.notify();
            }
        }
    }

    /// Whether the run on `tab_id` is going right now.
    pub(in crate::app) fn backup_running(&self, tab_id: u64, cx: &gpui::App) -> bool {
        // The token is kept from the moment the worker starts, before the wizard hears of it.
        self.backup_controls.contains_key(&tab_id) || self.backups.get(&tab_id).is_some_and(|view| view.read(cx).running())
    }

    /// The tab of a wizard whose target was changed there names the connection and namespace it will use.
    pub(in crate::app) fn backup_target_changed(&mut self, tab_id: u64, target: &Namespace, cx: &mut Context<Self>) {
        if let Some(tab) = self.workspace.tab_mut(tab_id) {
            tab.connection_id = target.connection.clone();
            tab.database = target.database.clone();
            tab.schema = Some(target.schema.clone()).filter(|schema| !schema.is_empty());
        }
        cx.notify();
    }

    /// A tab that goes away takes its run with it: the tool and what it started are stopped, an unfinished file removed.
    pub(in crate::app) fn cancel_backup_of_tab(&mut self, tab_id: u64) {
        if let Some(cancel) = self.backup_controls.remove(&tab_id) {
            std::thread::spawn(move || cancel.cancel());
        }
    }

    /// Closing the window or quitting while a backup or a restore runs: asks first. `true`: asked, and `then` runs once the
    /// answer is Discard and the tools have been stopped.
    pub(in crate::app) fn guard_backups(&mut self, consequence: &'static str, window: &mut Window, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static) -> bool {
        if self.backup_controls.is_empty() {
            return false;
        }
        let count = self.backup_controls.len();
        let then = std::rc::Rc::new(std::cell::RefCell::new(Some(then)));
        self.open_discard_dialog(
            if count == 1 { t!("backup.cancel_the_running_backup_or_restore").into_owned() } else { t!("backup.cancel_the_running_backups_and", count = count).into_owned() },
            t!("backup.the_tool_is_stopped_and_an_unfinished", consequence = consequence).into_owned(),
            move |this, window, cx| {
                if let Some(then) = then.borrow_mut().take() {
                    this.stop_backups_then(window, cx, then);
                }
            },
            window,
            cx,
        );
        true
    }

    /// Cancels every running backup and restore, waits (a few seconds at most) for the workers to remove their private files and
    /// unfinished backups, then runs `then`.
    fn stop_backups_then(&mut self, window: &mut Window, cx: &mut Context<Self>, then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static) {
        self.cancel_all_backups();
        cx.spawn_in(window, async move |this, cx| {
            for _ in 0..BACKUP_STOP_POLLS {
                if this.update(cx, |this, _| this.backup_controls.is_empty()).unwrap_or(true) {
                    break;
                }
                cx.background_executor().timer(BACKUP_STOP_STEP).await;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                // A worker that did not answer in time is left to finish on its own: it must not be asked about again.
                this.backup_controls.clear();
                then(this, window, cx);
            });
        })
        .detach();
    }

    /// Cancels every run. On Unix a cancel is a signal and is sent right here, so it has been sent before a quit goes on; on Windows
    /// it runs `taskkill` and waits for it, so it is sent off the UI thread.
    fn cancel_all_backups(&self) {
        let tokens: Vec<Arc<CancelToken>> = self.backup_controls.values().cloned().collect();
        if tokens.is_empty() {
            return;
        }
        #[cfg(unix)]
        tokens.iter().for_each(|cancel| cancel.cancel());
        #[cfg(not(unix))]
        std::thread::spawn(move || tokens.iter().for_each(|cancel| cancel.cancel()));
    }

    /// The application is quitting (with or without a window): the private directories of the runs are removed right here, on the
    /// calling thread, so that no password file stays in the temporary folder however little time the quit leaves; every tool is
    /// stopped; and the quit waits (the little the platform gives it) for the workers to have cleaned up the rest. The future
    /// touches no app state: the app is borrowed while it is polled.
    pub(in crate::app) fn backups_stop_for_quit(&mut self, _cx: &mut Context<Self>) -> impl std::future::Future<Output = ()> + 'static {
        // Cancelled first, so that a worker still connecting sees the cancel and makes no password file.
        self.cancel_all_backups();
        self.backup_dirs.remove_all();
        let workers = self.backup_workers.clone();
        async move {
            for _ in 0..BACKUP_QUIT_POLLS {
                if workers.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    break;
                }
                smol::Timer::after(BACKUP_QUIT_STEP).await;
            }
        }
    }

    pub(super) fn close_backup_tab(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_close_tab(tab_id, window, cx);
    }

    /// "Open in Run SQL File": the script of a restore goes through the file runner, prefilled, and the restore tab is done.
    pub(super) fn open_restore_script(&mut self, tab_id: u64, target: Namespace, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.file_run_gate(&target.connection) {
            if let Some(view) = self.backups.get(&tab_id).cloned() {
                view.update(cx, |view, cx| view.refused(error.to_string(), cx));
            }
            return;
        }
        self.open_file_run(super::super::file_run::FileRunInit { target, path: Some(path) }, window, cx);
        self.close_tabs_now(&[tab_id], None, cx);
        cx.notify();
    }

    /// What a second connection of the tool needs: the saved connection, the open session's own address (a password typed and not
    /// saved is only there) and the tunnel's settings. The credential store is read later, on the worker.
    fn tool_connection(&self, connection: &str) -> Result<ToolConnection, GateError> {
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or(GateError::Gone)?;
        // The open session's own address, else the one the typed-for-this-run password makes; a saved
        // password is read from the credential store on the worker.
        let live_uri = self
            .driver_runtime
            .session_uris
            .get(connection)
            .cloned()
            .or_else(|| self.connection_ui.session_passwords.runtime_uri(&saved)?.ok());
        Ok(ToolConnection { live_uri, tunnel: self.secondary_tunnel_access(connection), saved })
    }

    /// Run: refuses a restore on a connection that went read-only, asks a Production one, then runs.
    pub(super) fn start_backup_run(&mut self, request: RunRequest, window: &mut Window, cx: &mut Context<Self>) {
        let tab_id = request.tab_id;
        let mode = request.work.mode();
        let gate = match self.backup_gate(&request.target.connection, mode) {
            Ok(gate) => gate,
            Err(error) => return self.backup_refused(tab_id, error.to_string(), cx),
        };
        if !gate.confirm {
            return self.run_backup_job(request, false, cx);
        }
        let root = cx.entity().downgrade();
        let summary = request.summary.clone();
        let request = std::rc::Rc::new(std::cell::RefCell::new(Some(request)));
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (root, request) = (root.clone(), request.clone());
            dialog
                .title(t!("backup.restore_this_backup"))
                .child(div().debug_selector(|| "backup-confirm".into()).child(t!("backup.objects_it_holds_are_created_and_with", p1 = gate.subject, summary = summary).into_owned()))
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("backup.restore")))
                .confirm()
                .on_ok(move |_, _, cx| {
                    if let Some(request) = request.borrow_mut().take() {
                        let _ = root.update(cx, |this, cx| this.run_backup_job(request, true, cx));
                    }
                    true
                })
        });
    }

    /// Said to the wizard once the update that asked for the run is over (the wizard is being updated by its own button right now).
    fn backup_refused(&mut self, tab_id: u64, message: String, cx: &mut Context<Self>) {
        if let Some(view) = self.backups.get(&tab_id).cloned() {
            cx.defer(move |cx| view.update(cx, |view, cx| view.refused(message, cx)));
        }
    }

    /// The gate and what the tool needs, looked at the moment a run starts: the connection may have become read-only, or one
    /// that asks, while a dialog was open. `confirmed`: the user said yes to a confirmation (a task says it at save time).
    pub(in crate::app) fn backup_job_parts(&self, target: &Namespace, mode: Mode, confirmed: bool) -> Result<(ToolConnection, ToolPaths, Option<u32>, String), String> {
        match self.backup_gate(&target.connection, mode) {
            Err(error) => return Err(error.to_string()),
            Ok(gate) if gate.confirm && !confirmed => return Err(t!("backup.now_asks_for_a_confirmation_before_it", p1 = gate.subject).into_owned()),
            Ok(_) => {}
        }
        let connection = self.tool_connection(&target.connection).map_err(|error| error.to_string())?;
        Ok((connection, self.settings.query.tool_paths(), self.backup_server_major(&target.connection), target.database.clone()))
    }

    /// A backup or restore a task runs: no wizard. The report comes back through the future.
    pub(in crate::app) fn start_backup_for_task(
        &mut self,
        target: &Namespace,
        work: Work,
        state: Arc<RunState>,
        cancel: Arc<CancelToken>,
        notify: impl Fn() + Send + Sync + 'static,
        cx: &mut Context<Self>,
    ) -> Result<gpui::Task<Report>, String> {
        let mode = work.mode();
        let (connection, paths, server_major, database) = self.backup_job_parts(target, mode, true)?;
        let dirs = self.backup_dirs.clone();
        let alive = WorkerGuard::new(&self.backup_workers);
        Ok(cx.background_executor().spawn(async move {
            smol::unblock(move || {
                // Counted until the job has removed its private files and its unfinished backup.
                let _alive = alive;
                run_backup_work(work, connection, database, paths, server_major, dirs, &state, &cancel, &notify)
            })
            .await
        }))
    }

    /// Starts the tool on a worker thread. `confirmed`: the user said yes to a confirmation.
    fn run_backup_job(&mut self, request: RunRequest, confirmed: bool, cx: &mut Context<Self>) {
        let RunRequest { tab_id, target, work, .. } = request;
        let Some(view) = self.backups.get(&tab_id).cloned() else { return };
        let (connection, paths, server_major, database) = match self.backup_job_parts(&target, work.mode(), confirmed) {
            Ok(parts) => parts,
            Err(message) => return self.backup_refused(tab_id, message, cx),
        };
        let dirs = self.backup_dirs.clone();
        let state = RunState::new();
        let cancel = Arc::new(CancelToken::default());
        // Kept before the worker starts: a tab closed from now on cancels it.
        self.backup_controls.insert(tab_id, cancel.clone());
        let started = view.clone();
        let (started_state, started_cancel) = (state.clone(), cancel.clone());
        cx.defer(move |cx| started.update(cx, |view, cx| view.run_started(started_state, started_cancel, cx)));
        let (tick, ticks) = smol::channel::bounded::<()>(1);
        let (worker_state, worker_cancel) = (state.clone(), cancel.clone());
        let alive = WorkerGuard::new(&self.backup_workers);
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                // Counted until the job has removed its private files and its unfinished backup.
                let _alive = alive;
                run_backup_work(work, connection, database, paths, server_major, dirs, &worker_state, &worker_cancel, &|| {
                    let _ = tick.try_send(());
                })
            })
            .await
        });
        let ticking = view.downgrade();
        cx.spawn(async move |_, cx| {
            while ticks.recv().await.is_ok() {
                if ticking.update(cx, |view, cx| view.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let started = std::time::Instant::now();
            let report = work.await;
            let _ = this.update(cx, |this, cx| {
                let end = match &report.outcome {
                    Outcome::Failed(_) => RunEnd::Failed,
                    Outcome::Cancelled => RunEnd::Cancelled,
                    Outcome::Completed => RunEnd::of(false),
                };
                this.note_run_ended(tab_id, started.elapsed(), end, cx);
                this.finish_backup_run(tab_id, &target, report, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// The run ended: tell the wizard and the Error Log, and after a restore bring the navigator and the open tables in line.
    fn finish_backup_run(&mut self, tab_id: u64, target: &Namespace, report: Report, cx: &mut Context<Self>) {
        self.backup_controls.remove(&tab_id);
        let connection = target.connection.clone();
        let (verb, noun) = match report.operation {
            Operation::Backup => (t!("backup.backup"), "backup"),
            Operation::Restore => (t!("backup.restore"), "restore"),
        };
        match &report.outcome {
            Outcome::Failed(message) => self.report_error(Area::Admin, Some(&connection), format!("{verb} of {} failed: {message}", target.database)),
            Outcome::Cancelled => self.report_warning(Area::Admin, Some(&connection), format!("The {noun} of {} was cancelled.", target.database)),
            Outcome::Completed => {}
        }
        // The tool may have created, dropped or filled anything before it stopped: what the navigator lists is loaded again where it
        // stands (nothing collapses).
        let mongo = self.saved_connections.iter().any(|saved| saved.matches_id(&connection) && saved.kind == ConnectionKind::Mongodb);
        if report.operation == Operation::Restore && report.command.is_some() && mongo {
            // The databases and collections it created, and the counts of the ones it filled: listed again where they stand.
            let databases = self.mongo_database_nodes(&connection).into_iter().map(|(node, _)| node);
            for node in std::iter::once(NavigatorNodeId::Connection { connection: connection.clone() }).chain(databases).collect::<Vec<_>>() {
                self.reload_navigator_node(&node, cx);
            }
        } else if report.operation == Operation::Restore && report.command.is_some() {
            let namespace = [
                NavigatorNodeId::Connection { connection: connection.clone() },
                NavigatorNodeId::Database { connection: connection.clone(), database: target.database.clone() },
                NavigatorNodeId::Schema { connection: connection.clone(), database: target.database.clone(), schema: target.schema.clone() },
            ];
            let groups = ObjectGroup::ALL.into_iter().map(|group| navigator::object_group_id(&connection, &target.database, &target.schema, group));
            for node in namespace.into_iter().chain(groups) {
                self.reload_navigator_node(&node, cx);
            }
            self.invalidate_table_properties(&NavigatorNodeId::Schema { connection: connection.clone(), database: target.database.clone(), schema: target.schema.clone() });
            let open: Vec<u64> = self
                .workspace
                .tabs()
                .iter()
                .filter(|tab| tab.query_mode.is_table_data() && tab.connection_id == connection && !self.workspace.tab_has_staged_changes(tab.id))
                .map(|tab| tab.id)
                .collect();
            for id in open {
                self.rerun_shown_result(id, false, cx);
            }
        }
        if let Some(view) = self.backups.get(&tab_id).cloned() {
            view.update(cx, |view, cx| view.finished(report, cx));
        }
        cx.notify();
    }
}
