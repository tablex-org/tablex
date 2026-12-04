//! The Tasks tab: the list of tasks (kind, connection, schedule, last run, next run), what can be done with the one that is selected
//! (Run Now or Cancel, Edit, Duplicate, Enable or Disable, Delete) and its last 50 runs with the log of the one that is selected and a
//! way to open the file it wrote. The tab holds copies of what it shows; the app owns the tasks and the runs.
//!
//! A row is a plain element (no entity, listener per row or timer): the list is as long as the tasks the user made.

use engine_storage::tasks as store;
use gpui::{Context, Render, WeakEntity, Window};

use super::schedule::{Days, Schedule};
use super::spec::TaskKind;
use crate::app::*;

/// A task as the list draws it.
#[derive(Debug, Clone)]
pub(super) struct Row {
    id: String,
    name: String,
    kind: TaskKind,
    connection: String,
    schedule: String,
    enabled: bool,
    /// `(outcome, "2026-05-04 09:00 · 12 s")` of the last run.
    last: Option<(String, String)>,
    next: String,
    /// The progress line of a run in flight.
    running: Option<String>,
}

pub(in crate::app) struct TasksView {
    root: WeakEntity<AppRoot>,
    /// The app database the runs are read from.
    db: std::path::PathBuf,
    rows: Vec<Row>,
    selected: Option<String>,
    history: Vec<store::TaskRun>,
    selected_run: Option<i64>,
    message: Option<String>,
    list_scroll: gpui::ScrollHandle,
    runs_scroll: gpui::ScrollHandle,
}

/// `1700000000` as `2023-11-14 22:13` in the local time zone.
pub(super) fn local_time(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0).map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

pub(super) fn duration_text(ms: i64) -> String {
    match ms {
        ms if ms < 1000 => format!("{ms} ms"),
        ms if ms < 60_000 => format!("{:.1} s", ms as f64 / 1000.0),
        ms => format!("{}:{:02} min", ms / 60_000, (ms / 1000) % 60),
    }
}

pub(super) fn schedule_text(schedule: &Schedule) -> String {
    let time = |hour: u32, minute: u32| format!("{hour:02}:{minute:02}");
    match *schedule {
        Schedule::Manual => t!("tasks.schedule_manual").into_owned(),
        Schedule::Every { minutes } if minutes % 60 == 0 => t!("tasks.every_hours", n = minutes / 60).into_owned(),
        Schedule::Every { minutes } => t!("tasks.every_minutes", n = minutes).into_owned(),
        Schedule::Daily { hour, minute } => t!("tasks.daily_at", time = time(hour, minute)).into_owned(),
        Schedule::Weekly { days, hour, minute } => {
            let names = [t!("tasks.day_mon"), t!("tasks.day_tue"), t!("tasks.day_wed"), t!("tasks.day_thu"), t!("tasks.day_fri"), t!("tasks.day_sat"), t!("tasks.day_sun")];
            let chosen: Vec<&str> = (0..7).filter(|day| days.has(*day)).map(|day| names[day].as_ref()).collect();
            if days == Days::ALL {
                t!("tasks.daily_at", time = time(hour, minute)).into_owned()
            } else if days == Days::WEEKDAYS {
                t!("tasks.weekdays_at", time = time(hour, minute)).into_owned()
            } else {
                t!("tasks.weekly_at", days = chosen.join(", "), time = time(hour, minute)).into_owned()
            }
        }
    }
}

fn outcome_text(outcome: &str) -> String {
    match outcome {
        "ok" => t!("tasks.outcome_ok").into_owned(),
        "cancelled" => t!("tasks.outcome_cancelled").into_owned(),
        _ => t!("tasks.outcome_failed").into_owned(),
    }
}

fn outcome_color(outcome: &str) -> gpui::Rgba {
    match outcome {
        "ok" => theme::success(),
        "cancelled" => theme::text_muted(),
        _ => theme::danger(),
    }
}

