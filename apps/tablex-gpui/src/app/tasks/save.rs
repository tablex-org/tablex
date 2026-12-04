//! The "Save as Task…" dialog: what every wizard opens at its last step (and the Tasks tab opens for a new SQL script or an edit of
//! a task's schedule). It asks for the name, the schedule and the flags; what the task runs comes with the draft the wizard made.

use engine_storage::tasks::TaskRecord;
use gpui::{Context, Entity, IntoElement, Render, SharedString, WeakEntity, Window};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_component::select::{Select, SelectState};
use gpui_component::IndexPath;

use super::schedule::{Days, Schedule};
use super::spec::TaskKind;
use crate::app::*;

/// What a wizard (or the Tasks tab) hands over: the thing to run, as the JSON its kind reads.
#[derive(Debug, Clone)]
pub(in crate::app) struct TaskDraft {
    pub(in crate::app) kind: TaskKind,
    pub(in crate::app) connection_id: String,
    pub(in crate::app) name: String,
    /// The object the settings of the kind are made of.
    pub(in crate::app) body: serde_json::Value,
    /// The connection the task changes, when it changes one (it is then asked about Production and read-only).
    pub(in crate::app) writes: Option<String>,
    /// The task this replaces (Edit).
    pub(in crate::app) existing: Option<TaskRecord>,
    /// A compare: the dialog asks where its report is written.
    pub(in crate::app) asks_folder: bool,
    /// A script written in the dialog: it asks for the connection and the statements.
    pub(in crate::app) asks_script: bool,
}

/// What the dialog collected.
#[derive(Debug, Clone)]
pub(in crate::app) struct TaskForm {
    pub(in crate::app) name: String,
    pub(in crate::app) schedule: Schedule,
    pub(in crate::app) enabled: bool,
    pub(in crate::app) run_missed: bool,
    pub(in crate::app) notify_success: bool,
    pub(in crate::app) allow_production: bool,
}

const SCHEDULES: [&str; 5] = ["tasks.schedule_manual", "tasks.schedule_minutes", "tasks.schedule_hours", "tasks.schedule_daily", "tasks.schedule_weekly"];

pub(in crate::app) struct SaveTaskDialog {
    root: WeakEntity<AppRoot>,
    draft: TaskDraft,
    name: Entity<InputState>,
    schedule: Entity<SelectState<Vec<SharedString>>>,
    interval: Entity<InputState>,
    time: Entity<InputState>,
    days: Days,
    enabled: bool,
    run_missed: bool,
    notify_success: bool,
    allow_production: bool,
    folder: Entity<InputState>,
    connections: Vec<(String, SharedString)>,
    connection: Entity<SelectState<Vec<SharedString>>>,
    sql: Entity<TextareaState>,
    error: Option<String>,
    _subscription: gpui::Subscription,
}

