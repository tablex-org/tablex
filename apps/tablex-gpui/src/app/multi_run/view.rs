//! The Run on Databases tab: the statements at the top, the targets as a tree of checkboxes (a connection, its databases or schemas), the
//! options, and what each target did. Not a wizard: one page, so a run can be set up again and started again from it.
//!
//! The list of targets and the list of results are `uniform_list`s over plain rows (no entity per row); the result grid of the target
//! that is selected is the app's own `gpui-component` table over the first rows its statement returned.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{uniform_list, Entity, SharedString, Subscription, UniformListScrollHandle, WeakEntity};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::table::{DataTable, TableState};
use gpui_component::IndexPath;

use super::runner::{Run, Settings, Status, TargetResult, Tx, DEFAULT_PARALLEL, KEPT_ROWS, MAX_PARALLEL};
use super::{transactions_available, ConnectionTargets, RunRequest};
use crate::app::affected_preview::RowsDelegate;
use crate::app::data_transfer::Namespace;
use crate::app::file_run::run::OnError;
use crate::app::*;
use crate::script_run::format_duration;

const ROW_HEIGHT: f32 = 26.0;
const PARALLEL_CHOICES: [usize; 5] = [1, 2, 4, 8, MAX_PARALLEL];

/// A line of the targets tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeRow {
    Connection(usize),
    Target(usize, usize),
    /// A connection whose databases the navigator has not loaded.
    NotLoaded(usize),
}

pub(in crate::app) struct MultiRunView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    source_tab: Option<u64>,
    statements: Vec<String>,
    /// The statements as one text, for the line at the top.
    preview: String,
    write: Option<String>,
    connections: Vec<ConnectionTargets>,
    checked: Vec<Vec<bool>>,
    collapsed: Vec<bool>,
    rows: Vec<TreeRow>,
    tree_scroll: UniformListScrollHandle,
    on_error: OnError,
    on_error_select: Entity<SelectState<Vec<SharedString>>>,
    parallel: usize,
    parallel_select: Entity<SelectState<Vec<SharedString>>>,
    transaction: bool,
    /// The run that is going or ended, and what it did as of the last tick.
    run: Option<Arc<Run>>,
    results: Vec<TargetResult>,
    /// The run (or the end of its transactions) is still working.
    busy: bool,
    cancelling: bool,
    selected: Option<usize>,
    results_scroll: UniformListScrollHandle,
    /// The grid of each target whose result set is on screen (made when it is first selected).
    grids: HashMap<usize, Entity<TableState<RowsDelegate>>>,
    notice: Option<String>,
    _subscriptions: Vec<Subscription>,
}

fn status_label(status: &Status) -> String {
    match status {
        Status::Waiting => t!("multi_run.status_waiting"),
        Status::Running => t!("multi_run.status_running"),
        Status::Done => t!("multi_run.status_done"),
        Status::Failed(_) => t!("multi_run.status_failed"),
        Status::Unconfirmed(_) => t!("multi_run.status_unconfirmed"),
        Status::Skipped => t!("multi_run.status_skipped"),
        Status::Cancelled => t!("multi_run.status_cancelled"),
    }
    .into_owned()
}

fn status_color(status: &Status) -> gpui::Rgba {
    match status {
        Status::Done => theme::success(),
        Status::Failed(_) => theme::danger(),
        Status::Running => theme::accent(),
        Status::Cancelled | Status::Skipped | Status::Unconfirmed(_) => theme::warning(),
        Status::Waiting => theme::text_faint(),
    }
}

fn tx_text(tx: &Tx) -> Option<String> {
    match tx {
        Tx::None => None,
        Tx::Open => Some(t!("multi_run.tx_open").into_owned()),
        Tx::Committed => Some(t!("multi_run.tx_committed").into_owned()),
        Tx::RolledBack => Some(t!("multi_run.tx_rolled_back").into_owned()),
        Tx::CommitFailed(error) => Some(t!("multi_run.tx_commit_failed", error = error).into_owned()),
    }
}

