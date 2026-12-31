//! Saved tasks: a saved configuration of something the app can already run (a transfer, a backup or restore, a comparison, a SQL
//! script) with a schedule, a history of its runs and the Tasks tab that lists them.
//!
//! * `schedule`: when a task is due (pure: a zone and a clock are arguments);
//! * `spec`: what a task holds (its kind, schedule and versioned settings; no password, ever);
//! * `run`: starting a task's work on the pieces the wizards already use, and what its result is;
//! * `save`: the "Save as Task" dialog every wizard opens;
//! * `view`: the Tasks tab.
//!
//! One timer serves every schedule: it sleeps until the soonest due time (and at most a minute, so a clock that was set or a machine
//! that slept is noticed). A task runs only while the app is open; a run missed while it was closed runs once at start when the task
//! says so. One run per task at a time. A connection a task needs is opened without a prompt: one that needs a password nobody has
//! typed in this run fails the task with that message. A task that writes to a Production connection (or one that confirms its
//! executions) runs only when it was saved with that connection allowed to be changed unattended; a read-only connection refuses it.

mod run;
pub(in crate::app) mod save;
pub(in crate::app) mod schedule;
pub(in crate::app) mod spec;
mod view;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine_storage::tasks as store;
use gpui::{Context, Entity, Window};

use super::*;
use run::{Control, Finished, Outcome};
pub(in crate::app) use run::schema_options_json;
pub(in crate::app) use save::TaskDraft;
use schedule::{Entry, System};
use spec::{Task, TaskKind};
pub(in crate::app) use view::TasksView;

/// How long a task waits for the connection it needs to come up.
const CONNECT_WAIT: Duration = Duration::from_secs(60);
/// The longest the timer sleeps.
#[cfg(not(test))]
const LONGEST_SLEEP: Duration = Duration::from_secs(60);
/// The first look at the schedules after the app starts: the drivers are loaded by then.
#[cfg(not(test))]
const STARTUP_DELAY: Duration = Duration::from_secs(15);

/// A run in flight.
pub(super) struct Running {
    pub(super) control: Arc<Control>,
    pub(super) started: Instant,
    pub(super) progress: Arc<Mutex<String>>,
}

/// The app's part of the Tasks tab.
#[derive(Default)]
pub(in crate::app) struct TasksUi {
    pub(super) view: Option<Entity<TasksView>>,
    pub(super) tasks: Vec<Task>,
    pub(super) last: HashMap<String, store::TaskRun>,
    pub(super) running: HashMap<String, Running>,
    /// Tasks removed by replication cleanup as soon as their active run ends.
    pub(super) delete_when_finished: HashSet<String>,
    /// Replication monitors restarted from cleaned membership after their old run ends.
    pub(super) restart_when_finished: HashSet<String>,
    /// Where the next run of each task counts from (see `schedule::start_anchor`).
    anchors: HashMap<String, i64>,
    timer: Option<gpui::Task<()>>,
    /// The wizard tabs Edit opened: the tab and the task its "Save as Task" replaces.
    pub(super) editing: HashMap<u64, String>,
    /// Tests: the clock the schedules read.
    #[cfg(test)]
    pub(super) clock: Option<i64>,
    /// Tests: the app database of this app alone (see `test_data::new_tasks_db`).
    #[cfg(test)]
    pub(super) db: Option<std::path::PathBuf>,
    /// Tests: the notices that would have been shown.
    #[cfg(test)]
    pub(super) notices: Vec<String>,
    /// Tests: every timer arm and its next wake (`None` means no scheduled task).
    #[cfg(test)]
    pub(super) timer_arms: Vec<Option<i64>>,
}

/// Seconds since the Unix epoch.
fn system_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs() as i64)
}

impl AppRoot {
    /// The app database the tasks and their runs live in.
    pub(super) fn tasks_db(&self) -> std::path::PathBuf {
        #[cfg(test)]
        if let Some(db) = &self.tasks.db {
            return db.clone();
        }
        engine_storage::app_db::default_path()
    }