impl SaveTaskDialog {
    /// `connections`: the ones a script can run on (the app is being updated while the dialog opens, so it is not asked here).
    fn new(root: WeakEntity<AppRoot>, draft: TaskDraft, connections: Vec<(String, SharedString)>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let record = draft.existing.clone();
        let schedule = record.as_ref().map_or(Schedule::Manual, |record| Schedule::from_json(&record.schedule_json));
        let (row, interval, time, days) = match schedule {
            Schedule::Manual => (0, "30".to_owned(), "09:00".to_owned(), Days::WEEKDAYS),
            Schedule::Every { minutes } if minutes % 60 == 0 => (2, (minutes / 60).to_string(), "09:00".to_owned(), Days::WEEKDAYS),
            Schedule::Every { minutes } => (1, minutes.to_string(), "09:00".to_owned(), Days::WEEKDAYS),
            Schedule::Daily { hour, minute } => (3, "30".to_owned(), format!("{hour:02}:{minute:02}"), Days::WEEKDAYS),
            Schedule::Weekly { days, hour, minute } => (4, "30".to_owned(), format!("{hour:02}:{minute:02}"), days),
        };
        let labels: Vec<SharedString> = SCHEDULES.iter().map(|key| SharedString::from(rust_i18n::t!(*key).into_owned())).collect();
        let name = cx.new(|cx| InputState::new(window, cx).default_value(draft.name.clone()));
        let schedule_select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(row)), window, cx));
        let interval = cx.new(|cx| InputState::new(window, cx).default_value(interval));
        let time = cx.new(|cx| InputState::new(window, cx).default_value(time));
        let folder_text = draft.body.get("folder").and_then(serde_json::Value::as_str).filter(|folder| !folder.is_empty()).map(str::to_owned).or_else(|| crate::platform::exports_dir().map(|dir| dir.display().to_string())).unwrap_or_default();
        let folder = cx.new(|cx| InputState::new(window, cx).default_value(folder_text));
        let chosen = connections.iter().position(|(id, _)| *id == draft.connection_id).unwrap_or(0);
        let connection = cx.new(|cx| SelectState::new(connections.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>(), Some(IndexPath::default().row(chosen)), window, cx));
        let sql_text = draft.body.get("sql").and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
        let sql = cx.new(|cx| TextareaState::new(window, cx).auto_grow(5, 10).placeholder(t!("tasks.sql_placeholder")).default_value(sql_text));
        // The schedule's choice decides which fields show.
        let subscription = cx.observe(&schedule_select, |_, _, cx| cx.notify());
        let (enabled, run_missed, notify_success) = record.as_ref().map_or((true, false, false), |record| (record.enabled, record.run_missed, record.notify_success));
        let allow_production = draft.existing.as_ref().is_some_and(|record| serde_json::from_str::<serde_json::Value>(&record.settings_json).ok().and_then(|settings| settings.get("allow_production")?.as_bool()).unwrap_or(false));
        Self { root, draft, name, schedule: schedule_select, interval, time, days, enabled, run_missed, notify_success, allow_production, folder, connections, connection, sql, error: None, _subscription: subscription }
    }

    fn schedule_row(&self, cx: &gpui::App) -> usize {
        self.schedule.read(cx).selected_index(cx).map_or(0, |index| index.row)
    }

    /// The schedule the fields hold, or why not.
    fn read_schedule(&self, cx: &gpui::App) -> Result<Schedule, String> {
        let number = || self.interval.read(cx).value().trim().parse::<u32>().ok().filter(|n| (1..=10_000).contains(n)).ok_or_else(|| t!("tasks.interval_invalid").into_owned());
        let time = || {
            let text = self.time.read(cx).value().to_string();
            let (hour, minute) = text.trim().split_once(':').ok_or_else(|| t!("tasks.time_invalid").into_owned())?;
            match (hour.parse::<u32>(), minute.parse::<u32>()) {
                (Ok(hour), Ok(minute)) if hour < 24 && minute < 60 => Ok((hour, minute)),
                _ => Err(t!("tasks.time_invalid").into_owned()),
            }
        };
        match self.schedule_row(cx) {
            1 => Ok(Schedule::Every { minutes: number()? }),
            2 => Ok(Schedule::Every { minutes: number()?.saturating_mul(60) }),
            3 => time().map(|(hour, minute)| Schedule::Daily { hour, minute }),
            4 if self.days.is_empty() => Err(t!("tasks.days_needed").into_owned()),
            4 => time().map(|(hour, minute)| Schedule::Weekly { days: self.days, hour, minute }),
            _ => Ok(Schedule::Manual),
        }
    }

    /// The connection the script runs on, when the dialog asks.
    fn chosen_connection(&self, cx: &gpui::App) -> Option<String> {
        let row = self.connection.read(cx).selected_index(cx)?.row;
        self.connections.get(row).map(|(id, _)| id.clone())
    }

    /// Saves, or says what is wrong. `true`: saved (the dialog closes).
    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        let schedule = match self.read_schedule(cx) {
            Ok(schedule) => schedule,
            Err(error) => return self.fail(error, cx),
        };
        let mut draft = self.draft.clone();
        if draft.asks_script {
            let Some(connection) = self.chosen_connection(cx) else { return self.fail(t!("tasks.connection_needed").into_owned(), cx) };
            let sql = self.sql.read(cx).value().to_string();
            if sql.trim().is_empty() {
                return self.fail(t!("tasks.script_empty").into_owned(), cx);
            }
            let namespace = self
                .root
                .read_with(cx, |root, _| root.file_run_target_of_connection(&connection))
                .unwrap_or_else(|_| crate::app::data_transfer::Namespace { connection: connection.clone(), database: String::new(), schema: String::new() });
            let mut body = draft.body.as_object().cloned().unwrap_or_default();
            body.insert("namespace".into(), serde_json::to_value(super::spec::NsJson::from(&namespace)).unwrap_or_default());
            body.insert("source".into(), "text".into());
            body.insert("sql".into(), sql.into());
            draft.body = serde_json::Value::Object(body);
            draft.connection_id = connection.clone();
            draft.writes = Some(connection);
        }
        if draft.asks_folder {
            let folder = self.folder.read(cx).value().trim().to_owned();
            if folder.is_empty() {
                return self.fail(t!("tasks.folder_needed").into_owned(), cx);
            }
            if let Some(body) = draft.body.as_object_mut() {
                body.insert("folder".into(), folder.into());
            }
        }
        let form = TaskForm {
            name: self.name.read(cx).value().to_string(),
            schedule,
            enabled: self.enabled,
            run_missed: self.run_missed && schedule.is_scheduled(),
            notify_success: self.notify_success,
            allow_production: self.allow_production,
        };
        let saved = self.root.update(cx, |root, cx| root.save_task(draft, form, cx));
        match saved {
            Ok(Ok(_)) => true,
            Ok(Err(error)) => self.fail(error, cx),
            Err(_) => false,
        }
    }

    fn fail(&mut self, error: String, cx: &mut Context<Self>) -> bool {
        self.error = Some(error);
        cx.notify();
        false
    }
}

