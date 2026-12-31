//! "Row Changes…" on a table of MySQL or MariaDB: the rows changed lately, read back from the server's binary log (the driver's
//! `query.row_changes`), and the statements that undo the ones the user ticks.
//!
//! Nothing here writes: "Open Undo Script" puts the statements in a new SQL tab, the newest change first, where the user reads and runs
//! them under the connection's own rules. The log is read on a session of its own, off the UI thread; closing the dialog cancels the read.
//!
//! N/A elsewhere: no other server hands a client its old rows without something set up before the change (a replication slot, change
//! data capture, a flashback area, pre-images of a change stream). The grid's Undo Last Save works on all of them.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use arrow_array::cast::AsArray;
use arrow_array::types::Int64Type;
use arrow_array::{Array, RecordBatch};
use engine_driver_api::Capability;
use gpui::{uniform_list, Entity, SharedString, Subscription, Task, UniformListScrollHandle, WeakEntity};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::IndexPath;
use serde_json::{Map, Value as Json};

use super::accounts::{CancelOperation, DriverCatalog};
use super::object_actions::ObjectKind;
use super::user_dashboard::run::cancel_off_thread;
use super::*;

const ROW_HEIGHT: f32 = 26.0;
/// The most changes read; the newest are kept.
const LIMIT: u64 = 2_000;
/// How far back the log is read, in seconds (`None`: all of it). The first is what the dialog opens with.
const SPANS: [Option<u64>; 5] = [Some(3_600), Some(900), Some(86_400), Some(7 * 86_400), None];
/// The longest value a row of the list shows.
const MAX_VALUE: usize = 60;
/// The first driver version that reads row changes.
const DRIVER_VERSION: &str = "0.1.8";

fn span_text(span: Option<u64>) -> String {
    match span {
        Some(900) => t!("row_changes.last_15_minutes"),
        Some(3_600) => t!("row_changes.last_hour"),
        Some(86_400) => t!("row_changes.last_24_hours"),
        Some(_) => t!("row_changes.last_7_days"),
        None => t!("row_changes.whole_log"),
    }
    .into_owned()
}

/// One change as the driver read it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::app) struct RowChange {
    pub(in crate::app) time: i64,
    /// `insert`, `update`, `delete`, `truncate`, `ddl` or `statement`.
    pub(in crate::app) kind: String,
    pub(in crate::app) transaction: String,
    pub(in crate::app) before: Map<String, Json>,
    pub(in crate::app) after: Map<String, Json>,
    pub(in crate::app) changed: Vec<String>,
    pub(in crate::app) statement: Option<String>,
    pub(in crate::app) undo: Option<String>,
    pub(in crate::app) blocked: Option<String>,
}

/// What a read answered: the changes, the newest first, and whether older ones were left out.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::app) struct Answer {
    pub(in crate::app) changes: Vec<RowChange>,
    pub(in crate::app) truncated: bool,
}

/// The driver's page as changes, the newest first.
fn changes_of(batch: &RecordBatch) -> Vec<RowChange> {
    let text = |name: &str, row: usize| {
        let column = batch.column_by_name(name)?.as_string_opt::<i32>()?;
        (!column.is_null(row)).then(|| column.value(row).to_owned())
    };
    let object = |name: &str, row: usize| text(name, row).and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    let times = batch.column_by_name("time").and_then(|column| column.as_primitive_opt::<Int64Type>());
    (0..batch.num_rows())
        .rev()
        .map(|row| RowChange {
            time: times.map_or(0, |times| times.value(row)),
            kind: text("kind", row).unwrap_or_default(),
            transaction: text("transaction", row).unwrap_or_default(),
            before: object("before", row),
            after: object("after", row),
            changed: text("changed", row).and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default(),
            statement: text("statement", row),
            undo: text("undo", row),
            blocked: text("blocked", row),
        })
        .collect()
}

