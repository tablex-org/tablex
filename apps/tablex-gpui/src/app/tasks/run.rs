//! Starting the work of a task and turning what it reports into one result. The work itself is the wizards' own: each kind starts
//! what its wizard starts (`start_*_for_task` beside it), on sessions of its own, with no window.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gpui::Context;

use super::spec::{BackupBody, CompareBody, ReplicationHealthBody, ScriptBody, Task, TaskKind, TransferBody};
use crate::app::backup::Work;
use crate::app::data_compare::core::Tally;
use crate::app::data_compare::{TaskCompare, TaskWhat};
use crate::app::data_import::run::Outcome as LoadOutcome;
use crate::app::data_transfer::job::{JobPlan, TransferOutcome, TransferProgress, TransferReport};
use crate::app::data_transfer::Namespace;
use crate::app::file_run::run::{Outcome as FileOutcome, Progress as FileProgress, Settings, Transactions};
use crate::app::replication_group::model::NodeId;
use crate::app::replication_group::monitor;
use crate::app::file_run::ScriptSource;
use crate::app::structure_edit::apply::ApplyControl;
use crate::app::*;
use crate::backup::job::{DumpOptions, Outcome as BackupOutcome, RestoreOptions};
use crate::backup::process::{CancelToken, RunState};
use crate::connections::ConnectionKind;
use crate::import::encoding::Encoding;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    Ok,
    Failed,
    Cancelled,
}

/// How a run of a task ended, in the terms the history keeps.
#[derive(Debug, Clone)]
pub(super) struct Finished {
    pub(super) outcome: Outcome,
    pub(super) message: String,
    pub(super) log: String,
    pub(super) rows: Option<u64>,
    pub(super) bytes: Option<u64>,
    /// The file or folder the run wrote.
    pub(super) output: Option<PathBuf>,
}

impl Finished {
    pub(super) fn failed(message: String) -> Self {
        Self { outcome: Outcome::Failed, message, log: String::new(), rows: None, bytes: None, output: None }
    }

    pub(super) fn cancelled() -> Self {
        Self { outcome: Outcome::Cancelled, message: t!("tasks.was_cancelled").into_owned(), log: String::new(), rows: None, bytes: None, output: None }
    }
}

/// What stops a run, whichever kind it is: each piece of work is stopped through its own handle.
#[derive(Default)]
pub(in crate::app) struct Control {
    pub(super) apply: Arc<ApplyControl>,
    pub(super) token: Arc<CancelToken>,
    pub(super) flag: Arc<AtomicBool>,
    /// The driver operation in flight for a replication health read.
    pub(super) replication: crate::app::dashboard::Cancel,
}

impl Control {
    /// Blocks on the driver's cancel: call it off the UI thread.
    pub(super) fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.token.cancel();
        self.apply.cancel();
        crate::app::dashboard::cancel_off_thread(&self.replication);
    }
}

/// The connections a task needs open.
pub(super) fn connections_of(task: &Task, db: &std::path::Path) -> Vec<String> {
    // Replication health follows the group's current membership, not the connection
    // that happened to be first when the task was saved (it may since be deleted).
    let mut connections = if task.kind == TaskKind::ReplicationHealth {
        Vec::new()
    } else {
        vec![task.record.connection_id.clone()]
    };
    if let Ok(body) = task.body::<TransferBody>() {
        connections.extend(body.target.map(|target| target.connection));
    }
    if matches!(task.kind, TaskKind::CompareData | TaskKind::CompareSchema) {
        if let Ok(body) = task.body::<CompareBody>() {
            connections.extend([body.source.connection, body.target.connection]);
        }
    }
    if task.kind == TaskKind::ReplicationHealth {
        if let Ok(body) = task.body::<ReplicationHealthBody>() {
            if let Ok(Some(record)) = engine_storage::replication::get(db, &body.group_id) {
                // The nodes a run needs: the v1 body of the saved group. A group this
                // build cannot read opens nothing; the run itself reports why it
                // cannot start.
                if let Some(group) = engine_replication::model::Group::from_record(record) {
                    connections.extend(group.body.nodes.iter().map(|node| node.connection_id.clone()));
                }
            }
        }
    }
    connections.retain(|connection| !connection.is_empty());
    connections.sort();
    connections.dedup();
    connections
}