fn labelled(label: impl Into<SharedString>, control: impl IntoElement) -> Div {
    div().flex().flex_col().gap(px(4.0)).child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(label.into())).child(control)
}

impl Render for SaveTaskDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let row = self.schedule_row(cx);
        let scheduled = row != 0;
        let writes = if self.draft.asks_script { self.chosen_connection(cx) } else { self.draft.writes.clone() };
        let production = writes.is_some_and(|connection| self.root.read_with(cx, |root, _| root.connection_needs_confirmation(&connection)).unwrap_or(false));
        let days: Vec<AnyElement> = (0..7usize)
            .map(|day| {
                let label = [t!("tasks.day_mon"), t!("tasks.day_tue"), t!("tasks.day_wed"), t!("tasks.day_thu"), t!("tasks.day_fri"), t!("tasks.day_sat"), t!("tasks.day_sun")][day].clone();
                let mut button = Button::new(("task-day", day)).label(label).compact().debug_selector(move || format!("task-day-{day}"));
                button = if self.days.has(day) { button.primary() } else { button.ghost() };
                button.on_click(cx.listener(move |this, _, _, cx| {
                    this.days = this.days.toggled(day);
                    cx.notify();
                }))
                .into_any_element()
            })
            .collect();
        div()
            .id("save-task-dialog")
            .debug_selector(|| "save-task-dialog".into())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(labelled(t!("tasks.field_name"), div().debug_selector(|| "task-name".into()).child(Input::new(&self.name).small())))
            .when(self.draft.asks_script, |this| {
                this.child(labelled(t!("tasks.field_connection"), div().debug_selector(|| "task-connection".into()).child(Select::new(&self.connection).small().w_full().menu_max_h(px(220.0)))))
                    .child(labelled(t!("tasks.field_sql"), div().debug_selector(|| "task-sql".into()).child(Textarea::new(&self.sql).h(px(120.0)))))
            })
            .child(labelled(t!("tasks.field_schedule"), div().debug_selector(|| "task-schedule".into()).w(px(260.0)).child(Select::new(&self.schedule).small().w_full())))
            .when(matches!(row, 1 | 2), |this| {
                this.child(labelled(if row == 1 { t!("tasks.field_every_minutes") } else { t!("tasks.field_every_hours") }, div().debug_selector(|| "task-interval".into()).w(px(120.0)).child(Input::new(&self.interval).small())))
            })
            .when(matches!(row, 3 | 4), |this| this.child(labelled(t!("tasks.field_time"), div().debug_selector(|| "task-time".into()).w(px(120.0)).child(Input::new(&self.time).small()))))
            .when(row == 4, |this| this.child(div().flex().gap(px(4.0)).children(days)))
            .when(scheduled, |this| this.child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("tasks.only_while_open"))))
            .when(self.draft.asks_folder, |this| this.child(labelled(t!("tasks.field_report_folder"), div().debug_selector(|| "task-folder".into()).child(Input::new(&self.folder).small()))))
            .child(div().debug_selector(|| "task-enabled".into()).child(Checkbox::new("task-enabled-check").label(t!("tasks.enabled").into_owned()).checked(self.enabled).on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.enabled = *checked;
                cx.notify();
            }))))
            .when(scheduled, |this| {
                this.child(div().debug_selector(|| "task-run-missed".into()).child(Checkbox::new("task-run-missed-check").label(t!("tasks.run_missed").into_owned()).checked(self.run_missed).on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.run_missed = *checked;
                    cx.notify();
                }))))
            })
            .child(div().debug_selector(|| "task-notify-success".into()).child(Checkbox::new("task-notify-success-check").label(t!("tasks.notify_success").into_owned()).checked(self.notify_success).on_click(cx.listener(|this, checked: &bool, _, cx| {
                this.notify_success = *checked;
                cx.notify();
            }))))
            .when(production, |this| {
                this.child(div().debug_selector(|| "task-allow-production".into()).child(Checkbox::new("task-allow-production-check").label(t!("tasks.allow_production").into_owned()).checked(self.allow_production).on_click(cx.listener(|this, checked: &bool, _, cx| {
                    this.allow_production = *checked;
                    cx.notify();
                }))))
            })
            .children(self.error.clone().map(|error| div().debug_selector(|| "task-save-error".into()).text_size(px(11.5)).text_color(theme::danger()).child(error)))
    }
}