fn value_text(value: Option<&Json>) -> String {
    let text = match value {
        None => return "?".to_owned(),
        Some(Json::Null) => return "NULL".to_owned(),
        Some(Json::String(text)) => text.replace(['\n', '\r', '\t'], " "),
        Some(value) => value.to_string(),
    };
    match text.char_indices().nth(MAX_VALUE) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

impl RowChange {
    /// "id 5 · name: a → b": the first column (the driver puts the primary key first), and what the change did.
    fn summary(&self) -> String {
        let row = if self.kind == "update" || self.kind == "delete" { &self.before } else { &self.after };
        match self.kind.as_str() {
            "update" => {
                let first = row.iter().next().filter(|(name, _)| !self.changed.contains(name)).map(|(name, value)| format!("{name} {}", value_text(Some(value))));
                let changed = self.changed.iter().map(|name| format!("{name}: {} → {}", value_text(self.before.get(name)), value_text(self.after.get(name))));
                first.into_iter().chain(changed).collect::<Vec<_>>().join(" · ")
            }
            "insert" | "delete" => row.iter().map(|(name, value)| format!("{name} {}", value_text(Some(value)))).collect::<Vec<_>>().join(" · "),
            _ => value_text(self.statement.clone().map(Json::String).as_ref()),
        }
    }
}

fn kind_text(kind: &str) -> String {
    match kind {
        "insert" => t!("row_changes.kind_insert"),
        "update" => t!("row_changes.kind_update"),
        "delete" => t!("row_changes.kind_delete"),
        "truncate" => t!("row_changes.kind_truncate"),
        "ddl" => t!("row_changes.kind_ddl"),
        _ => t!("row_changes.kind_statement"),
    }
    .into_owned()
}

fn kind_colour(kind: &str) -> gpui::Rgba {
    match kind {
        "insert" => theme::success(),
        "update" => theme::warning(),
        "delete" | "truncate" => theme::danger(),
        _ => theme::text_muted(),
    }
}

fn blocked_text(reason: &str) -> String {
    match reason {
        "altered" => t!("row_changes.blocked_altered"),
        "statement" => t!("row_changes.blocked_statement"),
        "image" => t!("row_changes.blocked_image"),
        "key" => t!("row_changes.blocked_key"),
        "removed" => t!("row_changes.blocked_removed"),
        "compressed" => t!("row_changes.blocked_compressed"),
        "ddl" => t!("row_changes.blocked_ddl"),
        _ => t!("row_changes.blocked_type"),
    }
    .into_owned()
}

fn local_time(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0).map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

/// The statements that undo the changes at `ticked` (in the order of `changes`: the newest first) as one transaction.
fn undo_script(changes: &[RowChange], ticked: &BTreeSet<usize>, table: &str) -> String {
    let undos: Vec<(&RowChange, &str)> = ticked.iter().filter_map(|at| changes.get(*at)).filter_map(|change| Some((change, change.undo.as_deref()?))).collect();
    let mut out = format!("-- {}\n-- {}\nSTART TRANSACTION;\n", t!("row_changes.script_title", n = undos.len(), table = table.replace(['\n', '\r'], " ")), t!("row_changes.script_note"));
    for (change, undo) in undos {
        out.push_str(&format!("-- {} {}\n{undo};\n", local_time(change.time), kind_text(&change.kind)));
    }
    out.push_str("COMMIT;\n");
    out
}

/// The table a dialog was opened on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Origin {
    connection: String,
    database: String,
    schema: String,
    table: String,
}

#[cfg(test)]
pub(in crate::app) type Injected = Arc<dyn Fn(Option<u64>) -> Result<Answer, String> + Send + Sync>;

/// How a read opens its session.
enum Source {
    Driver(Box<super::structure_edit::apply::SessionSpec>),
    #[cfg(test)]
    Injected(Injected),
}

/// Reads the log (blocking: off the UI thread).
fn read(source: Source, origin: &Origin, span: Option<u64>, cancel: &Arc<Mutex<Option<CancelOperation>>>) -> Result<Answer, String> {
    match source {
        Source::Driver(spec) => {
            let mut session = DriverCatalog::open(*spec).map_err(|error| error.to_string())?;
            let mut payload = serde_json::json!({ "table": origin.table });
            if let Some(span) = span {
                payload["last"] = span.into();
            }
            let register = |operation: CancelOperation| *cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation);
            let read = session.query_batch("sql_row_changes", Some(origin.database.clone()), None, LIMIT, payload, Some(&register));
            cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
            let read = read.map_err(|error| crate::sessions::redact_secrets(&error.to_string()))?;
            Ok(Answer { changes: changes_of(&read.batch), truncated: read.truncated })
        }
        #[cfg(test)]
        Source::Injected(answer) => answer(span),
    }
}

enum Phase {
    Loading,
    Ready(Arc<Answer>),
    Failed(String),
}

