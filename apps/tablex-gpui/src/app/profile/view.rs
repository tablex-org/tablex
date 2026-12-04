//! The Column Profile tab: its entity, what its controls do, and how it looks.
//!
//! Top to bottom: the toolbar (what was read: the whole table or a sample, Profile all rows, Refresh, Cancel, Copy); one row per column
//! (a `uniform_list`, so only the rows in view are built, and no row has an entity, a listener or a timer of its own); and, for the
//! column selected, its numbers, its most frequent values and (numbers and dates) its histogram.
//!
//! The profile runs on a worker thread (`run`); the tab hears each column over a channel and applies everything that has arrived in one
//! go. A histogram is read when its column is selected (one more session, one more worker), never ahead of time.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use gpui::{uniform_list, ClipboardItem, FocusHandle, MouseButton, MouseDownEvent, SharedString, Task, UniformListScrollHandle, WeakEntity};
use gpui_component::scroll::Scrollbar;

use super::super::structure_edit::apply::ApplyControl;
use super::super::*;
use super::model::{self, grouped, ColumnProfile, Histogram, Scope};
use super::run::{self, Event, HistogramJob, Job};
use super::sql::{Kind, Sample};
use super::ProfileTarget;

const ROW_HEIGHT: f32 = 26.0;
const HEADER_HEIGHT: f32 = 28.0;
const DETAIL_HEIGHT: f32 = 270.0;
/// The widest value shown in a list (the rest is cut off).
const SHOWN: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Idle,
    Reading,
    Done,
    Cancelled,
    Failed(String),
}

/// A column of the table: what it is, and its numbers once they are read.
struct Entry {
    name: SharedString,
    data_type: SharedString,
    profile: Option<ColumnProfile>,
}

/// The histogram of a column.
enum Chart {
    Loading,
    Ready(Histogram),
    Failed(String),
}

pub(in crate::app) struct ProfileView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    target: ProfileTarget,
    /// Only this column is profiled (Profile Column).
    only: Option<String>,
    /// The last run read all the rows.
    all_rows: bool,
    phase: Phase,
    scope: Option<Scope>,
    entries: Vec<Entry>,
    selected: Option<usize>,
    charts: HashMap<usize, Chart>,
    notice: Option<String>,
    list_scroll: UniformListScrollHandle,
    focus: FocusHandle,
    /// The run in flight, and what stops it.
    run: u64,
    control: Option<Arc<ApplyControl>>,
    chart_controls: Vec<Arc<ApplyControl>>,
    tasks: Vec<Task<()>>,
    chart_tasks: Vec<Task<()>>,
}

fn clip(text: &str) -> String {
    if text.chars().count() <= SHOWN {
        return text.to_owned();
    }
    let cut: String = text.chars().take(SHOWN).collect();
    format!("{cut}…")
}

