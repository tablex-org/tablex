//! The run of an Export Data Dictionary, in a tab of its own (like the other wizards' runs): the dialog collects the choices and closes,
//! this view reads and writes off the UI thread and shows the progress with Cancel, then where the file is (Open / Reveal), the error,
//! or that it was cancelled. A tab is one run: a second export opens a second tab, and the rest of the app stays usable meanwhile.
//! Cancel is the flag `job::run` looks at between two objects and two pages; closing the tab (after asking while it reads) stops it too.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gpui::{Context, Entity, Task, WeakEntity, Window};
use gpui_component::progress::Progress;

use super::super::schema_compare::read::ReadFail;
use super::super::*;
use super::job::{self, Done, Settings, Work};

/// The view of each Export Data Dictionary tab.
pub(in crate::app) type RunViews = std::collections::HashMap<u64, Entity<DictionaryRunView>>;

/// What the dialog hands over when the user starts the export: where the tab is, and the job.
pub(super) struct RunRequest {
    pub(super) connection_id: String,
    pub(super) database: String,
    pub(super) schema: Option<String>,
    /// The schema or database the dictionary is of.
    pub(super) label: String,
    pub(super) total: usize,
    pub(super) work: Work,
    pub(super) settings: Settings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RunPhase {
    Working { done: usize, total: usize },
    Done { path: PathBuf, objects: usize, failed: usize },
    Failed(String),
    Cancelled,
}

pub(in crate::app) struct DictionaryRunView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    label: String,
    connection_name: String,
    phase: RunPhase,
    cancel: Arc<AtomicBool>,
    tasks: Vec<Task<()>>,
}

/// What a test reads of a run.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct RunSnapshot {
    pub(in crate::app) phase: String,
    pub(in crate::app) done_path: Option<PathBuf>,
    pub(in crate::app) error: Option<String>,
}

impl AppRoot {
    /// The user started an export: a tab for its run opens (and shows), and the job starts in it.
    pub(super) fn start_data_dictionary_run(&mut self, request: RunRequest, cx: &mut Context<Self>) -> u64 {
        let RunRequest { connection_id, database, schema, label, total, work, settings } = request;
        let title = t!("data_dictionary.title", name = label).into_owned();
        let tab_id = self.workspace.open_data_dictionary_tab(&connection_id, &database, schema.as_deref().filter(|schema| !schema.is_empty()), &title);
        let root = cx.entity().downgrade();
        let connection_name = settings.header.connection.clone();
        let view = cx.new(|cx| {
            let mut view = DictionaryRunView { root, tab_id, label, connection_name, phase: RunPhase::Working { done: 0, total }, cancel: Arc::new(AtomicBool::new(false)), tasks: Vec::new() };
            view.start(work, settings, cx);
            view
        });
        self.data_dictionaries.insert(tab_id, view);
        self.activate_tab_ui(tab_id, cx);
        cx.notify();
        tab_id
    }

    /// Whether the export of tab `tab_id` is still reading.
    pub(in crate::app) fn data_dictionary_running(&self, tab_id: u64, cx: &gpui::App) -> bool {
        self.data_dictionaries.get(&tab_id).is_some_and(|view| view.read(cx).working())
    }

    fn close_data_dictionary_tab(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_close_tab(tab_id, window, cx);
    }
}

impl DictionaryRunView {
    fn working(&self) -> bool {
        matches!(self.phase, RunPhase::Working { .. })
    }

    fn start(&mut self, work: Work, settings: Settings, cx: &mut Context<Self>) {
        let cancel = Arc::clone(&self.cancel);
        let (sender, receiver) = smol::channel::unbounded::<(usize, usize)>();
        let progress_task = cx.spawn(async move |this, cx| {
            while let Ok((done, total)) = receiver.recv().await {
                if this
                    .update(cx, |this, cx| {
                        if this.working() {
                            this.phase = RunPhase::Working { done, total };
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let job = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                job::run(work, settings, &cancel, &mut |done, total| {
                    let _ = sender.send_blocking((done, total));
                })
            })
            .await
        });
        let task = cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| this.finished(result, cx));
        });
        self.tasks = vec![progress_task, task];
    }

    fn finished(&mut self, result: Result<Done, ReadFail>, cx: &mut Context<Self>) {
        if !self.working() {
            return;
        }
        self.tasks.clear();
        self.phase = match result {
            Ok(done) => RunPhase::Done { path: done.path, objects: done.objects, failed: done.failed },
            Err(ReadFail::Cancelled) => RunPhase::Cancelled,
            Err(ReadFail::Failed(message)) => RunPhase::Failed(message),
        };
        cx.notify();
    }

    /// Cancel while it reads: the job stops before its next object and its session goes; nothing is written.
    pub(in crate::app) fn cancel_run(&mut self, cx: &mut Context<Self>) {
        if !self.working() {
            return;
        }
        self.cancel.store(true, Ordering::Release);
        self.tasks.clear();
        self.phase = RunPhase::Cancelled;
        cx.notify();
    }

    fn close_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Closing asks whether it is running: after this update ends.
        let (root, tab_id) = (self.root.clone(), self.tab_id);
        window.defer(cx, move |window, cx| {
            let _ = root.update(cx, |root, cx| root.close_data_dictionary_tab(tab_id, window, cx));
        });
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> RunSnapshot {
        RunSnapshot {
            phase: match &self.phase {
                RunPhase::Working { done, total } => format!("Working {done}/{total}"),
                RunPhase::Done { .. } => "Done".into(),
                RunPhase::Failed(_) => "Failed".into(),
                RunPhase::Cancelled => "Cancelled".into(),
            },
            done_path: if let RunPhase::Done { path, .. } = &self.phase { Some(path.clone()) } else { None },
            error: if let RunPhase::Failed(message) = &self.phase { Some(message.clone()) } else { None },
        }
    }
}