/// The connection a task changes, when it changes one.
pub(super) fn write_connection_of(task: &Task) -> Option<String> {
    match task.kind {
        TaskKind::DataTransfer => task.body::<TransferBody>().ok().and_then(|body| body.target).map(|target| target.connection),
        TaskKind::Restore | TaskKind::RunScript => Some(task.record.connection_id.clone()),
        _ => None,
    }
}

/// The progress line the worker's counters make, told to the Tasks tab at every report.
fn reporting(progress: Arc<Mutex<String>>, tick: impl Fn() + Send + Sync + 'static, text: impl Fn() -> String + Send + Sync + 'static) -> impl Fn() + Send + Sync + 'static {
    move || {
        if let Ok(mut line) = progress.lock() {
            *line = text();
        }
        tick();
    }
}

fn human_bytes(bytes: u64) -> String {
    crate::app::data_import::view::human_bytes(bytes)
}

/// A report file's name: the task's, a timestamp and an extension.
fn report_path(folder: &str, task_name: &str, extension: &str) -> PathBuf {
    let stem: String = task_name.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    let when = chrono::Local::now().format("%Y%m%d-%H%M%S");
    PathBuf::from(folder).join(format!("{stem}-{when}.{extension}"))
}

fn write_report(path: &std::path::Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| t!("tasks.report_folder_failed", folder = parent.display(), error = error).into_owned())?;
    }
    std::fs::write(path, text).map_err(|error| t!("tasks.report_write_failed", path = path.display(), error = error).into_owned())
}

impl AppRoot {
    /// Why this task may not change `connection` unattended: it asks for a confirmation (Production, or a connection that confirms its
    /// executions) and the task was not saved with that allowed.
    fn task_write_check(&self, connection: &str, task: &Task) -> Result<(), String> {
        if self.connection_needs_confirmation(connection) && !task.allow_production() {
            let name = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map_or_else(String::new, |saved| saved.name.clone());
            return Err(t!("tasks.production_not_allowed", name = name).into_owned());
        }
        Ok(())
    }

    /// Starts the work of `task` (its connections are open). The future ends with how the run went.
    pub(super) fn launch_task(
        &mut self,
        task: &Task,
        by: &'static str,
        control: &Arc<Control>,
        progress: &Arc<Mutex<String>>,
        tick: impl Fn() + Send + Sync + 'static,
        cx: &mut Context<Self>,
    ) -> Result<gpui::Task<Finished>, String> {
        match task.kind {
            TaskKind::DataTransfer => self.launch_transfer(task, control, progress, tick, cx),
            TaskKind::RunScript => self.launch_script(task, control, progress, tick, cx),
            TaskKind::Backup | TaskKind::Restore => self.launch_backup(task, control, progress, tick, cx),
            TaskKind::CompareSchema => self.launch_schema_compare(task, control, tick, cx),
            TaskKind::CompareData => self.launch_data_compare(task, control, progress, tick, cx),
            TaskKind::ReplicationHealth => self.launch_replication_health(task, by, control, cx),
        }
    }