impl ProfileView {
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, target: ProfileTarget, only: Option<String>, cx: &mut Context<Self>) -> Self {
        Self {
            root,
            tab_id,
            target,
            only,
            all_rows: false,
            phase: Phase::Idle,
            scope: None,
            entries: Vec::new(),
            selected: None,
            charts: HashMap::new(),
            notice: None,
            list_scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            run: 0,
            control: None,
            chart_controls: Vec::new(),
            tasks: Vec::new(),
            chart_tasks: Vec::new(),
        }
    }

    fn reading(&self) -> bool {
        self.phase == Phase::Reading
    }

    fn source(&self, cx: &gpui::App) -> Result<super::super::find_data::run::FindSource, String> {
        match self.root.read_with(cx, |root, _| root.find_data_source(&self.target.connection)) {
            Ok(source) => source,
            Err(_) => Err(t!("profile.closed").into_owned()),
        }
    }

    fn namespace(&self) -> super::super::data_transfer::Namespace {
        super::super::data_transfer::Namespace { connection: self.target.connection.clone(), database: self.target.database.clone(), schema: self.target.schema.clone() }
    }

    /// Starts reading: the table's columns, its size, then each column. `all_rows`: not a sample.
    pub(in crate::app) fn start(&mut self, all_rows: bool, cx: &mut Context<Self>) {
        let source = self.source(cx);
        self.start_with(source, all_rows, cx);
    }

    /// [`Self::start`] with the session's source in hand (the app, which is being updated while it opens the tab, cannot be asked).
    pub(in crate::app) fn start_with(&mut self, source: Result<super::super::find_data::run::FindSource, String>, all_rows: bool, cx: &mut Context<Self>) {
        if self.reading() {
            return;
        }
        let source = match source {
            Ok(source) => source,
            Err(message) => {
                self.phase = Phase::Failed(message);
                return cx.notify();
            }
        };
        self.stop_charts();
        self.entries.clear();
        self.scope = None;
        self.selected = None;
        self.charts.clear();
        self.notice = None;
        self.all_rows = all_rows;
        self.run += 1;
        let run = self.run;
        self.phase = Phase::Reading;
        let control = Arc::new(ApplyControl::default());
        self.control = Some(control.clone());
        let job = Job {
            namespace: self.namespace(),
            kind: self.target.kind,
            table: self.target.table.clone(),
            is_table: self.target.is_table,
            only: self.only.clone(),
            all_rows,
            source,
            control,
        };
        let (sender, receiver) = smol::channel::unbounded::<Event>();
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                run::run(job, &|event| {
                    let _ = sender.send_blocking(event);
                })
            })
            .await
        });
        let task = cx.spawn(async move |this, cx| {
            // Everything that has arrived is applied together: one repaint per batch.
            while let Ok(first) = receiver.recv().await {
                let mut batch = vec![first];
                while let Ok(event) = receiver.try_recv() {
                    batch.push(event);
                }
                if this.update(cx, |this, cx| this.apply(run, batch, cx)).is_err() {
                    break;
                }
            }
        });
        self.tasks = vec![cx.spawn(async move |_, _| work.await), task];
        cx.notify();
    }

    fn apply(&mut self, run: u64, events: Vec<Event>, cx: &mut Context<Self>) {
        if run != self.run || !self.reading() {
            return;
        }
        for event in events {
            match event {
                Event::Columns(columns) => {
                    self.entries = columns.into_iter().map(|(name, data_type)| Entry { name: name.into(), data_type: data_type.into(), profile: None }).collect();
                    self.selected = (!self.entries.is_empty()).then_some(0);
                }
                Event::Scope(scope) => self.scope = Some(scope),
                Event::Column(profile) => {
                    if let Some(at) = self.entries.iter().position(|entry| *entry.name == *profile.name && entry.profile.is_none()) {
                        self.entries[at].profile = Some(*profile);
                        if self.selected == Some(at) {
                            self.want_chart(at, cx);
                        }
                    }
                }
                Event::Failed(message) => {
                    self.phase = Phase::Failed(message);
                    self.control = None;
                }
                Event::Finished => {
                    if self.reading() {
                        self.phase = Phase::Done;
                    }
                    self.control = None;
                }
            }
        }
        cx.notify();
    }

    /// Stops the run: no statement starts, the one in flight is cancelled and the session goes. What was read stays.
    pub(in crate::app) fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(control) = self.control.take() {
            cx.background_executor().spawn(async move { smol::unblock(move || control.cancel()).await }).detach();
        }
        if self.reading() {
            self.run += 1;
            self.tasks.clear();
            self.phase = Phase::Cancelled;
            cx.notify();
        }
    }

    fn stop_charts(&mut self) {
        self.chart_tasks.clear();
        let controls = std::mem::take(&mut self.chart_controls);
        if !controls.is_empty() {
            // A driver cancel is a round trip: not on the UI thread.
            std::thread::spawn(move || controls.iter().for_each(|control| control.cancel()));
        }
    }

    // ---- the selected column ---------------------------------------------------------------------------------

    pub(in crate::app) fn select(&mut self, at: usize, cx: &mut Context<Self>) {
        if at >= self.entries.len() || self.selected == Some(at) {
            return;
        }
        self.selected = Some(at);
        self.want_chart(at, cx);
        cx.notify();
    }

    fn move_selection(&mut self, by: isize, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let at = match self.selected {
            Some(at) => (at as isize + by).clamp(0, self.entries.len() as isize - 1) as usize,
            None => 0,
        };
        self.selected = None;
        self.select(at, cx);
        self.list_scroll.scroll_to_item(at, gpui::ScrollStrategy::Nearest);
    }

    /// Reads the histogram of column `at` unless it is read already (or being read).
    fn want_chart(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(profile) = self.entries.get(at).and_then(|entry| entry.profile.as_ref()).filter(|profile| profile.has_histogram()) else { return };
        if self.charts.contains_key(&at) || self.scope.is_none() {
            return;
        }
        let scope = self.scope.clone().unwrap_or(Scope { total: None, estimate: None, sample: None, approximate: false, percent: None });
        let sample = match scope.sample {
            Some(limit) => Sample::Rows { limit, percent: scope.percent },
            None => Sample::Whole,
        };
        let source = match self.source(cx) {
            Ok(source) => source,
            Err(message) => {
                self.charts.insert(at, Chart::Failed(message));
                return;
            }
        };
        let control = Arc::new(ApplyControl::default());
        self.chart_controls.push(control.clone());
        let job = HistogramJob {
            namespace: self.namespace(),
            kind: self.target.kind,
            table: self.target.table.clone(),
            column: profile.name.clone(),
            data_type: profile.data_type.clone(),
            non_null: profile.non_null,
            sample,
            source,
            control,
        };
        self.charts.insert(at, Chart::Loading);
        let run = self.run;
        let work = cx.background_executor().spawn(async move { smol::unblock(move || run::run_histogram(job)).await });
        self.chart_tasks.push(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.run == run && this.charts.contains_key(&at) {
                    this.charts.insert(at, match result {
                        Ok(histogram) => Chart::Ready(histogram),
                        Err(message) => Chart::Failed(message),
                    });
                    cx.notify();
                }
            });
        }));
    }

    // ---- the report ------------------------------------------------------------------------------------------

    fn scope_text(&self) -> Option<String> {
        let scope = self.scope.as_ref()?;
        Some(match (scope.sample, scope.total) {
            (Some(rows), _) => match scope.estimate.filter(|estimate| *estimate > rows) {
                Some(total) => t!("profile.scope_sample_of", rows = grouped(rows), total = grouped(total)).into_owned(),
                None => t!("profile.scope_sample", rows = grouped(rows)).into_owned(),
            },
            (None, Some(total)) => t!("profile.scope_all", rows = grouped(total)).into_owned(),
            (None, None) => t!("profile.scope_all_big", rows = grouped(super::sql::SAMPLE_ABOVE)).into_owned(),
        })
    }

    fn report_title(&self) -> String {
        match &self.only {
            Some(column) => t!("profile.tab_title_column", table = self.target.table.clone(), column = column.clone()).into_owned(),
            None => t!("profile.report_title", table = self.target.table.clone()).into_owned(),
        }
    }

    fn profiles(&self) -> Vec<ColumnProfile> {
        self.entries.iter().filter_map(|entry| entry.profile.clone()).collect()
    }

    pub(in crate::app) fn copy_markdown(&mut self, cx: &mut Context<Self>) {
        let text = model::markdown(&self.report_title(), &self.scope_text().unwrap_or_default(), &self.profiles());
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.notice = Some(t!("profile.copied_markdown").into_owned());
        cx.notify();
    }

    pub(in crate::app) fn copy_csv(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(model::csv(&self.profiles())));
        self.notice = Some(t!("profile.copied_csv").into_owned());
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> Snapshot {
        Snapshot {
            reading: self.reading(),
            failed: match &self.phase {
                Phase::Failed(message) => Some(message.clone()),
                _ => None,
            },
            cancelled: self.phase == Phase::Cancelled,
            scope: self.scope.clone(),
            scope_text: self.scope_text(),
            columns: self.entries.iter().map(|entry| (entry.name.to_string(), entry.profile.clone())).collect(),
            selected: self.selected,
            histogram: self.selected.and_then(|at| match self.charts.get(&at) {
                Some(Chart::Ready(histogram)) => Some(histogram.buckets.iter().map(|bucket| bucket.count).collect()),
                _ => None,
            }),
            chart_failed: self.selected.and_then(|at| match self.charts.get(&at) {
                Some(Chart::Failed(message)) => Some(message.clone()),
                _ => None,
            }),
            notice: self.notice.clone(),
            only: self.only.clone(),
        }
    }

    /// What a capture shows without a server: the columns, the scope and the selected one with its histogram.
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn seed(&mut self, columns: Vec<(String, String, Option<ColumnProfile>)>, scope: Scope, selected: usize, histogram: Option<Histogram>, reading: bool, cx: &mut Context<Self>) {
        self.entries = columns.into_iter().map(|(name, data_type, profile)| Entry { name: name.into(), data_type: data_type.into(), profile }).collect();
        self.scope = Some(scope);
        self.selected = Some(selected);
        self.charts.clear();
        if let Some(histogram) = histogram {
            self.charts.insert(selected, Chart::Ready(histogram));
        }
        self.phase = if reading { Phase::Reading } else { Phase::Done };
        cx.notify();
    }
}