impl AppRoot {
    /// What the Tasks tab draws, from the tasks the app holds.
    pub(super) fn tasks_rows(&self) -> Vec<Row> {
        self.tasks
            .tasks
            .iter()
            .map(|task| {
                let connection = self.saved_connections.iter().find(|saved| saved.matches_id(&task.record.connection_id)).map_or_else(|| t!("tasks.connection_gone").into_owned(), |saved| saved.name.clone());
                let last = self.tasks.last.get(task.id()).map(|run| (run.outcome.clone(), format!("{} \u{00B7} {}", local_time(run.started_at as i64), duration_text(run.duration_ms))));
                let next = match (task.record.enabled, self.task_next_run(task)) {
                    (_, None) => "\u{2013}".to_owned(),
                    (true, Some(at)) => local_time(at),
                    (false, Some(_)) => t!("tasks.disabled").into_owned(),
                };
                let running = self.tasks.running.get(task.id()).map(|running| format!("{} \u{00B7} {}", running.progress.lock().map(|line| line.clone()).unwrap_or_default(), duration_text(running.started.elapsed().as_millis() as i64)));
                Row { id: task.id().to_owned(), name: task.record.name.clone(), kind: task.kind, connection, schedule: schedule_text(&task.schedule), enabled: task.record.enabled, last, next, running }
            })
            .collect()
    }
}

impl TasksView {
    pub(in crate::app) fn new(root: WeakEntity<AppRoot>, db: std::path::PathBuf, _: &mut Window, _: &mut Context<Self>) -> Self {
        Self { root, db, rows: Vec::new(), selected: None, history: Vec::new(), selected_run: None, message: None, list_scroll: gpui::ScrollHandle::new(), runs_scroll: gpui::ScrollHandle::new() }
    }

    /// The rows the app made, and the runs of the selected task read from the database.
    pub(super) fn set_rows(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) {
        self.rows = rows;
        if !self.rows.iter().any(|row| Some(&row.id) == self.selected.as_ref()) {
            self.selected = self.rows.first().map(|row| row.id.clone());
        }
        self.history = self.selected.as_deref().and_then(|id| store::runs(&self.db, id).ok()).unwrap_or_default();
        if !self.history.iter().any(|run| Some(run.id) == self.selected_run) {
            self.selected_run = self.history.first().map(|run| run.id);
        }
        cx.notify();
    }

    fn select(&mut self, id: &str, cx: &mut Context<Self>) {
        self.selected = Some(id.to_owned());
        self.selected_run = None;
        self.message = None;
        let rows = std::mem::take(&mut self.rows);
        self.set_rows(rows, cx);
    }