    /// The health run of a saved replication group: the monitor's work off the UI thread;
    /// the work itself records the run in the group's history. Read-only, like the tab.
    fn launch_replication_health(&mut self, task: &Task, by: &'static str, control: &Arc<Control>, cx: &mut Context<Self>) -> Result<gpui::Task<Finished>, String> {
        let body: ReplicationHealthBody = task.body()?;
        let db = self.tasks_db();
        let record = engine_storage::replication::get(&db, &body.group_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| t!("tasks.replication_group_gone").into_owned())?;
        // A group this build cannot read is not "gone": the message says what is
        // wrong. The sources are built on the UI thread; the scheduler has opened
        // the connections.
        let group = engine_replication::model::Group::from_record(record).ok_or_else(|| t!("tasks.replication_group_unsupported").into_owned())?;
        let group_body = group.body;
        // The sources are built on the UI thread; the scheduler has opened the connections.
        let nodes: Vec<(NodeId, Result<crate::app::dashboard::SessionSource, String>)> =
            group_body.nodes.iter().map(|node| (node.id(), self.dashboard_source(&node.connection_id))).collect();
        let group_id = body.group_id.clone();
        let started_at = self.tasks_now() as f64;
        let cancelled = Arc::clone(&control.flag);
        let operations = control.replication.clone();
        Ok(cx.spawn(async move |_this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || monitor::run_health_work(&db, &group_id, by, started_at, nodes, cancelled, operations)).await
            });
            match work.await {
                Ok(result) => {
                    let outcome = match result.outcome {
                        "ok" => Outcome::Ok,
                        "cancelled" => Outcome::Cancelled,
                        _ => Outcome::Failed,
                    };
                    Finished {
                        outcome,
                        message: result.message,
                        log: result.notes.join("\n"),
                        rows: Some(result.health.len() as u64),
                        bytes: None,
                        output: None,
                    }
                }
                Err(message) => Finished::failed(message),
            }
        }))
    }

    fn launch_transfer(&mut self, task: &Task, control: &Arc<Control>, progress: &Arc<Mutex<String>>, tick: impl Fn() + Send + Sync + 'static, cx: &mut Context<Self>) -> Result<gpui::Task<Finished>, String> {
        let body: TransferBody = task.body()?;
        let request = body.request()?;
        if let Some(target) = &request.target {
            self.task_write_check(&target.connection, task)?;
        }
        let transfer_progress = Arc::new(TransferProgress::new(request.jobs.len()));
        let watched = transfer_progress.clone();
        let text = move || {
            let current = watched.current.load(Ordering::Relaxed);
            let rows = watched.jobs.get(current).map_or(0, |job| job.snapshot().rows_read);
            t!("tasks.progress_transfer", n = current + 1, total = watched.jobs.len(), rows = rows).into_owned()
        };
        let work = self
            .start_transfer_for_task(&request, control.apply.clone(), transfer_progress, reporting(progress.clone(), tick, text), cx)
            .map_err(|problem| problem.to_string())?;
        let (source, target, planned) = (request.source, request.target, request.jobs);
        Ok(cx.spawn(async move |this, cx| {
            let report = work.await;
            let _ = this.update(cx, |this, cx| this.transfer_finished_effects(&source, target.as_ref(), &planned, &report, cx));
            transfer_result(&report, &planned)
        }))
    }

    fn launch_script(&mut self, task: &Task, control: &Arc<Control>, progress: &Arc<Mutex<String>>, tick: impl Fn() + Send + Sync + 'static, cx: &mut Context<Self>) -> Result<gpui::Task<Finished>, String> {
        let body: ScriptBody = task.body()?;
        let namespace = Namespace::from(&body.namespace);
        self.task_write_check(&namespace.connection, task)?;
        let kind = self.saved_connections.iter().find(|saved| saved.matches_id(&namespace.connection)).map(|saved| saved.kind).ok_or_else(|| t!("tasks.connection_gone").into_owned())?;
        let transactions = match body.transactions.as_str() {
            "whole" => Transactions::Whole,
            "every" => Transactions::Every(body.every.max(1)),
            _ => Transactions::Autocommit,
        };
        let settings = Settings {
            transactions,
            on_error: if body.continue_on_error && transactions == Transactions::Autocommit { crate::app::file_run::run::OnError::Continue } else { crate::app::file_run::run::OnError::Stop },
            start_at: 1,
            mysql: matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb).then_some(crate::app::file_run::head::Comments { version: None, mariadb: kind == ConnectionKind::Mariadb, ansi_quotes: false }),
        };
        let source = if body.source == "file" {
            if body.path.is_empty() {
                return Err(t!("tasks.script_file_missing").into_owned());
            }
            ScriptSource::File { path: PathBuf::from(&body.path), encoding: Encoding::ALL[body.encoding.min(Encoding::ALL.len() - 1)] }
        } else {
            if body.sql.trim().is_empty() {
                return Err(t!("tasks.script_empty").into_owned());
            }
            ScriptSource::Text(body.sql.clone())
        };
        let script_progress = Arc::new(FileProgress::default());
        let watched = script_progress.clone();
        let text = move || {
            let seen = watched.snapshot();
            t!("tasks.progress_script", ok = seen.ok, failed = seen.failed).into_owned()
        };
        let work = self.start_file_run_for_task(&namespace, source, settings, control.apply.clone(), script_progress, reporting(progress.clone(), tick, text), cx)?;
        Ok(cx.background_executor().spawn(async move { script_result(&work.await) }))
    }

    fn launch_backup(&mut self, task: &Task, control: &Arc<Control>, progress: &Arc<Mutex<String>>, tick: impl Fn() + Send + Sync + 'static, cx: &mut Context<Self>) -> Result<gpui::Task<Finished>, String> {
        let body: BackupBody = task.body()?;
        let namespace = Namespace::from(&body.namespace);
        let path = PathBuf::from(&body.path);
        let work = if task.kind == TaskKind::Backup {
            let options: DumpOptions = serde_json::from_value(body.options.clone()).map_err(|error| error.to_string())?;
            Work::Backup { options, output: path }
        } else {
            self.task_write_check(&namespace.connection, task)?;
            let options: RestoreOptions = serde_json::from_value(body.options.clone()).map_err(|error| error.to_string())?;
            Work::Restore { archive: path, options, selection: None }
        };
        let state = RunState::new();
        let watched = state.clone();
        let text = move || {
            let seen = watched.snapshot();
            seen.last.unwrap_or_else(|| t!("tasks.progress_bytes", bytes = human_bytes(seen.bytes)).into_owned())
        };
        let work = self.start_backup_for_task(&namespace, work, state, control.token.clone(), reporting(progress.clone(), tick, text), cx)?;
        Ok(cx.background_executor().spawn(async move { backup_result(&work.await) }))
    }

    fn launch_schema_compare(&mut self, task: &Task, control: &Arc<Control>, tick: impl Fn() + Send + Sync + 'static, cx: &mut Context<Self>) -> Result<gpui::Task<Finished>, String> {
        let body: CompareBody = task.body()?;
        let options = schema_options(&body.options);
        let name = task.record.name.clone();
        let folder = report_folder(&body);
        let work = self.start_schema_compare_for_task(&Namespace::from(&body.source), &Namespace::from(&body.target), options, control.flag.clone(), cx)?;
        Ok(cx.background_executor().spawn(async move {
            let finished = match work.await {
                Ok(report) => {
                    let path = report_path(&folder, &name, "sql");
                    let message = t!("tasks.schema_compare_done", only_source = report.only_source, only_target = report.only_target, different = report.different, identical = report.identical).into_owned();
                    match write_report(&path, &report.text) {
                        Ok(()) => Finished { outcome: Outcome::Ok, message, log: String::new(), rows: Some((report.only_source + report.only_target + report.different) as u64), bytes: Some(report.text.len() as u64), output: Some(path) },
                        Err(error) => Finished::failed(error),
                    }
                }
                Err(message) if message == "Cancelled." => Finished::cancelled(),
                Err(message) => Finished::failed(message),
            };
            tick();
            finished
        }))
    }

    fn launch_data_compare(&mut self, task: &Task, control: &Arc<Control>, progress: &Arc<Mutex<String>>, tick: impl Fn() + Send + Sync + 'static, cx: &mut Context<Self>) -> Result<gpui::Task<Finished>, String> {
        let body: CompareBody = task.body()?;
        let name = task.record.name.clone();
        let folder = report_folder(&body);
        let tick = Arc::new(tick);
        let (progress_line, progress_tick) = (progress.clone(), tick.clone());
        let what = match body.scope.as_str() {
            "tables" => TaskWhat::Tables(body.pairs.iter().map(|pair| (pair.source.clone(), pair.target.clone())).collect()),
            "queries" => TaskWhat::Queries { source: body.source_query.clone(), target: body.target_query.clone() },
            _ => TaskWhat::Table { source: body.source_table.clone(), target: body.target_table.clone() },
        };
        let spec = TaskCompare { source: Namespace::from(&body.source), target: Namespace::from(&body.target), what, key: body.key.clone(), excluded: body.ignore.clone(), tolerance: body.tolerance };
        let work = self.start_data_compare_for_task(
            spec,
            control.apply.clone(),
            move |tally: &Tally| {
                if let Ok(mut line) = progress_line.lock() {
                    *line = t!("tasks.progress_data_compare", same = tally.same, different = tally.differences()).into_owned();
                }
                (*progress_tick)();
            },
            cx,
        )?;
        Ok(cx.background_executor().spawn(async move {
            let finished = match work.await {
                Ok(report) => {
                    let path = report_path(&folder, &name, "txt");
                    let tally = report.tally;
                    let message = report.message.clone().unwrap_or_else(|| t!("tasks.data_compare_done", same = tally.same, different = tally.different, only_source = tally.only_source, only_target = tally.only_target).into_owned());
                    match write_report(&path, &report.text) {
                        Ok(()) => Finished { outcome: Outcome::Ok, message, log: String::new(), rows: Some(tally.differences()), bytes: Some(report.text.len() as u64), output: Some(path) },
                        Err(error) => Finished::failed(error),
                    }
                }
                Err(message) if message == t!("data_compare.cancelled") => Finished::cancelled(),
                Err(message) => Finished::failed(message),
            };
            (*tick)();
            finished
        }))
    }
}