/// What the tests look at.
#[cfg(test)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) reading: bool,
    pub(in crate::app) failed: Option<String>,
    pub(in crate::app) cancelled: bool,
    pub(in crate::app) scope: Option<Scope>,
    pub(in crate::app) scope_text: Option<String>,
    pub(in crate::app) columns: Vec<(String, Option<ColumnProfile>)>,
    pub(in crate::app) selected: Option<usize>,
    pub(in crate::app) histogram: Option<Vec<u64>>,
    pub(in crate::app) chart_failed: Option<String>,
    pub(in crate::app) notice: Option<String>,
    pub(in crate::app) only: Option<String>,
}

impl Drop for ProfileView {
    /// Closing the tab stops the run: no statement starts, the one in flight is cancelled, the sessions are let go of.
    fn drop(&mut self) {
        let controls: Vec<_> = self.control.take().into_iter().chain(std::mem::take(&mut self.chart_controls)).collect();
        if !controls.is_empty() {
            // A driver cancel is a round trip: not on the UI thread.
            std::thread::spawn(move || controls.iter().for_each(|control| control.cancel()));
        }
    }
}

// ---- drawing ---------------------------------------------------------------------------------------------

/// Where a column of the list is, so the header and the rows line up: `None` is a flexible one.
const NAME: (Option<f32>, f32) = (None, 120.0);
const TYPE: (Option<f32>, f32) = (Some(100.0), 0.0);
const ROWS: (Option<f32>, f32) = (Some(76.0), 0.0);
const NULLS: (Option<f32>, f32) = (Some(144.0), 0.0);
const DISTINCT: (Option<f32>, f32) = (Some(84.0), 0.0);
const MIN: (Option<f32>, f32) = (None, 80.0);
const MAX: (Option<f32>, f32) = (None, 80.0);
const AVERAGE: (Option<f32>, f32) = (Some(92.0), 0.0);
const MEDIAN: (Option<f32>, f32) = (Some(92.0), 0.0);
const TOP: (Option<f32>, f32) = (Some(168.0), 0.0);