/// What a target did, in a few words: the statements that ran and the rows they changed, or the rows of the last result set.
fn result_text(result: &TargetResult) -> String {
    if matches!(result.status, Status::Waiting | Status::Skipped) {
        return String::new();
    }
    let mut parts = vec![t!("multi_run.result_statements", count = result.statements).into_owned()];
    if result.affected > 0 {
        parts.push(t!("multi_run.result_rows_changed", rows = result.affected).into_owned());
    }
    if let Some(grid) = &result.grid {
        use crate::grid::GridSource as _;
        parts.push(t!("multi_run.result_rows", rows = grid.row_count()).into_owned());
    }
    parts.join(" \u{00B7} ")
}

impl MultiRunView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, source_tab: Option<u64>, preview: String, statements: Vec<String>, write: Option<String>, connections: Vec<ConnectionTargets>, chosen: Vec<Namespace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let checked: Vec<Vec<bool>> = connections.iter().map(|connection| connection.namespaces.iter().map(|namespace| chosen.contains(namespace)).collect()).collect();
        let on_error_select = cx.new(|cx| SelectState::new(vec![SharedString::from(t!("multi_run.on_error_stop").into_owned()), SharedString::from(t!("multi_run.on_error_continue").into_owned())], Some(IndexPath::default().row(0)), window, cx));
        let default_parallel = PARALLEL_CHOICES.iter().position(|choice| *choice == DEFAULT_PARALLEL).unwrap_or(0);
        let parallel_select = cx.new(|cx| SelectState::new(PARALLEL_CHOICES.iter().map(|choice| SharedString::from(choice.to_string())).collect::<Vec<_>>(), Some(IndexPath::default().row(default_parallel)), window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&on_error_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    this.on_error = if select.read(cx).selected_index(cx).is_some_and(|index| index.row == 1) { OnError::Continue } else { OnError::Stop };
                    cx.notify();
                }
            }),
            cx.subscribe_in(&parallel_select, window, |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    if let Some(choice) = select.read(cx).selected_index(cx).and_then(|index| PARALLEL_CHOICES.get(index.row)) {
                        this.parallel = *choice;
                        cx.notify();
                    }
                }
            }),
        ];
        let collapsed = vec![false; connections.len()];
        let mut view = Self {
            root,
            tab_id,
            source_tab,
            statements,
            preview,
            write,
            connections,
            checked,
            collapsed,
            rows: Vec::new(),
            tree_scroll: UniformListScrollHandle::new(),
            on_error: OnError::Stop,
            on_error_select,
            parallel: DEFAULT_PARALLEL,
            parallel_select,
            transaction: false,
            run: None,
            results: Vec::new(),
            busy: false,
            cancelling: false,
            selected: None,
            results_scroll: UniformListScrollHandle::new(),
            grids: HashMap::new(),
            notice: None,
            _subscriptions: subscriptions,
        };
        view.rebuild_rows();
        view
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        for (at, connection) in self.connections.iter().enumerate() {
            self.rows.push(TreeRow::Connection(at));
            if self.collapsed[at] {
                continue;
            }
            if connection.namespaces.is_empty() {
                self.rows.push(TreeRow::NotLoaded(at));
            }
            self.rows.extend((0..connection.namespaces.len()).map(|target| TreeRow::Target(at, target)));
        }
    }

    /// The targets that are checked, in the order of the tree.
    fn chosen(&self) -> Vec<Namespace> {
        self.connections.iter().zip(&self.checked).flat_map(|(connection, checked)| connection.namespaces.iter().zip(checked).filter(|(_, on)| **on).map(|(namespace, _)| namespace.clone())).collect()
    }

    /// The connections that have a target checked.
    fn chosen_kinds(&self) -> Vec<ConnectionKind> {
        self.connections.iter().zip(&self.checked).filter(|(_, checked)| checked.iter().any(|on| *on)).map(|(connection, _)| connection.kind).collect()
    }

    /// Manual transactions are off while a connection that has none is chosen.
    fn transactions_blocked_by(&self) -> Option<SharedString> {
        self.connections.iter().zip(&self.checked).find(|(connection, checked)| !transactions_available(connection.kind) && checked.iter().any(|on| *on)).map(|(connection, _)| connection.name.clone())
    }

    fn mysql_chosen(&self) -> bool {
        self.chosen_kinds().iter().any(|kind| matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb))
    }

    pub(super) fn refused(&mut self, message: String, cx: &mut Context<Self>) {
        self.notice = Some(message);
        cx.notify();
    }

    /// The worker started: from now on the tab shows what the run does.
    pub(super) fn run_started(&mut self, run: Arc<Run>, cx: &mut Context<Self>) {
        self.results = run.snapshot();
        self.run = Some(run);
        self.busy = true;
        self.cancelling = false;
        self.selected = None;
        self.grids.clear();
        self.notice = None;
        cx.notify();
    }

    pub(super) fn tick(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = &self.run {
            self.results = run.snapshot();
        }
        cx.notify();
    }

    pub(super) fn finished(&mut self, cx: &mut Context<Self>) {
        self.busy = false;
        self.cancelling = false;
        self.tick(cx);
    }

    pub(in crate::app) fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let targets = self.chosen();
        let settings = Settings { on_error: self.on_error, transaction: self.transaction && self.transactions_blocked_by().is_none(), parallel: self.parallel };
        let request = RunRequest { tab_id: self.tab_id, source_tab: self.source_tab, targets, statements: self.statements.clone(), write: self.write.clone(), settings };
        self.notice = None;
        let _ = self.root.update(cx, |root, cx| root.start_multi_run(request, window, cx));
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self.run.clone() {
            self.cancelling = true;
            std::thread::spawn(move || run.cancel());
            cx.notify();
        }
    }

    pub(in crate::app) fn end(&mut self, commit: bool, cx: &mut Context<Self>) {
        // Working until the app says it ended (the app cannot update this view while this click is being handled).
        self.busy = true;
        cx.notify();
        let tab_id = self.tab_id;
        let _ = self.root.update(cx, |root, cx| root.end_multi_run_transactions(tab_id, commit, cx));
    }

    fn set_all(&mut self, on: bool, cx: &mut Context<Self>) {
        for checked in &mut self.checked {
            checked.iter_mut().for_each(|slot| *slot = on);
        }
        cx.notify();
    }

    fn toggle_connection(&mut self, at: usize, cx: &mut Context<Self>) {
        let all = self.checked[at].iter().all(|on| *on);
        self.checked[at].iter_mut().for_each(|slot| *slot = !all);
        cx.notify();
    }

    pub(in crate::app) fn select_result(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(at);
        self.ensure_grid(at, window, cx);
        cx.notify();
    }

    /// The table of the selected target's result set, made when the rows are there and it is first looked at.
    fn ensure_grid(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.grids.contains_key(&at) {
            return;
        }
        if let Some(source) = self.results.get(at).and_then(|result| result.grid.clone()) {
            let grid = cx.new(|cx| TableState::new(RowsDelegate::new(source), window, cx));
            self.grids.insert(at, grid);
        }
    }

    /// Checks exactly the targets in `wanted` (a test picks by name, the tree being whatever a server lists).
    #[cfg(test)]
    pub(in crate::app) fn choose_for_test(&mut self, wanted: &[Namespace], cx: &mut Context<Self>) {
        for (connection, checked) in self.connections.iter().zip(self.checked.iter_mut()) {
            for (namespace, slot) in connection.namespaces.iter().zip(checked.iter_mut()) {
                *slot = wanted.contains(namespace);
            }
        }
        cx.notify();
    }

    /// Every target of the tree, in its order.
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn namespaces_for_test(&self) -> Vec<Namespace> {
        self.connections.iter().flat_map(|connection| connection.namespaces.iter().cloned()).collect()
    }

    /// The error policy and the transaction option, as the tab's controls would set them.
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn set_options_for_test(&mut self, continue_on_error: bool, transaction: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.on_error = if continue_on_error { OnError::Continue } else { OnError::Stop };
        self.transaction = transaction;
        self.on_error_select.update(cx, |select, cx| select.set_selected_index(Some(IndexPath::default().row(usize::from(continue_on_error))), window, cx));
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> Snapshot {
        Snapshot {
            chosen: self.chosen(),
            results: self.results.iter().map(|result| (result.status.clone(), result.tx.clone(), result.statements, result.affected)).collect(),
            busy: self.busy,
            notice: self.notice.clone(),
            selected: self.selected,
            transaction: self.transaction,
            parallel: self.parallel,
            on_error_continue: self.on_error == OnError::Continue,
            targets: self.rows.iter().filter(|row| matches!(row, TreeRow::Target(..))).count(),
        }
    }
}