/// The folder a compare's report goes to.
fn report_folder(body: &CompareBody) -> String {
    if body.folder.trim().is_empty() {
        crate::platform::exports_dir().map(|dir| dir.display().to_string()).unwrap_or_default()
    } else {
        body.folder.clone()
    }
}

/// The options of a Schema Compare as the task kept them (a key it lacks is the option's default).
pub(super) fn schema_options(value: &serde_json::Value) -> crate::sql_ddl::compare::CompareOptions {
    let default = crate::sql_ddl::compare::CompareOptions::default();
    let flag = |name: &str, default: bool| value.get(name).and_then(serde_json::Value::as_bool).unwrap_or(default);
    crate::sql_ddl::compare::CompareOptions {
        tables: flag("tables", default.tables),
        views: flag("views", default.views),
        indexes: flag("indexes", default.indexes),
        foreign_keys: flag("foreign_keys", default.foreign_keys),
        primary_keys: flag("primary_keys", default.primary_keys),
        column_comments: flag("column_comments", default.column_comments),
        ignore_case: flag("ignore_case", default.ignore_case),
        ignore_column_order: flag("ignore_column_order", default.ignore_column_order),
        drop_target_only: flag("drop_target_only", default.drop_target_only),
    }
}

pub(in crate::app) fn schema_options_json(options: &crate::sql_ddl::compare::CompareOptions) -> serde_json::Value {
    serde_json::json!({
        "tables": options.tables,
        "views": options.views,
        "indexes": options.indexes,
        "foreign_keys": options.foreign_keys,
        "primary_keys": options.primary_keys,
        "column_comments": options.column_comments,
        "ignore_case": options.ignore_case,
        "ignore_column_order": options.ignore_column_order,
        "drop_target_only": options.drop_target_only,
    })
}