fn cell(spec: (Option<f32>, f32)) -> gpui::Div {
    let cell = div().h_full().px(px(6.0)).flex().items_center().min_w_0().overflow_hidden();
    match spec {
        (Some(width), _) => cell.w(px(width)).flex_shrink_0(),
        (None, least) => cell.flex_1().min_w(px(least)),
    }
}

fn right(cell: gpui::Div) -> gpui::Div {
    cell.justify_end()
}

fn muted(text: impl Into<SharedString>) -> gpui::Div {
    div().min_w_0().truncate().text_color(theme::text_muted()).child(text.into())
}

impl ProfileView {
    fn render_header(&self) -> gpui::Div {
        let head = |spec: (Option<f32>, f32), label: std::borrow::Cow<'static, str>, align_right: bool| {
            let cell = cell(spec);
            let cell = if align_right { right(cell) } else { cell };
            cell.child(div().truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(label.into_owned()))
        };
        div()
            .flex_shrink_0()
            .w_full()
            .h(px(HEADER_HEIGHT))
            .px(px(6.0))
            .flex()
            .items_center()
            .bg(theme::grid_header())
            .border_b_1()
            .border_color(theme::border())
            .debug_selector(|| "profile-header".into())
            .child(head(NAME, t!("profile.header_column"), false))
            .child(head(TYPE, t!("profile.header_type"), false))
            .child(head(ROWS, t!("profile.header_rows"), true))
            .child(head(NULLS, t!("profile.header_null"), true))
            .child(head(DISTINCT, t!("profile.header_distinct"), true))
            .child(head(MIN, t!("profile.header_min"), false))
            .child(head(MAX, t!("profile.header_max"), false))
            .child(head(AVERAGE, t!("profile.header_average"), true))
            .child(head(MEDIAN, t!("profile.header_median"), true))
            .child(head(TOP, t!("profile.header_top"), false))
    }

    fn render_row(&mut self, at: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let entry = &self.entries[at];
        let selected = self.selected == Some(at);
        let pending = || muted("…");
        let profile = entry.profile.as_ref();
        let value = |text: Option<&str>| match text {
            Some(text) => div().min_w_0().truncate().child(clip(text)),
            None => muted("–"),
        };
        let numbers = |text: Option<String>| match text {
            Some(text) => div().min_w_0().truncate().child(text),
            None => muted("–"),
        };
        let nulls = match profile {
            Some(profile) => {
                let share = profile.null_percent();
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().truncate().text_color(if profile.nulls() > 0 { theme::text() } else { theme::text_muted() }).child(format!("{} · {share:.1}%", grouped(profile.nulls()))))
                    .child(div().flex_shrink_0().w(px(28.0)).h(px(4.0)).rounded(px(2.0)).bg(theme::divider()).child(div().h_full().w(px(28.0 * (share / 100.0) as f32)).rounded(px(2.0)).bg(theme::warning())))
                    .into_any_element()
            }
            None => pending().into_any_element(),
        };
        let top = match profile.filter(|profile| !profile.top.is_empty()) {
            Some(profile) => {
                let most = profile.top[0].1.max(1) as f32;
                let share = 100.0 * profile.top[0].1 as f64 / profile.non_null.max(1) as f64;
                let bars = profile.top.iter().map(|(_, count)| div().w(px(4.0)).h(px((3.0 + 13.0 * *count as f32 / most).max(2.0))).rounded_t(px(1.0)).bg(theme::accent()));
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .overflow_hidden()
                    .child(div().flex_shrink_0().h(px(16.0)).flex().items_end().gap(px(1.0)).children(bars))
                    .child(div().min_w_0().truncate().text_color(theme::text_muted()).child(format!("{} · {share:.0}%", clip(&profile.top[0].0))))
                    .into_any_element()
            }
            None if profile.is_some() => muted("–").into_any_element(),
            None => pending().into_any_element(),
        };
        let error = profile.and_then(|profile| profile.error.clone());
        let min = match (&error, profile) {
            (Some(error), Some(profile)) if profile.rows == 0 => div().truncate().text_color(theme::danger()).child(clip(error)),
            (_, Some(profile)) => value(profile.min.as_deref()),
            _ => pending(),
        };
        div()
            .id(("profile-row", at))
            .debug_selector(move || format!("profile-row-{at}"))
            .w_full()
            .h(px(ROW_HEIGHT))
            .px(px(6.0))
            .flex()
            .items_center()
            .text_size(px(12.0))
            .when(selected, |row| row.bg(theme::selected()))
            .hover(|style| style.bg(theme::hover()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.select(at, cx);
                }),
            )
            .child(cell(NAME).child(div().truncate().font_weight(gpui::FontWeight::MEDIUM).child(entry.name.clone())))
            .child(cell(TYPE).child(muted(entry.data_type.clone())))
            .child(right(cell(ROWS)).child(match profile {
                Some(profile) => div().child(grouped(profile.rows)),
                None => pending(),
            }))
            .child(right(cell(NULLS)).child(nulls))
            .child(right(cell(DISTINCT)).child(match profile.and_then(|profile| profile.distinct.map(|count| (count, profile.approximate))) {
                Some((count, approximate)) => div().child(format!("{}{}", if approximate { "~" } else { "" }, grouped(count))),
                None if profile.is_some() => muted("–"),
                None => pending(),
            }))
            .child(cell(MIN).child(min))
            .child(cell(MAX).child(match profile {
                Some(profile) => value(profile.max.as_deref()),
                None => pending(),
            }))
            .child(right(cell(AVERAGE)).child(match profile {
                Some(profile) => numbers(profile.avg.clone()),
                None => pending(),
            }))
            .child(right(cell(MEDIAN)).child(match profile {
                Some(profile) => value(profile.median.as_deref()),
                None => pending(),
            }))
            .child(cell(TOP).child(top))
            .into_any_element()
    }

    /// One line of the selected column's numbers.
    fn stat(key: &'static str, label: impl Into<SharedString>, text: String) -> gpui::Div {
        div()
            .debug_selector(move || format!("profile-stat-{key}"))
            .flex()
            .gap(px(8.0))
            .child(div().flex_shrink_0().w(px(92.0)).text_color(theme::text_muted()).child(label.into()))
            .child(div().min_w_0().truncate().child(text))
    }

    fn render_stats(&self, profile: &ColumnProfile) -> gpui::Div {
        let mut stats = div().flex().flex_col().gap(px(3.0)).w(px(250.0)).flex_shrink_0();
        stats = stats
            .child(Self::stat("type", t!("profile.header_type"), profile.data_type.clone()))
            .child(Self::stat("rows", t!("profile.header_rows"), grouped(profile.rows)))
            .child(Self::stat("nulls", t!("profile.header_null"), format!("{} ({:.1}%)", grouped(profile.nulls()), profile.null_percent())));
        if let Some(distinct) = profile.distinct {
            let text = if profile.approximate { format!("~{} ({})", grouped(distinct), t!("profile.stat_approximate")) } else { grouped(distinct) };
            stats = stats.child(Self::stat("distinct", t!("profile.header_distinct"), text));
        }
        for (key, label, text) in [
            ("min", t!("profile.header_min"), profile.min.as_deref()),
            ("max", t!("profile.header_max"), profile.max.as_deref()),
            ("average", t!("profile.header_average"), profile.avg.as_deref()),
            ("median", t!("profile.header_median"), profile.median.as_deref()),
        ] {
            if let Some(text) = text {
                stats = stats.child(Self::stat(key, label, clip(text)));
            }
        }
        if let Some(length) = profile.length_text() {
            stats = stats.child(Self::stat("length", t!("profile.stat_length"), length));
        }
        stats
    }

    fn render_top(profile: &ColumnProfile) -> gpui::Div {
        let most = profile.top.first().map_or(1, |(_, count)| (*count).max(1)) as f32;
        let card = div().flex().flex_col().gap(px(2.0)).flex_1().min_w(px(220.0)).max_w(px(520.0)).debug_selector(|| "profile-top".into());
        let card = card.child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("profile.top_title").into_owned()));
        if profile.top.is_empty() {
            return card.child(muted(t!("profile.no_values").into_owned()));
        }
        card.children(profile.top.iter().enumerate().map(|(at, (value, count))| {
            let share = 100.0 * *count as f64 / profile.non_null.max(1) as f64;
            let shown = if value.is_empty() { t!("profile.empty_value").into_owned() } else { clip(value) };
            div()
                .debug_selector(move || format!("profile-top-{at}"))
                .relative()
                .h(px(20.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(4.0))
                .child(div().absolute().left_0().top_0().h_full().w(gpui::relative(*count as f32 / most)).rounded(px(2.0)).bg(theme::accent_soft()))
                .child(div().relative().flex_1().min_w_0().truncate().child(shown))
                .child(div().relative().flex_shrink_0().text_color(theme::text_muted()).child(format!("{} · {share:.1}%", grouped(*count))))
        }))
    }

    fn render_chart(&self, at: usize, profile: &ColumnProfile) -> Option<gpui::Div> {
        if !profile.has_histogram() {
            return None;
        }
        let card = div().flex().flex_col().gap(px(2.0)).flex_1().min_w(px(240.0)).pr(px(20.0)).debug_selector(|| "profile-histogram".into());
        let card = card.child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("profile.distribution_title").into_owned()));
        Some(match self.charts.get(&at) {
            Some(Chart::Ready(histogram)) => {
                let bars = histogram.buckets.iter().map(|bucket| (SharedString::from(bucket.axis.clone()), SharedString::from(bucket.label.clone()), bucket.count as f64)).collect::<Vec<_>>();
                let labels = bars.len().min(if profile.kind == Kind::Date { 4 } else { 6 });
                card.child(div().flex_1().min_h(px(120.0)).child(super::super::results::chart::plain_bars(("profile-bars", self.tab_id), bars, theme::accent().into(), t!("profile.bar_name").into_owned().into(), labels)))
            }
            Some(Chart::Failed(message)) => card.child(div().text_color(theme::danger()).text_size(px(11.5)).child(clip(message))),
            _ => card.child(muted(t!("profile.reading").into_owned())),
        })
    }

    fn render_detail(&self) -> gpui::Div {
        let detail = div().debug_selector(|| "profile-detail".into()).flex_shrink_0().h(px(DETAIL_HEIGHT)).w_full().px(px(12.0)).py(px(8.0)).border_t_1().border_color(theme::border()).bg(theme::surface()).overflow_hidden();
        let Some(at) = self.selected else { return detail.child(muted(t!("profile.select_column").into_owned())) };
        let Some(entry) = self.entries.get(at) else { return detail };
        let Some(profile) = entry.profile.as_ref() else { return detail.child(muted(t!("profile.reading").into_owned())) };
        let title = div().flex().items_center().gap(px(8.0)).child(div().font_weight(gpui::FontWeight::SEMIBOLD).text_size(px(13.0)).child(entry.name.clone())).child(muted(entry.data_type.clone()));
        let error = profile.error.clone().map(|error| div().debug_selector(|| "profile-error".into()).text_size(px(11.5)).text_color(theme::danger()).child(clip(&error)));
        let mut body = div().flex().gap(px(24.0)).flex_1().min_h_0().child(self.render_stats(profile));
        if profile.kind != Kind::Opaque {
            body = body.child(Self::render_top(profile));
        }
        if let Some(chart) = self.render_chart(at, profile) {
            body = body.child(chart);
        } else if !matches!(profile.kind, Kind::Opaque) {
            body = body.child(div().w(px(220.0)).flex_shrink_0().text_size(px(11.5)).text_color(theme::text_faint()).child(t!("profile.no_histogram").into_owned()));
        }
        detail.flex().flex_col().gap(px(6.0)).child(title).children(error).child(body)
    }
}