    fn act(&mut self, cx: &mut Context<Self>, action: impl FnOnce(&mut AppRoot, &mut Context<AppRoot>) -> Option<String>) {
        self.message = self.root.update(cx, action).ok().flatten();
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> (Vec<String>, Option<String>, usize) {
        (self.rows.iter().map(|row| row.name.clone()).collect(), self.selected.clone(), self.history.len())
    }
}

fn button(id: &'static str, label: impl Into<gpui::SharedString>) -> Button {
    Button::new(id).debug_selector(move || id.into()).label(label).compact()
}

impl Render for TasksView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.rows.iter().find(|row| Some(&row.id) == self.selected.as_ref()).cloned();
        let list: Vec<_> = self.rows.iter().enumerate().map(|(index, row)| {
            let id = row.id.clone();
            let is_selected = Some(&row.id) == self.selected.as_ref();
            let last = row.last.clone();
            div()
                .id(("task-row", index))
                .debug_selector(move || format!("task-row-{index}"))
                .flex_shrink_0()
                .h(px(40.0))
                .px(px(12.0))
                .flex()
                .items_center()
                .gap(px(10.0))
                .border_b_1()
                .border_color(theme::border())
                .cursor_pointer()
                .when(is_selected, |this| this.bg(theme::selected()))
                .hover(|this| this.bg(theme::hover()))
                .on_click(cx.listener(move |this, _, _, cx| this.select(&id, cx)))
                .child(div().w(px(220.0)).flex_shrink_0().truncate().text_color(if row.enabled { theme::text() } else { theme::text_muted() }).child(row.name.clone()))
                .child(div().w(px(110.0)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(row.kind.label()))
                .child(div().w(px(130.0)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(row.connection.clone()))
                .child(div().w(px(170.0)).flex_shrink_0().truncate().child(row.schedule.clone()))
                .child(match (&row.running, last) {
                    (Some(progress), _) => div().flex_1().min_w_0().truncate().text_color(theme::accent()).child(progress.clone()),
                    (None, Some((outcome, text))) => div().flex_1().min_w_0().truncate().flex().gap(px(6.0)).child(div().text_color(outcome_color(&outcome)).child(outcome_text(&outcome))).child(div().text_color(theme::text_muted()).child(text)),
                    (None, None) => div().flex_1().min_w_0().text_color(theme::text_muted()).child(t!("tasks.never_run")),
                })
                .child(div().w(px(130.0)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(row.next.clone()))
        }).collect();
        let header = div()
            .h(px(28.0))
            .flex_shrink_0()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .border_b_1()
            .border_color(theme::border())
            .text_size(px(11.0))
            .text_color(theme::text_muted())
            .child(div().w(px(220.0)).flex_shrink_0().child(t!("tasks.col_name")))
            .child(div().w(px(110.0)).flex_shrink_0().child(t!("tasks.col_kind")))
            .child(div().w(px(130.0)).flex_shrink_0().child(t!("tasks.col_connection")))
            .child(div().w(px(170.0)).flex_shrink_0().child(t!("tasks.col_schedule")))
            .child(div().flex_1().min_w_0().child(t!("tasks.col_last_run")))
            .child(div().w(px(130.0)).flex_shrink_0().child(t!("tasks.col_next_run")));
        let empty = self.rows.is_empty().then(|| div().debug_selector(|| "tasks-empty".into()).p(px(16.0)).text_color(theme::text_muted()).child(t!("tasks.empty")));
        let detail = selected.map(|row| self.render_detail(&row, cx));
        div()
            .id("tasks-view")
            .debug_selector(|| "tasks-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(
                div()
                    .h(px(48.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .bg(theme::chrome())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::empty().path("icons/calendar-clock.svg").size(px(16.0)).text_color(theme::accent()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().truncate().text_size(px(13.0)).child(t!("tasks.title")))
                            .child(div().debug_selector(|| "tasks-note".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("tasks.only_while_open"))),
                    )
                    .child(button("tasks-new-script", t!("tasks.new_script")).icon(Icon::empty().path("icons/plus.svg").size(px(12.0))).on_click(cx.listener(|this, _, window, cx| {
                        this.act(cx, |root, cx| {
                            root.new_script_task(window, cx);
                            None
                        });
                    }))),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(header)
                            .child(div().id("tasks-list").debug_selector(|| "tasks-list".into()).flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.list_scroll).children(list).children(empty)),
                    )
                    .children(detail),
            )
    }
}

impl TasksView {
    fn render_detail(&self, row: &Row, cx: &mut Context<Self>) -> Div {
        let running = row.running.is_some();
        let (id, enabled) = (row.id.clone(), row.enabled);
        let run = {
            let id = id.clone();
            if running {
                button("task-cancel", t!("tasks.cancel_run")).danger().on_click(cx.listener(move |this, _, _, cx| {
                    let id = id.clone();
                    this.act(cx, move |root, cx| {
                        root.cancel_task(&id, cx);
                        None
                    });
                }))
            } else {
                button("task-run-now", t!("tasks.run_now")).primary().icon(Icon::empty().path("icons/play.svg").size(px(12.0))).on_click(cx.listener(move |this, _, _, cx| {
                    let id = id.clone();
                    this.act(cx, move |root, cx| root.start_task(&id, "manual", cx).err());
                }))
            }
        };
        let edit = {
            let id = id.clone();
            button("task-edit", t!("tasks.edit")).ghost().disabled(running).on_click(cx.listener(move |this, _, window, cx| {
                let id = id.clone();
                this.act(cx, move |root, cx| {
                    root.edit_task(&id, window, cx);
                    None
                });
            }))
        };
        let duplicate = {
            let id = id.clone();
            button("task-duplicate", t!("tasks.duplicate")).ghost().on_click(cx.listener(move |this, _, _, cx| {
                let id = id.clone();
                this.act(cx, move |root, cx| {
                    root.duplicate_task(&id, cx);
                    None
                });
            }))
        };
        let toggle = {
            let id = id.clone();
            button("task-toggle", if enabled { t!("tasks.disable") } else { t!("tasks.enable") }).ghost().on_click(cx.listener(move |this, _, _, cx| {
                let id = id.clone();
                this.act(cx, move |root, cx| {
                    root.set_task_enabled(&id, !enabled, cx);
                    None
                });
            }))
        };
        let delete = {
            let id = id.clone();
            let name = row.name.clone();
            button("task-delete", t!("tasks.delete")).ghost().disabled(running).on_click(cx.listener(move |_, _, window, cx| {
                let (root, id, name) = (cx.weak_entity(), id.clone(), name.clone());
                let this = root;
                window.open_alert_dialog(cx, move |dialog, _, _| {
                    let (this, id) = (this.clone(), id.clone());
                    dialog
                        .title(t!("tasks.delete_title"))
                        .child(div().debug_selector(|| "task-delete-confirm".into()).child(t!("tasks.delete_body", name = name.clone()).into_owned()))
                        .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("tasks.delete")))
                        .confirm()
                        .on_ok(move |_, _, cx| {
                            let id = id.clone();
                            let _ = this.update(cx, |this, cx| {
                                this.act(cx, move |root, cx| {
                                    root.delete_task(&id, cx);
                                    None
                                })
                            });
                            true
                        })
                });
            }))
        };
        let runs = self.history.iter().map(|run| {
            let (run_id, is_selected) = (run.id, Some(run.id) == self.selected_run);
            div()
                .id(("task-run", run.id as usize))
                .debug_selector(move || format!("task-run-{run_id}"))
                .flex_shrink_0()
                .min_h(px(26.0))
                .px(px(10.0))
                .py(px(3.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .cursor_pointer()
                .when(is_selected, |this| this.bg(theme::selected()))
                .hover(|this| this.bg(theme::hover()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected_run = Some(run_id);
                    cx.notify();
                }))
                .child(div().w(px(110.0)).flex_shrink_0().text_color(theme::text_muted()).child(local_time(run.started_at as i64)))
                .child(div().w(px(70.0)).flex_shrink_0().text_color(outcome_color(&run.outcome)).child(outcome_text(&run.outcome)))
                .child(div().w(px(60.0)).flex_shrink_0().text_color(theme::text_muted()).child(duration_text(run.duration_ms)))
                .child(div().flex_1().min_w_0().truncate().child(run.message.clone()))
        });
        let shown = self.history.iter().find(|run| Some(run.id) == self.selected_run).cloned();
        let log = shown.map(|run| {
            let path = run.output_path.clone();
            let counts = [run.row_count.map(|rows| t!("tasks.rows_count", n = rows).into_owned()), run.bytes.filter(|bytes| *bytes > 0).map(|bytes| crate::app::data_import::view::human_bytes(bytes as u64))].into_iter().flatten().collect::<Vec<_>>().join(" \u{00B7} ");
            div()
                .debug_selector(|| "task-run-detail".into())
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .px(px(10.0))
                .py(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w_0().truncate().text_color(theme::text_muted()).child(format!("{} \u{00B7} {}", if run.started_by == "schedule" { t!("tasks.by_schedule") } else { t!("tasks.by_hand") }, counts)))
                        .children((!path.is_empty()).then(|| {
                            let target = std::path::PathBuf::from(path.clone());
                            button("task-open-output", t!("tasks.open_output")).ghost().icon(Icon::empty().path("icons/folder-open.svg").size(px(12.0))).on_click(move |_, _, cx| cx.reveal_path(&target))
                        })),
                )
                .children((!path.is_empty()).then(|| div().debug_selector(|| "task-output-path".into()).truncate().text_color(theme::text_muted()).child(path.clone())))
                .child(div().id("task-run-log").debug_selector(|| "task-run-log".into()).flex_1().min_h_0().overflow_y_scroll().font_family("monospace").text_size(px(11.0)).child(if run.log.is_empty() { run.message.clone() } else { run.log.clone() }))
        });
        let left = div()
            .w(px(580.0))
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(10.0))
                    .py(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(div().debug_selector(|| "task-detail-name".into()).truncate().text_size(px(13.0)).child(row.name.clone()))
                    .children(row.running.clone().map(|progress| div().debug_selector(|| "task-progress".into()).text_color(theme::accent()).child(progress)))
                    .child(div().flex().flex_wrap().gap(px(6.0)).child(run).child(edit).child(duplicate).child(toggle).child(delete))
                    .children(self.message.clone().map(|message| div().debug_selector(|| "task-message".into()).text_color(theme::danger()).child(message))),
            )
            .child(div().h(px(26.0)).flex_shrink_0().px(px(10.0)).flex().items_center().border_t_1().border_color(theme::border()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("tasks.history_title")))
            .child(div().id("task-runs").debug_selector(|| "task-runs".into()).flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.runs_scroll).children(runs).children(self.history.is_empty().then(|| div().p(px(10.0)).text_color(theme::text_muted()).child(t!("tasks.no_runs")))));
        div()
            .debug_selector(|| "task-detail".into())
            .h(px(300.0))
            .flex_shrink_0()
            .flex()
            .border_t_1()
            .border_color(theme::border())
            .child(left)
            .child(div().flex_1().min_w_0().min_h_0().flex().flex_col().children(log))
    }
}