/// A transfer's report as the history keeps it.
pub(super) fn transfer_result(report: &TransferReport, planned: &[JobPlan]) -> Finished {
    let results: Vec<_> = planned.iter().zip(&report.jobs).collect();
    let rows: u64 = report.jobs.iter().flatten().map(|job| job.report.rows_read).sum();
    let written: u64 = report.jobs.iter().flatten().map(|job| job.report.inserted).sum();
    let bytes: u64 = report.jobs.iter().flatten().map(|job| job.file.as_ref().map_or(job.report.bytes, |(_, size)| *size)).sum();
    let mut log = String::new();
    let mut failed_job = None;
    for (plan, result) in &results {
        let Some(result) = result else {
            log.push_str(&format!("{}: not run\n", plan.label));
            continue;
        };
        let line = match &result.report.outcome {
            LoadOutcome::Completed if result.report.errors_total > 0 => format!("{}: {} rows read, {} written, {} skipped", plan.label, result.report.rows_read, result.report.inserted, result.report.errors_total),
            LoadOutcome::Completed => format!("{}: {} rows read, {} written", plan.label, result.report.rows_read, result.report.inserted),
            LoadOutcome::Failed(reason) | LoadOutcome::Stopped(reason) => {
                failed_job.get_or_insert_with(|| format!("{}: {reason}", plan.label));
                format!("{}: {reason}", plan.label)
            }
            LoadOutcome::Cancelled => format!("{}: cancelled", plan.label),
        };
        log.push_str(&line);
        log.push('\n');
        if let Some(note) = &result.note {
            log.push_str(&format!("  {note}\n"));
        }
    }
    let files: Vec<&PathBuf> = report.jobs.iter().flatten().filter_map(|job| job.file.as_ref().map(|(path, _)| path)).collect();
    let output = match files.as_slice() {
        [] => None,
        [only] => Some((*only).clone()),
        [first, ..] => first.parent().map(std::path::Path::to_path_buf),
    };
    let (outcome, message) = match &report.outcome {
        TransferOutcome::Failed(message) | TransferOutcome::Stopped(message) => (Outcome::Failed, message.clone()),
        TransferOutcome::Cancelled => (Outcome::Cancelled, t!("tasks.was_cancelled").into_owned()),
        TransferOutcome::Completed => match failed_job {
            Some(job) => (Outcome::Failed, job),
            None => (Outcome::Ok, t!("tasks.transfer_done", tables = results.len(), rows = written.max(rows)).into_owned()),
        },
    };
    Finished { outcome, message, log, rows: Some(written.max(rows)), bytes: Some(bytes), output }
}