impl Drop for DictionaryRunView {
    fn drop(&mut self) {
        // A tab closed in the middle of a read stops it.
        self.cancel.store(true, Ordering::Release);
    }
}

impl Render for DictionaryRunView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let button = |id: &'static str, label: String| Button::new((id, tab_id)).debug_selector(move || id.into()).label(label).compact();
        let (body, buttons): (AnyElement, Vec<AnyElement>) = match self.phase.clone() {
            RunPhase::Working { done, total } => {
                let fraction = if total > 0 { (done as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
                (
                    div()
                        .p(px(12.0))
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(div().debug_selector(|| "dd-progress-bar".into()).w_full().child(Progress::new(("dd-bar", tab_id)).value(fraction * 100.0)))
                        .child(div().debug_selector(|| "dd-progress".into()).text_size(px(12.0)).text_color(theme::text_muted()).child(t!("data_dictionary.progress", done = done, total = total).into_owned()))
                        .into_any_element(),
                    vec![button("dd-cancel-run", t!("common.cancel").into_owned()).danger().on_click(cx.listener(|this, _, _, cx| this.cancel_run(cx))).into_any_element()],
                )
            }
            RunPhase::Done { path, objects, failed } => {
                let (open_path, reveal_path) = (path.clone(), path.clone());
                (
                    div()
                        .p(px(12.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(div().debug_selector(|| "dd-done".into()).text_size(px(13.0)).text_color(theme::success()).child(t!("data_dictionary.saved", path = path.display().to_string(), count = objects).into_owned()))
                        .when(failed > 0, |this| this.child(div().debug_selector(|| "dd-done-failed".into()).text_size(px(11.5)).text_color(theme::danger()).child(t!("data_dictionary.some_failed", count = failed).into_owned())))
                        .into_any_element(),
                    vec![
                        button("dd-open", t!("data_dictionary.open").into_owned()).outline().on_click(move |_, _, cx| cx.open_with_system(&open_path)).into_any_element(),
                        button("dd-reveal", t!("data_dictionary.reveal").into_owned()).outline().on_click(move |_, _, cx| cx.reveal_path(&reveal_path)).into_any_element(),
                        button("dd-close", t!("data_dictionary.close").into_owned()).primary().on_click(cx.listener(|this, _, window, cx| this.close_tab(window, cx))).into_any_element(),
                    ],
                )
            }
            RunPhase::Failed(message) => (
                div().debug_selector(|| "dd-run-failed".into()).p(px(12.0)).text_size(px(12.5)).text_color(theme::danger()).child(t!("data_dictionary.failed", error = message).into_owned()).into_any_element(),
                vec![button("dd-close", t!("data_dictionary.close").into_owned()).primary().on_click(cx.listener(|this, _, window, cx| this.close_tab(window, cx))).into_any_element()],
            ),
            RunPhase::Cancelled => (
                div().debug_selector(|| "dd-run-cancelled".into()).p(px(12.0)).text_size(px(12.5)).text_color(theme::warning()).child(t!("data_dictionary.cancelled").into_owned()).into_any_element(),
                vec![button("dd-close", t!("data_dictionary.close").into_owned()).primary().on_click(cx.listener(|this, _, window, cx| this.close_tab(window, cx))).into_any_element()],
            ),
        };
        let header = div()
            .h(px(48.0))
            .flex_shrink_0()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .child(Icon::empty().path("icons/download.svg").size(px(16.0)).text_color(theme::accent()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().debug_selector(|| "dd-run-title".into()).truncate().text_size(px(13.0)).child(t!("data_dictionary.title", name = self.label.clone()).into_owned()))
                    .child(div().debug_selector(|| "dd-run-detail".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(self.connection_name.clone())),
            );
        div()
            .id(("dd-run", tab_id))
            .debug_selector(|| "dd-run".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .child(div().h(px(44.0)).flex_shrink_0().px(px(12.0)).flex().items_center().justify_end().gap(px(8.0)).border_t_1().border_color(theme::border()).bg(theme::chrome()).children(buttons))
    }
}