pub(in crate::app) struct RowChangesDialog {
    root: WeakEntity<AppRoot>,
    origin: Origin,
    span: Option<u64>,
    span_select: Entity<SelectState<Vec<SharedString>>>,
    phase: Phase,
    /// The changes to undo, by their place in the answer.
    ticked: BTreeSet<usize>,
    /// The one shown below the list.
    selected: Option<usize>,
    /// Where a Shift-click ticks from.
    anchor: Option<usize>,
    scroll: UniformListScrollHandle,
    cancel: Arc<Mutex<Option<CancelOperation>>>,
    /// The read in flight.
    task: Option<Task<()>>,
    _subscription: Subscription,
}

impl RowChangesDialog {
    fn new(root: WeakEntity<AppRoot>, origin: Origin, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let labels: Vec<SharedString> = SPANS.iter().map(|span| span_text(*span).into()).collect();
        let span_select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(0)), window, cx));
        let subscription = cx.subscribe(&span_select, |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
            if let SelectEvent::Confirm(Some(label)) = event {
                if let Some(span) = SPANS.iter().find(|span| span_text(**span) == label.as_ref()) {
                    this.span = *span;
                    this.refresh(cx);
                }
            }
        });
        Self {
            root,
            origin,
            span: SPANS[0],
            span_select,
            phase: Phase::Loading,
            ticked: BTreeSet::new(),
            selected: None,
            anchor: None,
            scroll: UniformListScrollHandle::new(),
            cancel: Arc::default(),
            task: None,
            _subscription: subscription,
        }
    }

    /// Reads the log again (the source is asked of the app).
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let source = self.root.read_with(cx, |root, _| root.row_changes_source(&self.origin.connection)).unwrap_or_else(|error| Err(error.to_string()));
        self.start(source, cx);
    }

    fn start(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) {
        cancel_off_thread(&self.cancel);
        // A read given up on cancels itself, not the one that follows.
        self.cancel = Arc::default();
        self.ticked.clear();
        self.selected = None;
        self.anchor = None;
        self.phase = Phase::Loading;
        cx.notify();
        let source = match source {
            Ok(source) => source,
            Err(error) => {
                self.phase = Phase::Failed(error);
                return;
            }
        };
        let (origin, span, cancel) = (self.origin.clone(), self.span, Arc::clone(&self.cancel));
        self.task = Some(cx.spawn(async move |this, cx| {
            let read = cx.background_executor().spawn(async move { smol::unblock(move || read(source, &origin, span, &cancel)).await }).await;
            let _ = this.update(cx, |this, cx| {
                this.phase = match read {
                    Ok(answer) => Phase::Ready(Arc::new(answer)),
                    Err(error) => Phase::Failed(error),
                };
                cx.notify();
            });
        }));
    }

    fn answer(&self) -> Option<&Arc<Answer>> {
        match &self.phase {
            Phase::Ready(answer) => Some(answer),
            _ => None,
        }
    }

    /// Ticks or unticks the change at `at`; with Shift, every one from the last ticked.
    fn tick(&mut self, at: usize, on: bool, shift: bool, cx: &mut Context<Self>) {
        let Some(answer) = self.answer().cloned() else { return };
        let from = self.anchor.filter(|_| shift).unwrap_or(at);
        for at in from.min(at)..=from.max(at) {
            if !on {
                self.ticked.remove(&at);
            } else if answer.changes.get(at).is_some_and(|change| change.undo.is_some()) {
                self.ticked.insert(at);
            }
        }
        self.anchor = Some(at);
        cx.notify();
    }

    /// Ticks what the transaction of the change shown did to the table.
    fn tick_transaction(&mut self, cx: &mut Context<Self>) {
        let (Some(answer), Some(selected)) = (self.answer().cloned(), self.selected) else { return };
        let Some(transaction) = answer.changes.get(selected).map(|change| change.transaction.clone()) else { return };
        self.ticked.extend(answer.changes.iter().enumerate().filter(|(_, change)| change.transaction == transaction && change.undo.is_some()).map(|(at, _)| at));
        cx.notify();
    }

    fn open_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(answer) = self.answer().cloned().filter(|_| !self.ticked.is_empty()) else { return };
        let script = undo_script(&answer.changes, &self.ticked, &format!("{}.{}", self.origin.database, self.origin.table));
        let origin = self.origin.clone();
        window.close_dialog(cx);
        let _ = self.root.update(cx, |root, cx| {
            let id = NavigatorNodeId::Object { connection: origin.connection, database: origin.database, schema: origin.schema, object: origin.table };
            if root.open_new_query_for_node(&id, cx) {
                if let Some(tab) = root.workspace.active_tab_mut() {
                    tab.sql = script;
                }
                cx.notify();
            }
        });
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self) -> Snapshot {
        Snapshot {
            loading: matches!(self.phase, Phase::Loading),
            error: match &self.phase {
                Phase::Failed(error) => Some(error.clone()),
                _ => None,
            },
            rows: self.answer().map(|answer| answer.changes.iter().map(RowChange::summary).collect()).unwrap_or_default(),
            ticked: self.ticked.iter().copied().collect(),
            span: self.span,
        }
    }

    /// Ticks and picks changes without a mouse (captures).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn show_state(&mut self, ticked: &[usize], selected: usize, cx: &mut Context<Self>) {
        self.ticked = ticked.iter().copied().collect();
        self.selected = Some(selected);
        cx.notify();
    }

    fn row(&self, at: usize, change: &RowChange, cx: &mut Context<Self>) -> gpui::AnyElement {
        let (can, ticked, selected) = (change.undo.is_some(), self.ticked.contains(&at), self.selected == Some(at));
        div()
            .id(("row-change", at))
            .debug_selector(move || format!("row-change-{at}"))
            .h(px(ROW_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(8.0))
            .text_size(px(12.0))
            .when(selected, |this| this.bg(theme::selected()))
            .when(!selected, |this| this.hover(|style| style.bg(theme::hover())))
            .on_click(cx.listener(move |this: &mut Self, _, _, cx| {
                this.selected = Some(at);
                cx.notify();
            }))
            .child(
                div().debug_selector(move || format!("row-change-tick-{at}")).flex_shrink_0().child(
                    Checkbox::new(("row-change-box", at)).checked(ticked).disabled(!can).on_click(cx.listener(move |this: &mut Self, on: &bool, window, cx| {
                        cx.stop_propagation();
                        this.tick(at, *on, window.modifiers().shift, cx);
                    })),
                ),
            )
            .child(div().w(px(132.0)).flex_shrink_0().text_color(theme::text_muted()).child(local_time(change.time)))
            .child(div().w(px(72.0)).flex_shrink_0().text_color(kind_colour(&change.kind)).child(kind_text(&change.kind)))
            .child(div().flex_1().min_w_0().truncate().when(!can, |this| this.text_color(theme::text_faint())).child(change.summary()))
            .into_any_element()
    }

    /// The change shown below the list: what undoes it, or why nothing does.
    fn detail(&self, answer: &Answer, cx: &mut Context<Self>) -> gpui::AnyElement {
        let muted = |text: String| div().text_size(px(11.5)).text_color(theme::text_muted()).child(text);
        let frame = div().debug_selector(|| "row-changes-detail".into()).h(px(168.0)).flex().flex_col().gap(px(6.0));
        let Some((at, change)) = self.selected.and_then(|at| Some((at, answer.changes.get(at)?))) else {
            return frame.child(muted(t!("row_changes.pick_one").into_owned())).into_any_element();
        };
        let same = answer.changes.iter().filter(|other| other.transaction == change.transaction && other.undo.is_some()).count();
        let title = match (&change.undo, &change.blocked) {
            (None, reason) => blocked_text(reason.as_deref().unwrap_or_default()),
            _ => t!("row_changes.undone_by").into_owned(),
        };
        let (prefix, code) = match &change.undo {
            Some(undo) => ("row-change-undo", Some(undo.clone())),
            None => ("row-change-statement", change.statement.clone()),
        };
        frame
            .child(
                div()
                    .h(px(22.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().debug_selector(|| "row-changes-detail-title".into()).flex_1().min_w_0().child(muted(title)))
                    .when(same > 1, |this| {
                        this.child(
                            Button::new("row-changes-transaction")
                                .debug_selector(|| "row-changes-transaction".into())
                                .label(t!("row_changes.tick_transaction", n = same))
                                .compact()
                                .small()
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| this.tick_transaction(cx))),
                        )
                    }),
            )
            .children(code.map(|code| {
                div().flex_1().min_h_0().mx(px(-8.0)).flex().flex_col().child(super::results::query_preview_body(prefix, at as u64, "sql", Some(code), String::new(), t!("grid.copy_query").into()))
            }))
            .into_any_element()
    }
}