    pub(super) fn tasks_now(&self) -> i64 {
        #[cfg(test)]
        if let Some(now) = self.tasks.clock {
            return now;
        }
        system_now()
    }

    /// Reads the tasks and their last runs from the app database. A task new to this list counts from now.
    pub(in crate::app) fn tasks_reload(&mut self) {
        let db = self.tasks_db();
        let records = store::list(&db).unwrap_or_default();
        let now = self.tasks_now();
        self.tasks.tasks = records.into_iter().filter_map(Task::from_record).collect();
        self.tasks.last = store::last_runs(&db).unwrap_or_default();
        let ids: Vec<String> = self.tasks.tasks.iter().map(|task| task.id().to_owned()).collect();
        self.tasks.anchors.retain(|id, _| ids.contains(id));
        for id in ids {
            self.tasks.anchors.entry(id).or_insert(now);
        }
    }

    fn task_entries(&self) -> Vec<Entry> {
        self.tasks
            .tasks
            .iter()
            .map(|task| Entry { id: task.id().to_owned(), schedule: task.schedule, enabled: task.record.enabled, anchor: self.tasks.anchors.get(task.id()).copied().unwrap_or(0) })
            .collect()
    }

    /// The when of the next run of each task, for the list: the soonest of the schedule counted from its anchor.
    pub(super) fn task_next_run(&self, task: &Task) -> Option<i64> {
        Entry { id: String::new(), schedule: task.schedule, enabled: task.record.enabled, anchor: self.tasks.anchors.get(task.id()).copied().unwrap_or(0) }.next_due(&System)
    }

    /// At start: reads the tasks, counts each from where it left off (a task that runs missed runs from its last run, the others from
    /// now) and starts the timer. Not under test: tests call [`Self::tasks_reload`] and [`Self::tasks_tick`] themselves.
    pub(in crate::app) fn start_task_scheduler(&mut self, cx: &mut Context<Self>) {
        self.tasks_reload();
        let now = self.tasks_now();
        for task in &self.tasks.tasks {
            let last = self.tasks.last.get(task.id()).map(|run| run.started_at as i64);
            let anchor = schedule::start_anchor(task.record.run_missed, last, task.record.updated_at as i64, now);
            self.tasks.anchors.insert(task.id().to_owned(), anchor);
        }
        self.arm_tasks_timer(true, cx);
    }

    /// Starts the tasks whose time has come. The one timer calls it; so do the tests.
    pub(in crate::app) fn tasks_tick(&mut self, cx: &mut Context<Self>) {
        let now = self.tasks_now();
        let due: Vec<String> = schedule::due(&self.task_entries(), now, &System).into_iter().map(|entry| entry.id.clone()).collect();
        for id in due {
            // Counted from now whether it starts or not: a run that finds the task busy is not made up for.
            self.tasks.anchors.insert(id.clone(), now);
            if !self.tasks.running.contains_key(&id) {
                let _ = self.start_task(&id, "schedule", cx);
            }
        }
        self.arm_tasks_timer(false, cx);
    }