/// A script's report as the history keeps it.
fn script_result(report: &crate::app::file_run::run::Report) -> Finished {
    let log: String = report.entries.iter().take(50).map(|entry| format!("{}\n", entry.text())).collect();
    let summary = t!("tasks.script_done", ok = report.ok, failed = report.failed).into_owned();
    let (outcome, message) = match &report.outcome {
        FileOutcome::Completed if report.failed == 0 => (Outcome::Ok, summary),
        FileOutcome::Completed => (Outcome::Failed, summary),
        FileOutcome::Stopped(reason) | FileOutcome::Failed(reason) => (Outcome::Failed, reason.clone()),
        FileOutcome::Cancelled => (Outcome::Cancelled, t!("tasks.was_cancelled").into_owned()),
    };
    Finished { outcome, message, log, rows: Some(report.affected), bytes: Some(report.bytes), output: None }
}

/// A backup's or restore's report as the history keeps it.
fn backup_result(report: &crate::backup::job::Report) -> Finished {
    let log = report.errors.join("\n");
    let (outcome, message) = match &report.outcome {
        BackupOutcome::Completed => (Outcome::Ok, t!("tasks.backup_done", bytes = human_bytes(report.bytes)).into_owned()),
        BackupOutcome::Failed(message) => (Outcome::Failed, message.clone()),
        BackupOutcome::Cancelled => (Outcome::Cancelled, t!("tasks.was_cancelled").into_owned()),
    };
    Finished { outcome, message, log, rows: report.documents.map(|(restored, _)| restored), bytes: Some(report.bytes), output: report.output.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_options_round_trip_and_a_missing_key_is_the_default() {
        let options = crate::sql_ddl::compare::CompareOptions { views: false, drop_target_only: true, ..Default::default() };
        assert_eq!(schema_options(&schema_options_json(&options)), options);
        assert_eq!(schema_options(&serde_json::json!({})), crate::sql_ddl::compare::CompareOptions::default());
    }

    #[test]
    fn a_report_file_is_named_for_its_task_and_the_time() {
        let path = report_path("/out", "Nightly: shop / people", "sql");
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("Nightly--shop---people-") && name.ends_with(".sql"), "{name}");
        assert_eq!(path.parent().unwrap(), std::path::Path::new("/out"));
    }

    fn health_task(group_id: &str) -> Task {
        Task::from_record(engine_storage::tasks::TaskRecord {
            id: "t".into(),
            name: "t".into(),
            kind: "replication_health".into(),
            connection_id: "own".into(),
            settings_json: format!(r#"{{"group_id":"{group_id}"}}"#),
            schedule_json: "{}".into(),
            enabled: true,
            run_missed: false,
            notify_success: false,
            created_at: 0.0,
            updated_at: 0.0,
        })
        .expect("a known task kind")
    }

    #[test]
    fn a_health_task_opens_the_nodes_of_a_saved_group_only() {
        use crate::app::replication_group::model::{body_json, GroupBody, NodeRef, Topology};

        let dir = std::env::temp_dir().join(format!("tablex-task-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("app.db");
        let mesh = GroupBody {
            nodes: vec![
                NodeRef { connection_id: "a".into(), database: "db".into(), ..Default::default() },
                NodeRef { connection_id: "b".into(), database: "db".into(), ..Default::default() },
            ],
            topology: Topology::FullMesh,
            pairs: Vec::new(),
        };
        engine_storage::replication::save(
            &db,
            &engine_storage::replication::GroupRecord {
                id: "v1".into(),
                name: "v1".into(),
                family: "postgresql".into(),
                body_json: body_json(None, &mesh),
                created_at: 1.0,
                updated_at: 1.0,
            },
        )
        .expect("the group saves");

        assert_eq!(connections_of(&health_task("v1"), &db), ["a", "b"], "only the group's current nodes open");
        assert!(connections_of(&health_task("missing"), &db).is_empty(), "a missing group opens nothing; the launch reports it");
        let mut current = mesh.clone();
        current.nodes.retain(|node| node.connection_id != "a");
        let mut record = engine_storage::replication::get(&db, "v1").unwrap().unwrap();
        record.body_json = body_json(Some(&record.body_json), &current);
        engine_storage::replication::save(&db, &record).unwrap();
        assert_eq!(connections_of(&health_task("v1"), &db), ["b"], "membership edits and deletions are followed");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