/// What a test reads of the dialog.
#[cfg(test)]
#[derive(Debug)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) loading: bool,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) rows: Vec<String>,
    pub(in crate::app) ticked: Vec<usize>,
    pub(in crate::app) span: Option<u64>,
}

impl Drop for RowChangesDialog {
    fn drop(&mut self) {
        cancel_off_thread(&self.cancel);
    }
}

impl Render for RowChangesDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let message = |selector: &'static str, colour: gpui::Rgba, text: String| div().debug_selector(move || selector.into()).p(px(12.0)).text_size(px(12.0)).text_color(colour).child(text).into_any_element();
        let answer = self.answer().cloned();
        let body = match &self.phase {
            Phase::Loading => message("row-changes-loading", theme::text_muted(), t!("row_changes.loading").into_owned()),
            Phase::Failed(error) => message("row-changes-error", theme::danger(), error.clone()),
            Phase::Ready(answer) if answer.changes.is_empty() => message("row-changes-empty", theme::text_muted(), t!("row_changes.empty").into_owned()),
            Phase::Ready(answer) => {
                let rows = Arc::clone(answer);
                uniform_list("row-changes-list", rows.changes.len(), cx.processor(move |this, range: std::ops::Range<usize>, _, cx| range.map(|at| this.row(at, &rows.changes[at], cx)).collect::<Vec<_>>()))
                    .track_scroll(&self.scroll)
                    .h_full()
                    .into_any_element()
            }
        };
        let count = match &answer {
            Some(answer) if answer.truncated => t!("row_changes.newest", n = answer.changes.len()).into_owned(),
            Some(answer) => t!("row_changes.count", n = answer.changes.len()).into_owned(),
            None => String::new(),
        };
        let undoable = answer.as_ref().map_or(0, |answer| answer.changes.iter().filter(|change| change.undo.is_some()).count());
        let toolbar = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(
                div().debug_selector(|| "row-changes-tick-all".into()).pl(px(9.0)).child(
                    Checkbox::new("row-changes-all").label(ts!("row_changes.tick_all")).disabled(undoable == 0).checked(undoable > 0 && self.ticked.len() == undoable).on_click(cx.listener(|this: &mut Self, on: &bool, _, cx| {
                        let all = this.answer().map(|answer| answer.changes.iter().enumerate().filter(|(_, change)| change.undo.is_some()).map(|(at, _)| at).collect()).unwrap_or_default();
                        this.ticked = if *on { all } else { BTreeSet::new() };
                        cx.notify();
                    })),
                ),
            )
            .child(div().debug_selector(|| "row-changes-count".into()).flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(count))
            .child(div().debug_selector(|| "row-changes-span".into()).w(px(160.0)).child(Select::new(&self.span_select).small().w_full()))
            .child(
                Button::new("row-changes-refresh")
                    .debug_selector(|| "row-changes-refresh".into())
                    .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                    .tooltip(t!("process_list.refresh"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );
        let detail = answer.filter(|answer| !answer.changes.is_empty()).map(|answer| self.detail(&answer, cx));
        let ticked = self.ticked.len();
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w_full()
            .child(toolbar)
            .child(div().debug_selector(|| "row-changes-body".into()).h(px(300.0)).w_full().relative().border_1().border_color(theme::border()).rounded(px(4.0)).child(body).vertical_scrollbar(&self.scroll))
            .children(detail)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(div().flex_1().min_w_0().text_size(px(11.0)).text_color(theme::text_faint()).child(t!("row_changes.note")))
                    .child(Button::new("row-changes-close").debug_selector(|| "row-changes-close".into()).label(t!("common.close")).compact().ghost().on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("row-changes-script")
                            .debug_selector(|| "row-changes-script".into())
                            .label(if ticked == 0 { t!("row_changes.open_script").into_owned() } else { t!("row_changes.open_script_n", n = ticked).into_owned() })
                            .primary()
                            .compact()
                            .disabled(ticked == 0)
                            .on_click(cx.listener(|this, _, window, cx| this.open_script(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
thread_local! {
    static LAST_DIALOG: std::cell::RefCell<Option<WeakEntity<RowChangesDialog>>> = const { std::cell::RefCell::new(None) };
}

/// The dialog opened last (tests read it and drive it).
#[cfg(test)]
pub(in crate::app) fn last_dialog() -> Option<Entity<RowChangesDialog>> {
    LAST_DIALOG.with(|last| last.borrow().as_ref().and_then(WeakEntity::upgrade))
}

/// Whether servers of `kind` keep a log their clients can read rows back from.
fn kind_logs_rows(kind: ConnectionKind) -> bool {
    match kind {
        ConnectionKind::Mysql | ConnectionKind::Mariadb => true,
        ConnectionKind::Postgres
        | ConnectionKind::Sqlite
        | ConnectionKind::Mongodb
        | ConnectionKind::Redis
        | ConnectionKind::Clickhouse
        | ConnectionKind::Duckdb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird
        | ConnectionKind::Trino
        | ConnectionKind::Cassandra
        | ConnectionKind::Elasticsearch
        | ConnectionKind::Kafka
        | ConnectionKind::Nats
        | ConnectionKind::Dynamodb
        | ConnectionKind::Spanner
        | ConnectionKind::Bigquery => false,
    }
}

impl AppRoot {
    /// The table of the row `id`, when its server's log can be read for it.
    pub(in crate::app) fn row_changes_origin_of(&self, id: &NavigatorNodeId) -> Option<Origin> {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else { return None };
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection))?;
        let table = ObjectKind::of(self.navigator.object_kind(id)) == Some(ObjectKind::Table);
        (table && kind_logs_rows(saved.kind)).then(|| Origin { connection: connection.clone(), database: database.clone(), schema: schema.clone(), table: object.clone() })
    }

    fn row_changes_source(&self, connection: &str) -> Result<Source, String> {
        #[cfg(test)]
        if let Some(answer) = &self.row_changes_injected {
            return Ok(Source::Injected(Arc::clone(answer)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or_else(|| t!("row_changes.not_open").into_owned())?;
        if !self.driver_runtime.sessions.contains_key(connection) {
            return Err(t!("row_changes.not_open").into_owned());
        }
        self.secondary_session_spec_needing(&saved, connection, Capability::QueryRowChanges, &t!("row_changes.needs_driver", version = DRIVER_VERSION)).map(|spec| Source::Driver(Box::new(spec)))
    }

    /// "Row Changes…" on the row `id`.
    pub(in crate::app) fn open_row_changes(&mut self, id: &NavigatorNodeId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(origin) = self.row_changes_origin_of(id) else { return };
        let title = t!("row_changes.title", name = format!("{}.{}", origin.database, origin.table)).into_owned();
        let source = self.row_changes_source(&origin.connection);
        let root = cx.weak_entity();
        let dialog = cx.new(|cx| RowChangesDialog::new(root, origin, window, cx));
        #[cfg(test)]
        LAST_DIALOG.with(|last| *last.borrow_mut() = Some(dialog.downgrade()));
        dialog.update(cx, |dialog, cx| dialog.start(source, cx));
        window.open_dialog(cx, move |shell, _, _| shell.title(title.clone()).w(px(940.0)).child(dialog.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_says_the_row_and_what_became_of_it() {
        let row = |json: Json| json.as_object().unwrap().clone();
        let update = RowChange {
            kind: "update".into(),
            before: row(serde_json::json!({"id": 5, "city": "a", "note": null})),
            after: row(serde_json::json!({"id": 5, "city": "b", "note": "x\ny"})),
            changed: vec!["city".into(), "note".into()],
            ..RowChange::default()
        };
        assert_eq!(update.summary(), "id 5 · city: a → b · note: NULL → x y");
        let deleted = RowChange { kind: "delete".into(), before: row(serde_json::json!({"id": 5, "city": "a"})), ..RowChange::default() };
        assert_eq!(deleted.summary(), "id 5 · city a");
        // A log without the old values says so.
        assert_eq!(RowChange { before: Map::new(), ..update }.summary(), "city: ? → b · note: ? → x y");
        let long = "é".repeat(MAX_VALUE + 1);
        assert_eq!(value_text(Some(&Json::String(long))).chars().count(), MAX_VALUE + 1);
    }

    #[test]
    fn a_script_undoes_the_newest_change_first_in_one_transaction() {
        let change = |undo: Option<&str>| RowChange { kind: "insert".into(), undo: undo.map(str::to_owned), ..RowChange::default() };
        let script = undo_script(&[change(Some("SECOND")), change(None), change(Some("FIRST"))], &BTreeSet::from([0, 1, 2]), "shop.items\n; DROP");
        let lines: Vec<&str> = script.lines().filter(|line| !line.starts_with("--")).collect();
        assert_eq!(lines, ["START TRANSACTION;", "SECOND;", "FIRST;", "COMMIT;"]);
    }
}