    /// Sleeps until the soonest due time (never when nothing is scheduled; `startup`: not before the drivers are loaded).
    fn arm_tasks_timer(&mut self, startup: bool, cx: &mut Context<Self>) {
        self.tasks.timer = None;
        let wake = schedule::next_wake(&self.task_entries(), &System);
        #[cfg(test)]
        {
            let _ = (startup, cx);
            self.tasks.timer_arms.push(wake);
        }
        #[cfg(not(test))]
        {
            let now = self.tasks_now();
            let Some(wake) = wake else { return };
            let mut delay = Duration::from_secs((wake - now).clamp(1, LONGEST_SLEEP.as_secs() as i64) as u64);
            if startup {
                delay = delay.max(STARTUP_DELAY);
            }
            self.tasks.timer = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                let _ = this.update(cx, |this, cx| this.tasks_tick(cx));
            }));
        }
    }

    /// The list changed (a save, a delete, a run): read again, set the timer to the new schedules and draw.
    pub(in crate::app) fn tasks_changed(&mut self, cx: &mut Context<Self>) {
        self.tasks_reload();
        self.arm_tasks_timer(false, cx);
        self.tasks_refresh_view(cx);
    }

    /// The Tasks tab is told what to draw once the update that asked is over (a button of the tab itself may be what asked).
    fn tasks_refresh_view(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.tasks.view.clone() {
            let rows = self.tasks_rows();
            cx.defer(move |cx| view.update(cx, |view, cx| view.set_rows(rows, cx)));
        }
        cx.notify();
    }

    /// The Tasks tab: opened, or shown when it is open.
    pub(in crate::app) fn open_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace.open_tasks_tab(&t!("tasks.title"));
        self.tasks_reload();
        if self.tasks.view.is_none() {
            let (root, db) = (cx.entity().downgrade(), self.tasks_db());
            self.tasks.view = Some(cx.new(|cx| TasksView::new(root, db, window, cx)));
        }
        self.tasks_refresh_view(cx);
        self.notify_chrome(cx);
    }

    /// The tab closed: its view goes with it (the tasks keep running).
    pub(super) fn tasks_tab_closing(&mut self, tab_id: u64) {
        if self.workspace.tab(tab_id).is_some_and(|tab| tab.kind == TabKind::Tasks) {
            self.tasks.view = None;
        }
        self.tasks.editing.remove(&tab_id);
    }

    pub(in crate::app) fn task_by_id(&self, id: &str) -> Option<&Task> {
        self.tasks.tasks.iter().find(|task| task.id() == id)
    }

    // ---- running ----------------------------------------------------------------------------------------------

    /// Why the connections a task needs are not ready, or `None` when they are. A connection that is not open is opened without a
    /// prompt; the caller asks again until it is up. Replication health reports a refused connection in its own per-node result,
    /// so that refusal does not prevent the healthy members from being checked.
    fn task_connections_state(&self, connections: &[String], per_connection_failures: bool) -> Option<Result<(), String>> {
        if self.scenario_ui.service.is_some() {
            return Some(Ok(()));
        }
        for connection in connections {
            match self.sessions.status(connection) {
                crate::sessions::ConnectionStatus::Connected => {}
                crate::sessions::ConnectionStatus::Failed(message) => {
                    if per_connection_failures {
                        continue;
                    }
                    return Some(Err(t!("tasks.connect_failed", error = message).into_owned()));
                }
                crate::sessions::ConnectionStatus::Connecting | crate::sessions::ConnectionStatus::Disconnected => return None,
            }
        }
        Some(Ok(()))
    }

    /// Starts a task now (`by`: `manual` or `schedule`). `Err`: it is running already, or gone.
    pub(in crate::app) fn start_task(&mut self, id: &str, by: &'static str, cx: &mut Context<Self>) -> Result<(), String> {
        if self.tasks.running.contains_key(id) {
            return Err(t!("tasks.already_running").into_owned());
        }
        let Some(task) = self.task_by_id(id).cloned() else { return Err(t!("tasks.gone").into_owned()) };
        let control = Arc::new(Control::default());
        let progress = Arc::new(Mutex::new(t!("tasks.progress_connecting").into_owned()));
        let (started_at, started) = (self.tasks_now(), Instant::now());
        self.tasks.running.insert(id.to_owned(), Running { control: control.clone(), started, progress: progress.clone() });
        self.tasks_refresh_view(cx);
        let connections = run::connections_of(&task, &self.tasks_db());
        let per_connection_failures = task.kind == TaskKind::ReplicationHealth;
        for connection in &connections {
            if self.scenario_ui.service.is_none() && !self.sessions.is_connected(connection) && self.saved_connections.iter().any(|saved| saved.matches_id(connection)) {
                self.without_prompts(|this| this.ensure_connected(connection.clone(), None, cx));
            }
        }
        let (tick, ticks) = smol::channel::bounded::<()>(1);
        let ticking = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            while ticks.recv().await.is_ok() {
                if ticking.update(cx, |this, cx| this.tasks_refresh_view(cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(250)).await;
            }
        })
        .detach();
        let notify_tick = tick.clone();
        let notify = move || {
            let _ = notify_tick.try_send(());
        };
        cx.spawn(async move |this, cx| {
            let mut waited = Duration::ZERO;
            let ready = loop {
                let state = this.update(cx, |this, _| this.task_connections_state(&connections, per_connection_failures)).ok().flatten();
                match state {
                    Some(result) => break result,
                    None if waited >= CONNECT_WAIT && per_connection_failures => break Ok(()),
                    None if waited >= CONNECT_WAIT => break Err(t!("tasks.connect_timeout").into_owned()),
                    None => {
                        if control.flag.load(std::sync::atomic::Ordering::Acquire) {
                            break Ok(());
                        }
                        cx.background_executor().timer(Duration::from_millis(250)).await;
                        waited += Duration::from_millis(250);
                    }
                }
            };
            let finished = if control.flag.load(std::sync::atomic::Ordering::Acquire) {
                Finished::cancelled()
            } else {
                let launched = match ready {
                    Ok(()) => this.update(cx, |this, cx| {
                        *progress.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = t!("tasks.progress_running").into_owned();
                        this.launch_task(&task, by, &control, &progress, notify, cx)
                    }),
                    Err(message) => Ok(Err(message)),
                };
                match launched {
                    Ok(Ok(work)) => work.await,
                    Ok(Err(message)) => Finished::failed(message),
                    Err(_) => return,
                }
            };
            drop(tick);
            let _ = this.update(cx, |this, cx| this.task_finished(&task, by, started_at, started.elapsed(), finished, cx));
        })
        .detach();
        Ok(())
    }

    /// Cancel on a task that runs: the work stops through its own control, off the UI thread.
    pub(in crate::app) fn cancel_task(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(running) = self.tasks.running.get(id) {
            let control = running.control.clone();
            control.flag.store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::spawn(move || control.cancel());
            if let Ok(mut text) = running.progress.lock() {
                *text = t!("tasks.progress_cancelling").into_owned();
            }
        }
        self.tasks_refresh_view(cx);
    }

    /// The run ended: kept in the history (the last 50), told to the user (a failure always, a success when the task says so) and
    /// to the Error Log when it failed.
    fn task_finished(&mut self, task: &Task, by: &'static str, started_at: i64, elapsed: Duration, finished: Finished, cx: &mut Context<Self>) {
        self.tasks.running.remove(task.id());
        let delete_when_finished = self.tasks.delete_when_finished.remove(task.id());
        let restart_when_finished = self.tasks.restart_when_finished.remove(task.id());
        let outcome = match finished.outcome {
            Outcome::Ok => "ok",
            Outcome::Failed => "failed",
            Outcome::Cancelled => "cancelled",
        };
        let run = store::TaskRun {
            id: 0,
            task_id: task.id().to_owned(),
            started_at: started_at as f64,
            duration_ms: elapsed.as_millis() as i64,
            outcome: outcome.to_owned(),
            started_by: by.to_owned(),
            row_count: finished.rows.map(|rows| rows as i64),
            bytes: finished.bytes.map(|bytes| bytes as i64),
            message: finished.message.clone(),
            log: finished.log.clone(),
            output_path: finished.output.as_ref().map(|path| path.display().to_string()).unwrap_or_default(),
        };
        if delete_when_finished {
            if let Err(error) = store::delete(&self.tasks_db(), task.id()) {
                self.report_error(Area::Admin, None, format!("The deleted task \"{}\" could not be removed: {error}", task.record.name));
            }
        } else if let Err(error) = store::add_run(&self.tasks_db(), &run) {
            self.report_error(Area::Admin, None, format!("The run of task \"{}\" could not be saved: {error}", task.record.name));
        }
        let name = task.record.name.clone();
        let notice = match finished.outcome {
            Outcome::Failed => {
                let message = t!("tasks.notice_failed", name = name, message = finished.message).into_owned();
                self.report_error(Area::Admin, Some(&task.record.connection_id), message.clone());
                Some(message)
            }
            Outcome::Ok if task.record.notify_success => Some(t!("tasks.notice_done", name = name, message = finished.message).into_owned()),
            Outcome::Cancelled => Some(t!("tasks.notice_cancelled", name = name).into_owned()),
            Outcome::Ok => None,
        };
        if let Some(notice) = notice {
            #[cfg(test)]
            self.tasks.notices.push(notice.clone());
            self.with_ui_window(cx, move |window, app| window.push_notification(notice, app));
        }
        self.tasks_changed(cx);
        if task.kind == TaskKind::ReplicationHealth {
            if let Ok(body) = task.body::<spec::ReplicationHealthBody>() {
                self.replication_health_task_finished(&body.group_id, cx);
            }
        }
        if restart_when_finished && !delete_when_finished {
            let restart = self.task_by_id(task.id()).is_some_and(|current| current.record.enabled);
            if restart {
                let _ = self.start_task(task.id(), "schedule", cx);
            }
        }
    }

    /// A wizard's Save as Task: when Edit opened the wizard, the task it stands for is what the dialog replaces.
    pub(in crate::app) fn open_save_task_from_wizard(&mut self, tab_id: u64, mut draft: TaskDraft, window: &mut Window, cx: &mut Context<Self>) {
        draft.existing = self.tasks.editing.get(&tab_id).and_then(|id| self.task_by_id(id)).map(|task| task.record.clone());
        if let Some(record) = &draft.existing {
            draft.name = record.name.clone();
        }
        self.open_save_task(draft, window, cx);
    }

    // ---- editing the list ---------------------------------------------------------------------------------------

    /// Saves what the dialog collected: a new task, or the task `draft.existing` replaced. The id comes back.
    pub(in crate::app) fn save_task(&mut self, draft: TaskDraft, form: save::TaskForm, cx: &mut Context<Self>) -> Result<String, String> {
        if let Some(connection) = draft.writes.as_deref().filter(|connection| self.connection_needs_confirmation(connection)) {
            if !form.allow_production {
                let subject = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map_or_else(String::new, |saved| saved.name.clone());
                return Err(t!("tasks.production_needs_tick", name = subject).into_owned());
            }
        }
        let name = form.name.trim().to_owned();
        if name.is_empty() {
            return Err(t!("tasks.name_needed").into_owned());
        }
        if !form.schedule.is_valid() {
            return Err(t!("tasks.schedule_invalid").into_owned());
        }
        let db = self.tasks_db();
        let others = store::list(&db).map_err(|error| error.to_string())?;
        let id = draft.existing.as_ref().map_or_else(|| uuid::Uuid::new_v4().to_string(), |record| record.id.clone());
        if others.iter().any(|other| other.id != id && other.name.trim().eq_ignore_ascii_case(&name)) {
            return Err(t!("tasks.name_taken", name = name).into_owned());
        }
        let now = self.tasks_now() as f64;
        let previous = draft.existing.as_ref();
        let record = store::TaskRecord {
            id: id.clone(),
            name,
            kind: draft.kind.id().to_owned(),
            connection_id: draft.connection_id.clone(),
            settings_json: spec::settings_json(previous.map(|record| record.settings_json.as_str()), &draft.body, form.allow_production),
            schedule_json: form.schedule.to_json(previous.map(|record| record.schedule_json.as_str())),
            enabled: form.enabled,
            run_missed: form.run_missed,
            notify_success: form.notify_success,
            created_at: previous.map_or(now, |record| record.created_at),
            updated_at: now,
        };
        store::save(&db, &record).map_err(|error| error.to_string())?;
        // A saved task counts from now.
        self.tasks.anchors.insert(id.clone(), now as i64);
        self.tasks_changed(cx);
        Ok(id)
    }

    pub(in crate::app) fn delete_task(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.tasks.running.contains_key(id) {
            return;
        }
        let _ = store::delete(&self.tasks_db(), id);
        self.tasks_changed(cx);
    }

    /// A copy under a name that is free ("Name (copy)", "Name (copy 2)"), not scheduled until the user says so.
    pub(in crate::app) fn duplicate_task(&mut self, id: &str, cx: &mut Context<Self>) -> Option<String> {
        let task = self.task_by_id(id)?.clone();
        let db = self.tasks_db();
        let names: Vec<String> = store::list(&db).unwrap_or_default().into_iter().map(|record| record.name.to_lowercase()).collect();
        let name = (1..)
            .map(|n| if n == 1 { t!("tasks.copy_name", name = task.record.name).into_owned() } else { t!("tasks.copy_name_n", name = task.record.name, n = n).into_owned() })
            .find(|name| !names.contains(&name.to_lowercase()))?;
        let now = self.tasks_now() as f64;
        let record = store::TaskRecord { id: uuid::Uuid::new_v4().to_string(), name, enabled: false, created_at: now, updated_at: now, ..task.record };
        let copy = record.id.clone();
        store::save(&db, &record).ok()?;
        self.tasks_changed(cx);
        Some(copy)
    }

    pub(in crate::app) fn set_task_enabled(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        let Some(mut record) = self.task_by_id(id).map(|task| task.record.clone()) else { return };
        record.enabled = enabled;
        record.updated_at = self.tasks_now() as f64;
        if store::save(&self.tasks_db(), &record).is_ok() {
            // Turned on, a task counts from now.
            self.tasks.anchors.insert(id.to_owned(), record.updated_at as i64);
            self.tasks_changed(cx);
        }
    }

    /// Whether the connection asks for a confirmation before anything is changed (Production, or "confirm executions").
    pub(in crate::app) fn connection_needs_confirmation(&self, connection: &str) -> bool {
        let effective = self.effective_for(connection);
        effective.confirm_execute || effective.connection_type.as_ref().is_some_and(|ty| ty.is_production())
    }
}