impl AppRoot {
    /// Opens the dialog for `draft`: Save writes the task and says so.
    pub(in crate::app) fn open_save_task(&mut self, draft: TaskDraft, window: &mut Window, cx: &mut Context<Self>) {
        let root = cx.entity().downgrade();
        let editing = draft.existing.is_some();
        let connections: Vec<(String, SharedString)> = self.transfer_connections().into_iter().filter(|connection| connection.kind != ConnectionKind::Clickhouse).map(|connection| (connection.id, connection.name)).collect();
        let view = cx.new(|cx| SaveTaskDialog::new(root, draft, connections, window, cx));
        let name_input = view.read(cx).name.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            let enter = view.clone();
            let save = view.clone();
            dialog
                .title(if editing { t!("tasks.edit_title") } else { t!("tasks.save_title") })
                .w(px(520.0))
                .child(view.clone())
                .on_ok(move |_, _, cx| enter.update(cx, |this, cx| this.submit(cx)))
                .footer(
                    DialogFooter::new()
                        .child(Button::new("task-save-cancel").label(t!("tasks.cancel")).compact().ghost().debug_selector(|| "task-save-cancel".into()).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("task-save").label(t!("tasks.save")).compact().primary().debug_selector(|| "task-save".into()).on_click(move |_, window, cx| {
                            if save.update(cx, |this, cx| this.submit(cx)) {
                                window.close_dialog(cx);
                            }
                        })),
                )
        });
        name_input.update(cx, |state, cx| state.focus(window, cx));
    }
}