/// What a test reads of the tab.
#[cfg(test)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) chosen: Vec<Namespace>,
    pub(in crate::app) results: Vec<(Status, Tx, usize, u64)>,
    pub(in crate::app) busy: bool,
    pub(in crate::app) notice: Option<String>,
    pub(in crate::app) selected: Option<usize>,
    pub(in crate::app) transaction: bool,
    pub(in crate::app) parallel: usize,
    pub(in crate::app) on_error_continue: bool,
    /// The target rows the tree shows.
    pub(in crate::app) targets: usize,
}

impl Render for MultiRunView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(at) = self.selected {
            self.ensure_grid(at, window, cx);
        }
        let chosen = self.chosen();
        let total: usize = self.connections.iter().map(|connection| connection.namespaces.len()).sum();
        let running = self.busy && !self.run.as_ref().is_some_and(|run| run.is_finished());
        let waiting = self.run.as_ref().map_or(0, |run| run.open_transactions());
        let blocked = self.transactions_blocked_by();
        let small = |id: &'static str, label: String| Button::new(id).label(label).compact().small().debug_selector(move || id.into());

        // ---- header: the statements and what can be done now
        let summary = if self.statements.len() == 1 { t!("multi_run.statement_one").into_owned() } else { t!("multi_run.statements", count = self.statements.len()).into_owned() };
        let first_line: String = self.preview.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
        let run_label = if chosen.len() == 1 { t!("multi_run.run_one").into_owned() } else { t!("multi_run.run", count = chosen.len()).into_owned() };
        let header = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .px(px(12.0))
            .h(px(theme::HEADER_HEIGHT + 12.0))
            .flex_shrink_0()
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .child(div().flex_shrink_0().text_size(px(12.0)).font_weight(gpui::FontWeight::SEMIBOLD).child(t!("multi_run.tab_title")))
            .child(div().debug_selector(|| "mr-statement".into()).flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(theme::text_muted()).child(format!("{summary} \u{00B7} {first_line}")))
            // Transactions that wait are decided first: a new run would let go of their sessions (and so roll them back) unasked.
            .child(small("mr-run", run_label).primary().disabled(chosen.is_empty() || self.busy || waiting > 0).on_click(cx.listener(|this, _, window, cx| this.start(window, cx))))
            .when(running, |this| this.child(small("mr-cancel", if self.cancelling { t!("multi_run.cancelling").into_owned() } else { t!("multi_run.cancel").into_owned() }).danger().disabled(self.cancelling).on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))))
            .when(waiting > 0 && !running, |this| {
                this.child(small("mr-commit", t!("multi_run.commit_all").into_owned()).primary().disabled(self.busy).on_click(cx.listener(|this, _, _, cx| this.end(true, cx))))
                    .child(small("mr-rollback", t!("multi_run.rollback_all").into_owned()).outline().disabled(self.busy).on_click(cx.listener(|this, _, _, cx| this.end(false, cx))))
            });

        // ---- the targets tree
        let tree_rows = self.rows.clone();
        let tree = uniform_list(
            "mr-tree-list",
            tree_rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|index| match tree_rows[index] {
                        TreeRow::Connection(at) => {
                            let connection = &this.connections[at];
                            let all = this.checked[at].iter().all(|on| *on) && !this.checked[at].is_empty();
                            let collapsed = this.collapsed[at];
                            div()
                                .h(px(ROW_HEIGHT))
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .px(px(6.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(
                                    div().id(("mr-fold", at)).w(px(16.0)).flex_shrink_0().cursor_pointer().child(Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown }).size(px(12.0)).text_color(theme::text_muted())).on_click(cx.listener(move |this, _, _, cx| {
                                        this.collapsed[at] = !this.collapsed[at];
                                        this.rebuild_rows();
                                        cx.notify();
                                    })),
                                )
                                .child(div().debug_selector(move || format!("mr-conn-{at}")).flex_1().min_w_0().text_size(px(12.0)).child(Checkbox::new(("mr-conn-box", at)).label(connection.name.clone()).checked(all).on_click(cx.listener(move |this, _, _, cx| this.toggle_connection(at, cx)))))
                                .into_any_element()
                        }
                        TreeRow::NotLoaded(at) => div().debug_selector(move || format!("mr-not-loaded-{at}")).px(px(30.0)).py(px(4.0)).text_size(px(11.0)).text_color(theme::text_faint()).child(t!("multi_run.not_loaded")).into_any_element(),
                        TreeRow::Target(at, target) => {
                            let namespace = &this.connections[at].namespaces[target];
                            let on = this.checked[at][target];
                            div()
                                .h(px(ROW_HEIGHT))
                                .flex()
                                .items_center()
                                .pl(px(30.0))
                                .pr(px(6.0))
                                .child(div().debug_selector(move || format!("mr-target-{at}-{target}")).flex_1().min_w_0().text_size(px(12.0)).child(Checkbox::new(("mr-box", at * 100_000 + target)).label(namespace.label()).checked(on).on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    this.checked[at][target] = *checked;
                                    cx.notify();
                                }))))
                                .into_any_element()
                        }
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.tree_scroll)
        .h_full();
        let targets_pane = div()
            .debug_selector(|| "mr-tree".into())
            .w(px(300.0))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .h(px(30.0))
                    .flex_shrink_0()
                    .child(div().flex_1().text_size(px(11.5)).font_weight(gpui::FontWeight::SEMIBOLD).child(t!("multi_run.targets")))
                    .child(div().debug_selector(|| "mr-chosen".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("multi_run.targets_chosen", chosen = chosen.len(), total = total).into_owned()))
                    .child(small("mr-all", t!("multi_run.select_all").into_owned()).ghost().on_click(cx.listener(|this, _, _, cx| this.set_all(true, cx))))
                    .child(small("mr-none", t!("multi_run.select_none").into_owned()).ghost().on_click(cx.listener(|this, _, _, cx| this.set_all(false, cx)))),
            )
            .child(div().flex_1().min_h_0().child(tree));

        // ---- options
        let options = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.0))
            .px(px(10.0))
            .py(px(6.0))
            .flex_shrink_0()
            .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(t!("multi_run.on_error")))
            .child(div().debug_selector(|| "mr-on-error".into()).w(px(240.0)).child(Select::new(&self.on_error_select).small().w_full().disabled(self.busy)))
            .child(div().text_size(px(11.5)).text_color(theme::text_muted()).child(t!("multi_run.parallel")))
            .child(div().debug_selector(|| "mr-parallel".into()).w(px(80.0)).child(Select::new(&self.parallel_select).small().w_full().disabled(self.busy)))
            .child(
                div().debug_selector(|| "mr-transaction".into()).child(
                    Checkbox::new("mr-transaction-box")
                        .label(ts!("multi_run.transaction"))
                        .checked(self.transaction && blocked.is_none())
                        .disabled(self.busy || blocked.is_some())
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.transaction = *checked;
                            cx.notify();
                        })),
                ),
            );
        let note = |id: &'static str, text: String, color: gpui::Rgba| div().debug_selector(move || id.into()).px(px(10.0)).pb(px(4.0)).text_size(px(11.0)).text_color(color).child(text);
        let notes = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .when(self.transaction && blocked.is_none(), |this| this.child(note("mr-transaction-hint", t!("multi_run.transaction_hint").into_owned(), theme::text_muted())))
            .when(self.transaction && blocked.is_none() && self.mysql_chosen(), |this| this.child(note("mr-implicit-commit", t!("multi_run.implicit_commit").into_owned(), theme::warning())))
            .when_some(blocked, |this, name| this.child(note("mr-transaction-unavailable", t!("multi_run.transaction_unavailable", name = name.to_string()).into_owned(), theme::warning())))
            .when_some(self.notice.clone(), |this, text| this.child(note("mr-notice", text, theme::danger())))
            .when(waiting > 0, |this| this.child(note("mr-pending", t!("multi_run.pending_transactions", count = waiting).into_owned(), theme::warning())))
            .when(self.run.as_ref().is_some_and(|run| run.is_finished()) && !self.results.is_empty(), |this| {
                let count = |wanted: fn(&Status) -> bool| self.results.iter().filter(|result| wanted(&result.status)).count();
                let (done, failed, skipped, cancelled) = (count(|status| *status == Status::Done), count(|status| matches!(status, Status::Failed(_))), count(|status| *status == Status::Skipped), count(|status| *status == Status::Cancelled));
                let mut text = t!("multi_run.summary_done", done = done, total = self.results.len()).into_owned();
                let unconfirmed = count(|status| matches!(status, Status::Unconfirmed(_)));
                for (number, key) in [(failed, 0), (skipped, 1), (cancelled, 2), (unconfirmed, 3)] {
                    if number > 0 {
                        text.push(' ');
                        text.push_str(&match key {
                            0 => t!("multi_run.summary_failed", failed = number),
                            1 => t!("multi_run.summary_skipped", skipped = number),
                            2 => t!("multi_run.summary_cancelled", cancelled = number),
                            _ => t!("multi_run.summary_unconfirmed", unconfirmed = number),
                        });
                    }
                }
                this.child(note("mr-summary", text, theme::text_muted()))
            });

        // ---- results
        let shown = self.results.clone();
        let names: Vec<(String, String)> = self.run.as_ref().map_or_else(Vec::new, |run| run.targets().iter().map(|target| (self.connections.iter().find(|connection| connection.id == target.connection).map_or_else(|| target.connection.clone(), |connection| connection.name.to_string()), target.label().to_string())).collect());
        let selected = self.selected;
        let result_rows = uniform_list(
            "mr-results-list",
            shown.len(),
            cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|index| {
                        let result = &shown[index];
                        let (connection, label) = &names[index];
                        let failed = match &result.status {
                            Status::Failed(message) | Status::Unconfirmed(message) => Some(message.clone()),
                            _ => None,
                        };
                        let tail = failed.or_else(|| tx_text(&result.tx)).unwrap_or_default();
                        let elapsed = result.elapsed().map(format_duration).unwrap_or_default();
                        div()
                            .id(("mr-result", index))
                            .debug_selector(move || format!("mr-result-{index}"))
                            .w_full()
                            .h(px(ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .px(px(10.0))
                            .text_size(px(12.0))
                            .cursor_pointer()
                            .when(selected == Some(index), |row| row.bg(theme::selected()))
                            .hover(|row| row.bg(theme::hover()))
                            .on_click(cx.listener(move |this, _, window, cx| this.select_result(index, window, cx)))
                            .child(div().w(px(190.0)).flex_shrink_0().truncate().child(format!("{connection} \u{00B7} {label}")))
                            .child(div().debug_selector(move || format!("mr-status-{index}")).w(px(76.0)).flex_shrink_0().font_weight(gpui::FontWeight::SEMIBOLD).text_color(status_color(&result.status)).child(status_label(&result.status)))
                            .child(div().w(px(210.0)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(result_text(result)))
                            .child(div().w(px(70.0)).flex_shrink_0().text_color(theme::text_muted()).child(elapsed))
                            .child(div().flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(if matches!(result.status, Status::Failed(_)) { theme::danger() } else { theme::text_muted() }).child(tail))
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.results_scroll)
        .h_full();
        let header_row = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(10.0))
            .h(px(22.0))
            .flex_shrink_0()
            .text_size(px(10.5))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(theme::text_faint())
            .child(div().w(px(190.0)).flex_shrink_0().child(t!("multi_run.col_target")))
            .child(div().w(px(76.0)).flex_shrink_0().child(t!("multi_run.col_status")))
            .child(div().w(px(210.0)).flex_shrink_0().child(t!("multi_run.col_result")))
            .child(div().w(px(70.0)).flex_shrink_0().child(t!("multi_run.col_time")))
            .child(div().flex_1().child(t!("multi_run.col_error")));
        let detail: gpui::AnyElement = match self.selected.and_then(|at| self.results.get(at).map(|result| (at, result))) {
            None => div().debug_selector(|| "mr-detail-none".into()).p(px(10.0)).text_size(px(12.0)).text_color(theme::text_faint()).child(t!("multi_run.detail_none")).into_any_element(),
            Some((at, result)) => match (&result.status, self.grids.get(&at)) {
                (_, Some(grid)) => div()
                    .flex()
                    .flex_col()
                    .size_full()
                    .child(div().px(px(10.0)).py(px(3.0)).text_size(px(11.0)).text_color(theme::text_faint()).child(t!("multi_run.kept_rows", rows = KEPT_ROWS).into_owned()))
                    .child(div().debug_selector(|| "mr-grid".into()).flex_1().min_h_0().child(DataTable::new(grid).stripe(true)))
                    .into_any_element(),
                (Status::Failed(message) | Status::Unconfirmed(message), _) => div().debug_selector(|| "mr-detail-error".into()).p(px(10.0)).text_size(px(12.0)).text_color(theme::danger()).child(message.clone()).into_any_element(),
                (Status::Waiting | Status::Running, _) => div().debug_selector(|| "mr-detail-waiting".into()).p(px(10.0)).text_size(px(12.0)).text_color(theme::text_faint()).child(t!("multi_run.detail_waiting")).into_any_element(),
                (Status::Skipped, _) => div().debug_selector(|| "mr-detail-skipped".into()).p(px(10.0)).text_size(px(12.0)).text_color(theme::text_faint()).child(t!("multi_run.detail_skipped")).into_any_element(),
                (Status::Cancelled, _) => div().debug_selector(|| "mr-detail-cancelled".into()).p(px(10.0)).text_size(px(12.0)).text_color(theme::text_faint()).child(t!("multi_run.detail_cancelled")).into_any_element(),
                (Status::Done, None) => div().debug_selector(|| "mr-detail-no-rows".into()).p(px(10.0)).text_size(px(12.0)).text_color(theme::text_muted()).child(t!("multi_run.detail_no_rows", rows = result.affected).into_owned()).into_any_element(),
            },
        };
        let results_pane = div()
            .debug_selector(|| "mr-results".into())
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .child(options)
            .child(notes)
            .child(header_row)
            .child(div().h(px(ROW_HEIGHT * 5.0)).flex_shrink_0().border_y_1().border_color(theme::border()).child(result_rows))
            .child(div().debug_selector(|| "mr-detail".into()).flex_1().min_h_0().child(detail));
        div()
            .debug_selector(|| "multi-run-view".into())
            // The tab's wrapper is not a flex box: without a size of its own the view is as tall as its rows.
            .size_full()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .child(header)
            .child(div().flex().flex_1().min_h_0().child(targets_pane).child(results_pane))
    }
}