impl AppRoot {
    /// "New SQL script task" on the Tasks tab: the dialog asks for the connection and the statements.
    pub(in crate::app) fn new_script_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connection = self.workspace.active_tab().map(|tab| tab.connection_id.clone()).unwrap_or_default();
        let draft = TaskDraft {
            kind: TaskKind::RunScript,
            connection_id: connection,
            name: t!("tasks.default_name_new_script").into_owned(),
            body: serde_json::json!({}),
            writes: None,
            existing: None,
            asks_folder: false,
            asks_script: true,
        };
        self.open_save_task(draft, window, cx);
    }

    /// Edit: the wizard of the task's kind, set to what the task was saved with; "Save as Task…" in it replaces the task. A script
    /// written in the dialog, and the kinds with no wizard to set, open the dialog.
    pub(in crate::app) fn edit_task(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(task) = self.task_by_id(id).cloned() else { return };
        let opened = match task.kind {
            TaskKind::DataTransfer => task.body::<spec::TransferBody>().ok().map(|body| self.edit_transfer(&task, &body, window, cx)),
            TaskKind::RunScript => task.body::<spec::ScriptBody>().ok().filter(|body| body.source == "file").map(|body| self.edit_script_file(&task, &body, window, cx)),
            TaskKind::CompareSchema => task.body::<spec::CompareBody>().ok().map(|body| self.edit_schema_compare(&task, &body, window, cx)),
            TaskKind::CompareData => task.body::<spec::CompareBody>().ok().map(|body| self.edit_data_compare(&task, &body, window, cx)),
            TaskKind::Backup | TaskKind::Restore => task.body::<spec::BackupBody>().ok().map(|body| self.edit_backup(&task, &body, window, cx)),
            TaskKind::ReplicationHealth => None,
        };
        if opened.is_none() {
            let draft = TaskDraft {
                kind: task.kind,
                connection_id: task.record.connection_id.clone(),
                name: task.record.name.clone(),
                body: serde_json::Value::Object(task.settings.clone()),
                writes: run::write_connection_of(&task),
                existing: Some(task.record.clone()),
                asks_folder: matches!(task.kind, TaskKind::CompareData | TaskKind::CompareSchema),
                asks_script: task.kind == TaskKind::RunScript,
            };
            self.open_save_task(draft, window, cx);
        }
    }

    /// The tab the last open made, when it is of `kind`: what Edit marks as the one that replaces the task.
    fn mark_editing(&mut self, task: &Task, kind: TabKind) -> Option<u64> {
        let tab_id = self.workspace.active_tab().filter(|tab| tab.kind == kind).map(|tab| tab.id)?;
        self.tasks.editing.insert(tab_id, task.id().to_owned());
        Some(tab_id)
    }

    fn edit_transfer(&mut self, task: &Task, body: &spec::TransferBody, window: &mut Window, cx: &mut Context<Self>) {
        let init = data_transfer::TransferInit { source: (&body.source).into(), tables: body.tables.clone(), all: false, to_file: body.target.is_none(), query: body.query.clone() };
        self.open_data_transfer(init, window, cx);
        if let Some(tab_id) = self.mark_editing(task, TabKind::Transfer) {
            if let Some(view) = self.transfers.get(&tab_id).cloned() {
                let body = body.clone();
                view.update(cx, |view, cx| view.apply_task_settings(&body, window, cx));
            }
        }
    }

    fn edit_schema_compare(&mut self, task: &Task, body: &spec::CompareBody, window: &mut Window, cx: &mut Context<Self>) {
        self.schema_compare_options = run::schema_options(&body.options);
        self.open_schema_compare((&body.source).into(), Some((&body.target).into()), window, cx);
        self.mark_editing(task, TabKind::SchemaCompare);
    }

    /// One table: the tab opens on the source table and the target is chosen again (the compare tab picks it from the open connections).
    /// Many tables or two queries: the tab opens in that scope with its sides, its ticked tables or its queries.
    fn edit_data_compare(&mut self, task: &Task, body: &spec::CompareBody, window: &mut Window, cx: &mut Context<Self>) {
        self.open_data_compare((&body.source).into(), body.source_table.clone(), window, cx);
        let Some(tab_id) = self.mark_editing(task, TabKind::DataCompare) else { return };
        if matches!(body.scope.as_str(), "tables" | "queries") {
            if let Some(view) = self.data_compares.get(&tab_id).cloned() {
                let body = body.clone();
                let restore = self.data_compare_restore(&(&body.source).into(), &(&body.target).into());
                view.update(cx, |view, cx| view.restore_scope(&body, restore, window, cx));
            }
        }
    }

    /// The wizard opens on the saved database (and archive); the options are chosen again.
    fn edit_backup(&mut self, task: &Task, body: &spec::BackupBody, window: &mut Window, cx: &mut Context<Self>) {
        let restore = task.kind == TaskKind::Restore;
        let init = backup::BackupInit {
            mode: if restore { backup::Mode::Restore } else { backup::Mode::Backup },
            target: (&body.namespace).into(),
            tables: Vec::new(),
            archive: restore.then(|| std::path::PathBuf::from(&body.path)),
        };
        self.open_backup(init, window, cx);
        self.mark_editing(task, if restore { TabKind::Restore } else { TabKind::Backup });
    }

    fn edit_script_file(&mut self, task: &Task, body: &spec::ScriptBody, window: &mut Window, cx: &mut Context<Self>) {
        let init = file_run::FileRunInit { target: (&body.namespace).into(), path: Some(std::path::PathBuf::from(&body.path)) };
        self.open_file_run(init, window, cx);
        if let Some(tab_id) = self.mark_editing(task, TabKind::SqlFile) {
            if let Some(view) = self.file_runs.get(&tab_id).cloned() {
                let body = body.clone();
                view.update(cx, |view, cx| view.apply_task_settings(&body, window, cx));
            }
        }
    }
}

#[cfg(test)]
impl AppRoot {
    /// Tests: the stored tasks were changed behind the app's back (an older record, a hand edit): read them again.
    pub(in crate::app) fn tasks_reload_for_test(&mut self, cx: &mut Context<Self>) {
        self.tasks_changed(cx);
    }
}

#[cfg(all(feature = "bench", test))]
impl AppRoot {
    /// The headless sweep: a run that is in flight, with this progress line.
    pub(in crate::app) fn seed_task_running_for_scenario(&mut self, id: &str, progress: &str, cx: &mut Context<Self>) {
        self.tasks.running.insert(id.to_owned(), Running { control: Arc::new(Control::default()), started: Instant::now(), progress: Arc::new(Mutex::new(progress.to_owned())) });
        self.tasks_refresh_view(cx);
    }
}