impl Render for ProfileView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let reading = self.reading();
        let done = self.entries.iter().filter(|entry| entry.profile.is_some()).count();
        let total = self.entries.len();
        let progress = match &self.phase {
            Phase::Reading => Some(t!("profile.progress", done = done, total = total).into_owned()),
            Phase::Done => Some(t!("profile.finished", total = total).into_owned()),
            Phase::Cancelled => Some(t!("profile.cancelled", done = done, total = total).into_owned()),
            _ => None,
        };
        let scope = self.scope_text().or_else(|| reading.then(|| t!("profile.scope_reading").into_owned()));
        let sampled = self.scope.as_ref().is_some_and(|scope| scope.sample.is_some());
        let idle = !reading;
        let toolbar = div()
            .flex_shrink_0()
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(10.0))
            .gap_y(px(6.0))
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .child(Icon::empty().path("icons/chart-column-big.svg").size(px(16.0)).text_color(theme::accent()))
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).text_size(px(13.0)).child(self.target.table.clone()))
            .children(scope.map(|text| div().debug_selector(|| "profile-scope".into()).text_size(px(11.5)).text_color(if sampled { theme::warning() } else { theme::text_muted() }).child(text)))
            .child(div().flex_1())
            .children(progress.map(|text| div().debug_selector(|| "profile-progress".into()).text_size(px(11.5)).text_color(theme::text_muted()).child(text)))
            .children(reading.then(|| Button::new(("profile-cancel", tab_id)).debug_selector(|| "profile-cancel".into()).label(t!("profile.cancel").into_owned()).compact().on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))))
            .children((idle && sampled).then(|| {
                Button::new(("profile-all-rows", tab_id)).debug_selector(|| "profile-all-rows".into()).label(t!("profile.profile_all_rows").into_owned()).compact().primary().on_click(cx.listener(|this, _, _, cx| this.start(true, cx)))
            }))
            .children((idle && self.only.is_some()).then(|| {
                Button::new(("profile-all-columns", tab_id)).debug_selector(|| "profile-all-columns".into()).label(t!("profile.profile_all_columns").into_owned()).compact().on_click(cx.listener(|this, _, _, cx| {
                    this.only = None;
                    this.start(this.all_rows, cx);
                }))
            }))
            .child(Button::new(("profile-refresh", tab_id)).debug_selector(|| "profile-refresh".into()).label(t!("profile.refresh").into_owned()).compact().ghost().disabled(reading).on_click(cx.listener(|this, _, _, cx| this.start(this.all_rows, cx))))
            .child(Button::new(("profile-copy-md", tab_id)).debug_selector(|| "profile-copy-markdown".into()).label(t!("profile.copy_markdown").into_owned()).compact().ghost().disabled(done == 0).on_click(cx.listener(|this, _, _, cx| this.copy_markdown(cx))))
            .child(Button::new(("profile-copy-csv", tab_id)).debug_selector(|| "profile-copy-csv".into()).label(t!("profile.copy_csv").into_owned()).compact().ghost().disabled(done == 0).on_click(cx.listener(|this, _, _, cx| this.copy_csv(cx))));
        let body: gpui::AnyElement = if let Phase::Failed(message) = &self.phase {
            div().debug_selector(|| "profile-failed".into()).size_full().flex().items_center().justify_center().px(px(24.0)).text_size(px(12.0)).text_color(theme::danger()).child(t!("profile.failed", error = message.clone()).into_owned()).into_any_element()
        } else if self.entries.is_empty() {
            div().debug_selector(|| "profile-empty".into()).size_full().flex().items_center().justify_center().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("profile.reading").into_owned()).into_any_element()
        } else {
            let count = self.entries.len();
            div()
                .size_full()
                .relative()
                .child(uniform_list("profile-columns", count, cx.processor(|this, range: Range<usize>, _, cx| range.map(|at| this.render_row(at, cx)).collect::<Vec<_>>())).track_scroll(&self.list_scroll).size_full())
                .child(Scrollbar::vertical(&self.list_scroll))
                .into_any_element()
        };
        let notice = self.notice.clone().map(|text| div().flex_shrink_0().px(px(12.0)).py(px(3.0)).text_size(px(11.5)).text_color(theme::text_muted()).debug_selector(|| "profile-notice".into()).child(text));
        div()
            .id(("profile-view", tab_id))
            .debug_selector(|| "profile-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(toolbar)
            .child(self.render_header())
            .child(
                div()
                    .id("profile-results")
                    .key_context("Profile")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        match event.keystroke.key.as_str() {
                            "down" => this.move_selection(1, cx),
                            "up" => this.move_selection(-1, cx),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }))
                    .flex_1()
                    .min_h_0()
                    .child(body),
            )
            .children(notice)
            .children((!self.entries.is_empty()).then(|| self.render_detail()))
    }
}
