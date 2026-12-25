//! The Query History tab: its entity, its filters, and how it looks.
//!
//! The list is a `gpui-component` `DataTable`, which builds only the rows in view; a row is cells of
//! text made when the row was loaded, with no entity, listener or timer of its own. Pages of 200 come
//! from the database (or the audit log) on the background executor; scrolling near the bottom, or the
//! Load more button, reads the next one. The only clock is the 250 ms the search box waits after a
//! key before it asks again, one task that a newer key replaces.
//!
//! The view only reads and decides; what an action does to the app (a new tab, the editor, a run)
//! is `AppRoot`'s, in `mod.rs`.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use engine_storage::history::{self, Scope, StatusFilter};
use gpui::{ClipboardItem, Entity, KeyDownEvent, SharedString, Subscription, Task, WeakEntity};
use gpui_component::button::ButtonGroup;
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;
use gpui_component::menu::PopupMenu;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use crate::ui::{menu_icon, Lucide};
use gpui_component::IndexPath;

use super::super::*;
use crate::cell_detail::{PopupDragKind, PopupState};
use crate::settings::HistoryDetailPlace;
use super::model::{
    self, KindFilter, McpCall, Names, Pager, Query, Quick, RangeError, Row, RowView, Source, PAGE,
};

/// What the user can do with a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Act {
    OpenInTab,
    Copy,
    Run,
    Analyze,
    Details,
    Delete,
}

/// A connection that has runs, with the databases they ran in.
#[derive(Debug, Clone)]
struct ScopeOption {
    /// The id as the history stores it (what the filter compares).
    id: String,
    /// How the connection reads in the filter; "<name> (deleted)" when it is not saved any more.
    name: String,
    databases: Vec<String>,
    deleted: bool,
}

/// What a read of the first page brings back.
struct Loaded {
    generation: u64,
    pager: Result<Pager, String>,
    rows: Vec<RowView>,
    options: Vec<ScopeOption>,
    /// What the rows were read with: the saved names and those the history kept for deleted connections.
    names: Names,
    mcp: Option<Arc<(Vec<McpCall>, Vec<String>)>>,
    error: Option<String>,
}

/// The columns and their widths; the Time width here is what a column gets before the font is measured
/// (see [`time_column_width`]).
const COLUMNS: [(&str, f32); 5] = [("time", 104.0), ("duration", 66.0), ("result", 100.0), ("connection", 200.0), ("statement", 640.0)];
/// The cell's padding on both sides and a little to spare, added to the measured text of a time.
const TIME_CELL_PADDING: f32 = 20.0;
/// The Statement column takes the width the other columns leave, down to this (the table scrolls
/// sideways past it).
const STATEMENT_MIN_WIDTH: f32 = 160.0;
/// The table's own vertical scrollbar, which the columns leave room for.
const TABLE_SCROLLBAR_WIDTH: f32 = 12.0;

/// The rows the table draws.
struct HistoryDelegate {
    view: WeakEntity<HistoryView>,
    root: WeakEntity<AppRoot>,
    rows: Vec<RowView>,
    empty: SharedString,
    more: bool,
    /// The result grid's font (Settings > Results), read again when it changes.
    font_size: f32,
    font_family: Option<SharedString>,
    /// The Statement column's width: what the table has beside the other columns, so its text ends in
    /// an ellipsis at the table's edge instead of running off it.
    statement_width: f32,
    /// The Time column, wide enough for the widest `MM-DD HH:MM:SS` in the font the list draws in.
    /// `None` until the font has been measured (the column then has its width in `COLUMNS`).
    time_width: Option<f32>,
}

impl TableDelegate for HistoryDelegate {
    fn columns_count(&self, _: &gpui::App) -> usize {
        COLUMNS.len()
    }

    fn rows_count(&self, _: &gpui::App) -> usize {
        self.rows.len()
    }

    fn column(&self, ix: usize, _: &gpui::App) -> Column {
        let (key, width) = COLUMNS[ix];
        let width = match ix {
            0 => self.time_width.unwrap_or(width),
            _ if ix + 1 == COLUMNS.len() => self.statement_width,
            _ => width,
        };
        let title = match ix {
            0 => t!("history.col_time"),
            1 => t!("history.col_duration"),
            2 => t!("history.col_result"),
            3 => t!("history.col_connection"),
            _ => t!("history.col_statement"),
        };
        // The last column has no boundary to drag: its right edge would show as an empty cell.
        Column::new(key, title.into_owned()).width(px(width)).movable(false).resizable(ix + 1 < COLUMNS.len())
    }

    /// The header row as the result grid draws it: its size and colour (the fill and the text colour
    /// come from the table colours `theme::apply` sets from the grid's).
    fn render_header(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui::Stateful<Div> {
        div().id("header").debug_selector(|| "history-header".into()).text_size(px(11.0))
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui::Stateful<Div> {
        let row = div().id(("history-row", row_ix));
        // The table also draws filler rows past the last entry.
        if row_ix < self.rows.len() {
            row.debug_selector(move || format!("history-row-{row_ix}"))
        } else {
            row
        }
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some(row) = self.rows.get(row_ix) else {
            return div().into_any_element();
        };
        let (text, color) = match col_ix {
            0 => (row.time.clone(), theme::text_muted()),
            1 => (row.duration.clone(), theme::text_muted()),
            2 => (row.result.clone(), if row.failed { theme::danger() } else { theme::text_muted() }),
            // A deleted connection is fainter and slanted: the row is kept, the connection is gone.
            3 => (row.place.clone(), if row.place_deleted { theme::text_faint() } else { theme::text_muted() }),
            _ => (row.line.clone(), theme::text()),
        };
        div()
            .size_full()
            .truncate()
            .when(col_ix == 3 && row.place_deleted, |cell| cell.italic())
            .text_size(px(self.font_size))
            .when_some(self.font_family.clone(), |cell, family| cell.font_family(family))
            .text_color(color)
            .child(text)
            .into_any_element()
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        div()
            .debug_selector(|| "history-empty".into())
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            .child(self.empty.clone())
    }

    fn has_more(&self, _: &gpui::App) -> bool {
        self.more
    }

    fn load_more(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        let view = self.view.clone();
        cx.defer(move |app| {
            let _ = view.update(app, |view, cx| view.load_more(cx));
        });
    }

    fn context_menu(&mut self, row_ix: usize, menu: PopupMenu, _: &mut Window, cx: &mut Context<TableState<Self>>) -> PopupMenu {
        let Some(row) = self.rows.get(row_ix).cloned() else {
            return menu;
        };
        let analyze = !row.row.is_mcp()
            && self
                .root
                .read_with(cx, |root, _| root.history_ai_available(row.row.connection_id().unwrap_or_default()))
                .unwrap_or(false);
        let mut menu = menu;
        for act in actions_for(&row.row, analyze) {
            let (view, row) = (self.view.clone(), row.clone());
            menu = menu.item(PopupMenuItem::new(act_label(act)).icon(menu_icon(act_icon(act))).on_click(move |_, window, app| {
                let _ = view.update(app, |view, cx| view.act(act, row.clone(), window, cx));
            }));
        }
        menu
    }
}

fn act_icon(act: Act) -> Lucide {
    match act {
        Act::OpenInTab => Lucide::FolderOpen,
        Act::Copy => Lucide::Copy,
        Act::Run => Lucide::Play,
        Act::Analyze => Lucide::Sparkles,
        Act::Details => Lucide::Eye,
        Act::Delete => Lucide::Trash,
    }
}

fn act_label(act: Act) -> String {
    match act {
        Act::OpenInTab => t!("history.open_in_tab"),
        Act::Copy => t!("history.copy"),
        Act::Run => t!("history.run"),
        Act::Analyze => t!("history.analyze"),
        Act::Details => t!("history.details"),
        Act::Delete => t!("history.delete"),
    }
    .into_owned()
}

/// The actions a row offers: an MCP call is a record to read and copy, a run is also something to
/// open, run, ask about and delete.
fn actions_for(row: &Row, analyze: bool) -> Vec<Act> {
    match row {
        Row::Mcp(call) if call.statement.as_deref().is_some_and(|s| !s.trim().is_empty()) => vec![Act::Copy, Act::Details],
        Row::Mcp(_) => vec![Act::Details],
        Row::Sql(_) => {
            let mut acts = vec![Act::OpenInTab, Act::Copy, Act::Run];
            if analyze {
                acts.push(Act::Analyze);
            }
            acts.extend([Act::Details, Act::Delete]);
            acts
        }
    }
}

/// The debug selector and icon of an action's button in the pane's toolbar.
fn act_button(act: Act) -> (&'static str, &'static str) {
    match act {
        Act::OpenInTab => ("history-act-open", "icons/square-terminal.svg"),
        Act::Copy => ("history-act-copy", "icons/copy.svg"),
        Act::Run => ("history-act-run", "icons/play.svg"),
        Act::Analyze => ("history-act-analyze", "icons/wand-sparkles.svg"),
        Act::Details => ("history-act-details", "icons/info.svg"),
        Act::Delete => ("history-act-delete", "icons/trash.svg"),
    }
}

/// The places the position menu offers (the order the three side panels share); no tab: the
/// pane is in one already.
const PLACES: [results::placement::PanelPlace; 4] = {
    use results::placement::PanelPlace;
    [PanelPlace::Right, PanelPlace::Bottom, PanelPlace::Popup, PanelPlace::Window]
};

pub(in crate::app) fn panel_place(place: HistoryDetailPlace) -> results::placement::PanelPlace {
    use results::placement::PanelPlace;
    match place {
        HistoryDetailPlace::Right => PanelPlace::Right,
        HistoryDetailPlace::Bottom => PanelPlace::Bottom,
        HistoryDetailPlace::Popup => PanelPlace::Popup,
        HistoryDetailPlace::Window => PanelPlace::Window,
    }
}

pub(in crate::app) fn history_place(place: results::placement::PanelPlace) -> HistoryDetailPlace {
    use results::placement::PanelPlace;
    match place {
        PanelPlace::Right | PanelPlace::Tab => HistoryDetailPlace::Right,
        PanelPlace::Bottom => HistoryDetailPlace::Bottom,
        PanelPlace::Popup => HistoryDetailPlace::Popup,
        PanelPlace::Window => HistoryDetailPlace::Window,
    }
}

/// The statement box: no line numbers and no fold column (a fold column pushes the text right).
fn new_preview(text: String, window: &mut Window, cx: &mut Context<HistoryView>) -> Entity<EditorState> {
    cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(false).folding(false).soft_wrap(true).default_value(text))
}

const RIGHT_WIDTH: f32 = 340.0;
const BOTTOM_HEIGHT: f32 = 240.0;
const POPUP_SIZE: (f32, f32) = (420.0, 460.0);

pub(in crate::app) struct HistoryView {
    root: WeakEntity<AppRoot>,
    table: Entity<TableState<HistoryDelegate>>,
    search: Entity<InputState>,
    scope_search: Entity<InputState>,
    start_date: Entity<InputState>,
    end_date: Entity<InputState>,
    tool_select: Entity<SelectState<Vec<SharedString>>>,
    preview: Entity<EditorState>,
    /// The statement box of the pane in its window of its own (an editor belongs to the window that
    /// made it): made when that window first draws, gone with it.
    window_preview: Option<Entity<EditorState>>,
    /// The window's box shows a statement other than the selected one.
    window_preview_stale: bool,
    /// Where the detail pane is (the settings' choice, see `AppRoot::set_history_place`) and the
    /// place it goes back to when its window closes.
    place: HistoryDetailPlace,
    before_window: HistoryDetailPlace,
    /// The pane was closed with its button: it shows again when a row is selected.
    hidden: bool,
    right_width: f32,
    bottom_height: f32,
    popup: PopupState,
    /// The area under the filters (list and pane), measured while drawn: what the popup stays in.
    body_bounds: Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// The width the table was last measured at (0: not yet).
    table_width: Rc<Cell<f32>>,
    query: Query,
    /// The quick range that is on; `None` for typed dates (or none at all, when `query.since` is `None` too).
    quick: Option<Quick>,
    scope_open: bool,
    range_open: bool,
    range_error: Option<RangeError>,
    options: Vec<ScopeOption>,
    mcp: Option<Arc<(Vec<McpCall>, Vec<String>)>>,
    generation: u64,
    /// The rest of the rows of the current query; `None` while a read has it.
    pager: Option<Pager>,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    notice: Option<String>,
    selected: Option<RowView>,
    search_task: Option<Task<()>>,
    /// Tool names the audit log has, waiting for the next frame to go into the select.
    pending_tools: Option<Vec<String>>,
    #[cfg(test)]
    clear_asked: Option<i64>,
    /// The connection of the tab the user came from ("Current" in the scope picker).
    current: Option<String>,
    /// What the app said when the tab was opened or refreshed: names of the connections, the audit log.
    context: (Arc<Names>, Option<std::path::PathBuf>),
    _subscriptions: Vec<Subscription>,
}

impl HistoryView {
    pub(super) fn new(root: WeakEntity<AppRoot>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let view = cx.entity().downgrade();
        let delegate = HistoryDelegate { view, root: root.clone(), rows: Vec::new(), empty: t!("history.loading").into_owned().into(), more: false, font_size: 12.0, font_family: None, statement_width: COLUMNS[COLUMNS.len() - 1].1, time_width: None };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_resizable(true).col_movable(false).sortable(false).row_header(false));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("history.search_placeholder").into_owned()));
        let scope_search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("history.scope_search").into_owned()));
        let start_date = cx.new(|cx| InputState::new(window, cx).placeholder(t!("history.range_start").into_owned()));
        let end_date = cx.new(|cx| InputState::new(window, cx).placeholder(t!("history.range_end").into_owned()));
        let tool_select = cx.new(|cx| SelectState::new(vec![SharedString::from(t!("history.all_tools").into_owned())], Some(IndexPath::default().row(0)), window, cx));
        let preview = new_preview(String::new(), window, cx);
        let subscriptions = vec![
            cx.subscribe(&search, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.search_changed(cx);
                }
            }),
            cx.subscribe(&scope_search, |_: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&table, window, |this: &mut Self, table, event: &TableEvent, window, cx| match event {
                TableEvent::SelectRow(row) => {
                    let picked = table.read(cx).delegate().rows.get(*row).cloned();
                    this.select(picked, window, cx);
                }
                TableEvent::DoubleClickedRow(row) => {
                    if let Some(picked) = table.read(cx).delegate().rows.get(*row).cloned() {
                        if actions_for(&picked.row, false).contains(&Act::OpenInTab) {
                            this.act(Act::OpenInTab, picked, window, cx);
                        }
                    }
                }
                _ => {}
            }),
            cx.subscribe(&tool_select, |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                let SelectEvent::Confirm(value) = event;
                let tool = value.as_ref().map(|text| text.to_string()).filter(|text| *text != t!("history.all_tools"));
                if this.query.tool != tool {
                    this.query.tool = tool;
                    this.reload(cx);
                }
            }),
        ];
        Self {
            root,
            table,
            search,
            scope_search,
            start_date,
            end_date,
            tool_select,
            preview,
            window_preview: None,
            window_preview_stale: false,
            place: HistoryDetailPlace::Right,
            before_window: HistoryDetailPlace::Right,
            hidden: false,
            right_width: RIGHT_WIDTH,
            bottom_height: BOTTOM_HEIGHT,
            popup: PopupState { geometry: crate::cell_detail::PopupGeometry { size: POPUP_SIZE, ..Default::default() }, drag: None },
            body_bounds: Rc::default(),
            table_width: Rc::default(),
            query: Query::default(),
            quick: Some(Quick::AllTime),
            scope_open: false,
            range_open: false,
            range_error: None,
            options: Vec::new(),
            mcp: None,
            generation: 0,
            pager: None,
            loading: false,
            loaded: false,
            error: None,
            notice: None,
            selected: None,
            search_task: None,
            pending_tools: None,
            #[cfg(test)]
            clear_asked: None,
            current: None,
            context: (Arc::new(Names::default()), None),
            _subscriptions: subscriptions,
        }
    }

    // ---- the rows ----------------------------------------------------------------------------------------

    /// The connection of the tab the user came from, and what the app knows (the view cannot ask
    /// while the app is being updated, which is when this is called).
    pub(in crate::app) fn set_context(&mut self, current: Option<String>, names: impl Into<Names>, audit: Option<std::path::PathBuf>) {
        self.current = current;
        self.context = (Arc::new(names.into()), audit);
    }

    /// Reads the first page again, and the audit log.
    pub(in crate::app) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.mcp = None;
        self.reload(cx);
    }

    /// The Refresh button: the names of the connections are asked of the app again.
    fn refresh_from_button(&mut self, cx: &mut Context<Self>) {
        if let Ok((names, audit)) = self.root.read_with(cx, |root, _| root.history_read_context()) {
            self.context = (Arc::new(names), audit);
        }
        self.refresh(cx);
    }
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.loading = true;
        self.pager = None;
        let (names, audit) = (Arc::clone(&self.context.0), self.context.1.clone());
        let query = self.query.clone();
        let cached = self.mcp.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { read_first_page(query, names, audit, cached, generation) });
            let loaded = work.await;
            let _ = this.update(cx, |this, cx| this.loaded_page(loaded, cx));
        })
        .detach();
    }

    fn loaded_page(&mut self, loaded: Loaded, cx: &mut Context<Self>) {
        if loaded.generation != self.generation {
            return;
        }
        self.loading = false;
        self.loaded = true;
        self.options = loaded.options;
        self.context.0 = Arc::new(loaded.names);
        if let Some(mcp) = loaded.mcp {
            self.sync_tools(&mcp.1);
            self.mcp = Some(mcp);
        }
        self.error = loaded.error;
        let rows = loaded.rows;
        match loaded.pager {
            Ok(pager) => {
                self.pager = Some(pager);
            }
            Err(error) => self.error = Some(error),
        }
        let more = self.pager.as_ref().is_some_and(|pager| !pager.exhausted());
        let empty = self.empty_text();
        // The selection stays on its row when the row is still there.
        let keep = self.selected.as_ref().and_then(|selected| rows.iter().position(|row| same_row(&row.row, &selected.row)));
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.rows = rows;
            delegate.more = more;
            delegate.empty = empty.into();
            match keep {
                Some(at) => table.set_selected_row(at, cx),
                None => table.clear_selection(cx),
            }
            cx.notify();
        });
        if keep.is_none() {
            self.selected = None;
        }
        cx.notify();
    }

    /// The next page, appended below what is loaded.
    pub(in crate::app) fn load_more(&mut self, cx: &mut Context<Self>) {
        let Some(mut pager) = self.pager.take() else {
            return;
        };
        if pager.exhausted() {
            self.pager = Some(pager);
            return;
        }
        self.loading = true;
        let generation = self.generation;
        let names = Arc::clone(&self.context.0);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                let rows = pager.next(PAGE as usize).map(|rows| rows.into_iter().map(|row| RowView::new(row, &names)).collect::<Vec<_>>());
                (pager, rows)
            });
            let (pager, rows) = work.await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                this.loading = false;
                let more = !pager.exhausted();
                this.pager = Some(pager);
                match rows {
                    Ok(rows) => this.table.update(cx, |table, cx| {
                        let delegate = table.delegate_mut();
                        delegate.rows.extend(rows);
                        delegate.more = more;
                        cx.notify();
                    }),
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn empty_text(&self) -> String {
        if !self.loaded {
            t!("history.loading").into_owned()
        } else if self.error.is_some() {
            t!("history.read_failed").into_owned()
        } else if self.is_filtered() {
            t!("history.empty_filtered").into_owned()
        } else {
            t!("history.empty").into_owned()
        }
    }

    fn is_filtered(&self) -> bool {
        let q = &self.query;
        !q.text.trim().is_empty() || !q.scopes.is_empty() || q.kind != KindFilter::All || q.status != StatusFilter::Any || q.since.is_some() || q.until.is_some() || q.tool.is_some()
    }

    fn sync_tools(&mut self, tools: &[String]) {
        self.pending_tools = Some(tools.to_vec());
    }

    /// The tool select holds "All tools" and the tools the audit log has (a select is changed with a window).
    fn apply_tools(&mut self, tools: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let mut items = vec![SharedString::from(t!("history.all_tools").into_owned())];
        items.extend(tools.iter().cloned().map(SharedString::from));
        let at = self.query.tool.as_ref().and_then(|tool| tools.iter().position(|candidate| candidate == tool)).map_or(0, |at| at + 1);
        self.tool_select.update(cx, |state, cx| {
            state.set_items(items, window, cx);
            state.set_selected_index(Some(IndexPath::default().row(at)), window, cx);
        });
    }

    // ---- filters -----------------------------------------------------------------------------------------

    fn search_changed(&mut self, cx: &mut Context<Self>) {
        let text = self.search.read(cx).value().to_string();
        if text == self.query.text {
            return;
        }
        self.query.text = text;
        self.search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(250)).await;
            let _ = this.update(cx, |this, cx| {
                this.search_task = None;
                this.reload(cx);
            });
        }));
    }

    fn set_source(&mut self, source: Source, cx: &mut Context<Self>) {
        if self.query.source == source {
            return;
        }
        self.query.source = source;
        if source != Source::Mcp {
            self.query.tool = None;
        }
        self.reload(cx);
    }

    fn set_kind(&mut self, kind: KindFilter, cx: &mut Context<Self>) {
        if self.query.kind != kind {
            self.query.kind = kind;
            self.reload(cx);
        }
    }

    /// The Failed only and Not confirmed toggles: one status at a time.
    fn toggle_status(&mut self, status: StatusFilter, cx: &mut Context<Self>) {
        self.query.status = if self.query.status == status { StatusFilter::Any } else { status };
        self.reload(cx);
    }

    fn set_quick(&mut self, quick: Quick, cx: &mut Context<Self>) {
        self.quick = Some(quick);
        self.query.since = quick.since(chrono::Local::now());
        self.query.until = None;
        self.range_error = None;
        self.range_open = false;
        self.reload(cx);
    }

    fn apply_range(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (start, end) = (self.start_date.read(cx).value().to_string(), self.end_date.read(cx).value().to_string());
        match model::range_bounds(&start, &end) {
            Ok((since, until)) => {
                self.quick = if since.is_none() && until.is_none() { Some(Quick::AllTime) } else { None };
                self.query.since = since;
                self.query.until = until;
                self.range_error = None;
                self.range_open = false;
                self.reload(cx);
            }
            Err(error) => {
                self.range_error = Some(error);
                cx.notify();
            }
        }
        let _ = window;
    }

    fn clear_range(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for input in [&self.start_date, &self.end_date] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.set_quick(Quick::AllTime, cx);
    }

    fn toggle_connection(&mut self, id: &str, cx: &mut Context<Self>) {
        let scopes = &mut self.query.scopes;
        match scopes.iter().position(|scope| scope.conn_uuid == id) {
            // Narrowed to databases: back to the whole connection.
            Some(at) if !scopes[at].databases.is_empty() => scopes[at].databases.clear(),
            Some(at) => {
                scopes.remove(at);
            }
            None => scopes.push(Scope { conn_uuid: id.to_owned(), databases: Vec::new() }),
        }
        self.reload(cx);
    }

    fn toggle_database(&mut self, id: &str, database: &str, cx: &mut Context<Self>) {
        let scopes = &mut self.query.scopes;
        let at = match scopes.iter().position(|scope| scope.conn_uuid == id) {
            Some(at) => at,
            None => {
                scopes.push(Scope { conn_uuid: id.to_owned(), databases: Vec::new() });
                scopes.len() - 1
            }
        };
        match scopes[at].databases.iter().position(|candidate| candidate == database) {
            Some(found) => {
                scopes[at].databases.remove(found);
                // A connection with none of its databases left is not wanted at all.
                if scopes[at].databases.is_empty() {
                    scopes.remove(at);
                }
            }
            None => scopes[at].databases.push(database.to_owned()),
        }
        self.reload(cx);
    }

    fn select_current_scope(&mut self, cx: &mut Context<Self>) {
        let Some(current) = self.current.clone() else {
            return;
        };
        let Some(option) = self.options.iter().find(|option| option.id.eq_ignore_ascii_case(&current)) else {
            return;
        };
        self.query.scopes = vec![Scope { conn_uuid: option.id.clone(), databases: Vec::new() }];
        self.scope_open = false;
        self.reload(cx);
    }

    fn reset_scope(&mut self, cx: &mut Context<Self>) {
        self.query.scopes.clear();
        self.reload(cx);
    }

    /// Opens the manager on one connection's runs (a menu on a connection), or on all of them.
    pub(in crate::app) fn show_connection(&mut self, connection: Option<String>, cx: &mut Context<Self>) {
        self.query.scopes = connection.map(|id| vec![Scope { conn_uuid: id, databases: Vec::new() }]).unwrap_or_default();
        self.reload(cx);
    }

    // ---- selection and actions ---------------------------------------------------------------------------

    fn select(&mut self, row: Option<RowView>, window: &mut Window, cx: &mut Context<Self>) {
        let text = row.as_ref().map(|row| row.row.statement().to_owned()).unwrap_or_default();
        self.selected = row;
        self.notice = None;
        self.preview.update(cx, |editor, cx| editor.set_value(text, window, cx));
        // The window's box is set by its own window (when it draws).
        self.window_preview_stale = self.window_preview.is_some();
        // A pane that was closed shows again with the row.
        if std::mem::take(&mut self.hidden) {
            self.sync_window(cx);
        }
        cx.notify();
    }

    // ---- the detail pane's place -------------------------------------------------------------------------

    /// The pane moves to `place` (the settings' choice). The place it left is where a window goes back to.
    pub(in crate::app) fn set_place(&mut self, place: HistoryDetailPlace) {
        if place != self.place {
            if self.place != HistoryDetailPlace::Window {
                self.before_window = self.place;
            }
            self.place = place;
            self.popup.drag = None;
        }
    }

    pub(in crate::app) fn place_before_window(&self) -> HistoryDetailPlace {
        self.before_window
    }

    /// The pane is shown, and in a window of its own.
    pub(in crate::app) fn wants_window(&self) -> bool {
        self.place == HistoryDetailPlace::Window && !self.hidden
    }

    pub(in crate::app) fn forget_window_preview(&mut self) {
        self.window_preview = None;
        self.window_preview_stale = false;
    }

    /// The app opens or closes the pane's window to match (after this update).
    fn sync_window(&self, cx: &mut Context<Self>) {
        let root = self.root.clone();
        cx.defer(move |cx| {
            let _ = root.update(cx, |root, cx| root.sync_history_window(cx));
        });
    }

    /// The list draws in the result grid's font: read from the app when it changed.
    fn sync_grid_font(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some((size, family)) = self.root.read_with(cx, |root, _| (root.grid_display.font_size, root.grid_display.font_family.clone())).ok() else {
            return;
        };
        let delegate = self.table.read(cx).delegate();
        if delegate.time_width.is_none() || delegate.font_size != size || delegate.font_family != family {
            let time_width = time_column_width(window, cx, size, family.as_ref());
            self.table.update(cx, |table, cx| {
                let delegate = table.delegate_mut();
                delegate.font_size = size;
                delegate.font_family = family;
                delegate.time_width = Some(time_width);
                table.refresh(cx);
            });
            // The Statement column is refitted to what the others leave, at the next paint.
            self.table_width.set(0.0);
        }
    }

    fn close_pane(&mut self, cx: &mut Context<Self>) {
        self.hidden = true;
        self.popup.drag = None;
        self.sync_window(cx);
        cx.notify();
    }

    /// Where the detail pane is.
    pub(in crate::app) fn place(&self) -> HistoryDetailPlace {
        self.place
    }

    pub(in crate::app) fn popup_size(&self) -> (f32, f32) {
        self.popup.geometry.size
    }

    /// The popup's top left (window coordinates), where a drag dropped it.
    pub(in crate::app) fn set_popup_position(&mut self, position: (f32, f32), cx: &mut Context<Self>) {
        self.popup.geometry.position = Some(position);
        cx.notify();
    }

    /// The font size the list draws in.
    #[cfg(test)]
    pub(in crate::app) fn table_font_size(&self, cx: &gpui::App) -> f32 {
        self.table.read(cx).delegate().font_size
    }

    /// Where the statement box draws its first character (window coordinates).
    #[cfg(test)]
    pub(in crate::app) fn preview_first_char(&self, cx: &gpui::App) -> Option<gpui::Bounds<gpui::Pixels>> {
        self.preview.read(cx).range_to_bounds(&(0..1))
    }

    /// What the pane's statement box in its window shows.
    #[cfg(test)]
    pub(in crate::app) fn window_preview_text(&self, cx: &gpui::App) -> Option<String> {
        self.window_preview.as_ref().map(|editor| editor.read(cx).value().to_string())
    }

    /// The rectangle the popup stays inside: the list-and-pane area (the whole window until drawn).
    fn popup_area(&self, viewport: gpui::Size<gpui::Pixels>) -> crate::cell_detail::PopupArea {
        match self.body_bounds.get() {
            Some(bounds) => (f32::from(bounds.left()), f32::from(bounds.top()), f32::from(bounds.right()), f32::from(bounds.bottom())),
            None => (0.0, 0.0, f32::from(viewport.width), f32::from(viewport.height)),
        }
    }

    fn begin_popup_drag(&mut self, kind: PopupDragKind, mouse: gpui::Point<gpui::Pixels>, window: &Window, cx: &mut Context<Self>) {
        let area = self.popup_area(window.viewport_size());
        let shown_at = self.popup.geometry.clamped(area).resolved_position(area);
        self.popup.begin_drag(kind, (f32::from(mouse.x), f32::from(mouse.y)), area, shown_at);
        cx.notify();
    }

    /// The `query-history` scenario picks the failed run, as a click would.
    #[cfg(feature = "ui-scenarios")]
    pub(in crate::app) fn select_failed_run_for_scenario(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = &self.table.read(cx).delegate().rows;
        let at = rows.iter().position(|row| row.failed && !row.row.is_mcp()).unwrap_or(0);
        let picked = rows.get(at).cloned();
        self.table.update(cx, |table, cx| table.set_selected_row(at, cx));
        self.select(picked, window, cx);
    }

    #[cfg(test)]
    pub(in crate::app) fn selected_row(&self) -> Option<&RowView> {
        self.selected.as_ref()
    }

    pub(in crate::app) fn row_count(&self, cx: &gpui::App) -> usize {
        self.table.read(cx).delegate().rows.len()
    }

    /// The statements of the loaded rows, newest first.
    #[cfg(test)]
    pub(in crate::app) fn statements(&self, cx: &gpui::App) -> Vec<String> {
        self.table.read(cx).delegate().rows.iter().map(|row| row.row.statement().to_owned()).collect()
    }

    /// The rows loaded, as they read (time, duration, result, connection, line).
    #[cfg(test)]
    pub(in crate::app) fn row_views(&self, cx: &gpui::App) -> Vec<RowView> {
        self.table.read(cx).delegate().rows.clone()
    }

    /// What the preview editor shows.
    #[cfg(test)]
    pub(in crate::app) fn preview_text(&self, cx: &gpui::App) -> String {
        self.preview.read(cx).value().to_string()
    }

    /// The tab has read what it was last asked for and waits for no key.
    #[cfg(test)]
    pub(in crate::app) fn settled(&self) -> bool {
        self.loaded && !self.loading && self.search_task.is_none()
    }

    /// Selects the row at `ix` as a click on it would (the captures).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn select_row_for_test(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let picked = self.table.read(cx).delegate().rows.get(ix).cloned();
        self.table.update(cx, |table, cx| table.set_selected_row(ix, cx));
        self.select(picked, window, cx);
    }

    /// Opens the Connections and Databases picker (the captures).
    #[cfg(all(test, feature = "bench"))]
    pub(in crate::app) fn open_scope_for_test(&mut self, cx: &mut Context<Self>) {
        self.scope_open = true;
        cx.notify();
    }

    /// The names of the connections the scope picker offers.
    #[cfg(test)]
    pub(in crate::app) fn scope_names(&self) -> Vec<String> {
        self.options.iter().map(|option| option.name.clone()).collect()
    }

    /// The count the last Clear confirmation was asked with.
    #[cfg(test)]
    pub(in crate::app) fn clear_asked(&self) -> Option<i64> {
        self.clear_asked
    }

    #[cfg(test)]
    pub(in crate::app) fn query(&self) -> &Query {
        &self.query
    }

    fn act(&mut self, act: Act, row: RowView, window: &mut Window, cx: &mut Context<Self>) {
        self.notice = None;
        match act {
            Act::Copy => {
                cx.write_to_clipboard(ClipboardItem::new_string(row.row.statement().to_owned()));
                self.notice = Some(t!("history.copied").into_owned());
                cx.notify();
            }
            Act::Details => self.open_details(row, window, cx),
            Act::Delete => self.ask_delete(row, window, cx),
            Act::OpenInTab | Act::Run | Act::Analyze => {
                let root = self.root.clone();
                // The app acts through the window: not while this view is being updated.
                window.defer(cx, move |window, cx| {
                    let _ = root.update(cx, |root, cx| match act {
                        Act::OpenInTab => root.history_open_in_tab(&row.row, window, cx),
                        Act::Run => root.history_run(&row.row, window, cx),
                        _ => root.history_analyze(&row.row, window, cx),
                    });
                });
            }
        }
    }

    /// A button of the pane. In the pane's window of its own, Copy, View details and Delete stay in
    /// that window (a dialog opens over it: the window has its own dialog layer, and sending it to
    /// the app's window would bring that in front and hide this one); the others (a tab, the
    /// editor, a run, the assistant) are the app window's: it is brought forward and does them.
    fn act_in(&mut self, place: HistoryDetailPlace, act: Act, row: RowView, window: &mut Window, cx: &mut Context<Self>) {
        if place != HistoryDetailPlace::Window || matches!(act, Act::Copy | Act::Details | Act::Delete) {
            return self.act(act, row, window, cx);
        }
        let view = cx.entity().downgrade();
        cx.defer(move |cx| {
            let Some((handle, _)) = super::super::menus::app_window(cx) else {
                return;
            };
            let _ = handle.update(cx, |_, window, cx| {
                window.activate_window();
                let _ = view.update(cx, |view, cx| view.act(act, row, window, cx));
            });
        });
    }

    /// The keys of the list: Enter opens the row, Cmd+Enter runs it, Cmd+C copies its SQL, Delete deletes.
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.table.read(cx).focus_handle(cx).contains_focused(window, cx) {
            return;
        }
        let Some(row) = self.selected.clone() else {
            return;
        };
        let key = event.keystroke.key.as_str();
        let command = event.keystroke.modifiers.secondary(cx);
        let act = match key {
            "enter" if command => Act::Run,
            "enter" => Act::OpenInTab,
            "c" if command => Act::Copy,
            "delete" | "backspace" => Act::Delete,
            _ => return,
        };
        if actions_for(&row.row, false).contains(&act) {
            cx.stop_propagation();
            self.act(act, row, window, cx);
        }
    }

    fn ask_delete(&mut self, row: RowView, window: &mut Window, cx: &mut Context<Self>) {
        let Row::Sql(entry) = &row.row else {
            return;
        };
        let id = entry.id;
        let view = cx.entity().downgrade();
        let line = row.line.clone();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            dialog
                .title(t!("history.delete_title").into_owned())
                .child(div().debug_selector(|| "history-delete-body".into()).text_size(px(12.0)).child(line.clone()))
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("history.delete").into_owned()))
                .confirm()
                .on_ok(move |_, _, cx| {
                    let _ = view.update(cx, |view, cx| view.delete_one(id, cx));
                    true
                })
        });
    }

    fn delete_one(&mut self, id: i64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { history::delete_entry(id) }).await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => {
                    let mut gone_selected = false;
                    this.table.update(cx, |table, cx| {
                        let delegate = table.delegate_mut();
                        delegate.rows.retain(|row| !matches!(&row.row, Row::Sql(entry) if entry.id == id));
                        if delegate.rows.is_empty() {
                            delegate.empty = t!("history.empty_filtered").into_owned().into();
                        }
                        table.clear_selection(cx);
                        cx.notify();
                    });
                    if let Some(Row::Sql(entry)) = this.selected.as_ref().map(|row| &row.row) {
                        gone_selected = entry.id == id;
                    }
                    if gone_selected {
                        this.selected = None;
                    }
                    this.notice = Some(t!("history.deleted").into_owned());
                    cx.notify();
                }
                Err(error) => {
                    this.error = Some(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Clear: asks with the number of runs the current filter shows, then deletes exactly those.
    fn ask_clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(filter) = self.query.sql_filter() else {
            return;
        };
        let view = cx.entity().downgrade();
        let counted = filter.clone();
        cx.spawn_in(window, async move |this, cx| {
            let count = cx.background_executor().spawn(async move { history::count(&counted) }).await;
            let _ = this.update_in(cx, |this, window, cx| match count {
                Ok(0) => {
                    this.notice = Some(t!("history.nothing_to_clear").into_owned());
                    cx.notify();
                }
                Ok(count) => {
                    #[cfg(test)]
                    {
                        this.clear_asked = Some(count);
                    }
                    let body = if this.is_filtered() {
                        model::counted(count, "history.clear_filtered_body_one", "history.clear_filtered_body")
                    } else {
                        model::counted(count, "history.clear_all_body_one", "history.clear_all_body")
                    };
                    window.open_alert_dialog(cx, move |dialog, _, _| {
                        let (view, filter, body) = (view.clone(), filter.clone(), body.clone());
                        dialog
                            .title(t!("history.clear_title").into_owned())
                            .child(div().debug_selector(|| "history-clear-body".into()).text_size(px(12.0)).child(body))
                            .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("history.clear").into_owned()))
                            .confirm()
                            .on_ok(move |_, _, cx| {
                                let (view, filter) = (view.clone(), filter.clone());
                                let _ = view.update(cx, |view, cx| view.clear_confirmed(filter, cx));
                                true
                            })
                    });
                }
                Err(error) => {
                    this.error = Some(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn clear_confirmed(&mut self, filter: history::HistoryFilter, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { history::delete_matching(&filter) }).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(count) => this.notice = Some(model::counted(count, "history.cleared_one", "history.cleared")),
                    Err(error) => this.error = Some(error.to_string()),
                }
                this.reload(cx);
            });
        })
        .detach();
    }

    /// View details: every field of the row, the request and the response of an MCP call.
    fn open_details(&mut self, row: RowView, window: &mut Window, cx: &mut Context<Self>) {
        let names = Arc::clone(&self.context.0);
        let fields = detail_fields(&row.row, &names);
        let request = row.row.statement().to_owned();
        let error = match &row.row {
            Row::Sql(entry) => entry.error.clone(),
            Row::Mcp(_) => None,
        };
        let mcp = matches!(row.row, Row::Mcp(_));
        // Not wider than the window it opens in (the pane's own window is narrower than 600).
        let width = px(600.0).min(window.viewport_size().width - px(32.0));
        window.open_dialog(cx, move |dialog, _, _| {
            let list = fields.iter().fold(div().flex().flex_col().gap(px(4.0)), |list, field| list.child(field_row(field, 120.0, 10.0, 12.0)));
            let block = |selector: &'static str, title: String, text: String| {
                div()
                    .debug_selector(move || selector.into())
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(title))
                    .child(
                        div()
                            .max_h(px(160.0))
                            .overflow_hidden()
                            .px(px(8.0))
                            .py(px(6.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(theme::border())
                            .bg(theme::chrome())
                            .text_size(px(12.0))
                            .child(text),
                    )
            };
            let body = div()
                .debug_selector(|| "history-details".into())
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(list)
                .when(!request.is_empty(), |body| {
                    body.child(block("history-details-request", if mcp { t!("history.mcp_request") } else { t!("history.statement") }.into_owned(), request.clone()))
                })
                .when_some(error.clone(), |body, error| body.child(block("history-details-error", t!("history.d_error").into_owned(), error)))
                .when(mcp, |body| {
                    body.child(div().debug_selector(|| "history-details-legacy".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("history.mcp_response_note").into_owned()))
                });
            let copy_text = request.clone();
            dialog
                .w(width)
                .title(t!("history.details").into_owned())
                .child(body)
                .footer(
                    DialogFooter::new()
                        .when(!copy_text.is_empty(), |footer| {
                            footer.child(
                                Button::new("history-details-copy")
                                    .label(t!("history.copy").into_owned())
                                    .compact()
                                    .ghost()
                                    .debug_selector(|| "history-details-copy".into())
                                    .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()))),
                            )
                        })
                        .child(
                            Button::new("history-details-close")
                                .label(t!("history.close").into_owned())
                                .compact()
                                .debug_selector(|| "history-details-close".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                )
        });
    }
}

fn same_row(a: &Row, b: &Row) -> bool {
    match (a, b) {
        (Row::Sql(a), Row::Sql(b)) => a.id == b.id,
        (Row::Mcp(a), Row::Mcp(b)) => a == b,
        _ => false,
    }
}

/// The label and value of every field of a row that has one.
/// One row of a field list: the label, the value and its muted note.
fn field_row((label, value, note): &Field, label_width: f32, gap: f32, size: f32) -> Div {
    div()
        .flex()
        .gap(px(gap))
        .text_size(px(size))
        .child(div().w(px(label_width)).flex_shrink_0().text_color(theme::text_muted()).child(label.clone()))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .gap(px(4.0))
                .overflow_hidden()
                .child(div().truncate().child(value.clone()))
                .when(!note.is_empty(), |cell| cell.child(div().flex_shrink_0().text_color(theme::text_muted()).child(note.clone()))),
        )
}

/// The label, the value and a muted note after the value (empty for most) of every field of a row
/// that has one.
pub(super) type Field = (SharedString, SharedString, SharedString);

pub(super) fn detail_fields(row: &Row, names: &Names) -> Vec<Field> {
    let mut fields: Vec<Field> = Vec::new();
    let mut add_noted = |label: &str, value: String, note: String| {
        if !value.is_empty() {
            fields.push((t!(label).into_owned().into(), value.into(), note.into()));
        }
    };
    let status = |failed: bool| if failed { t!("history.status_failed") } else { t!("history.status_ok") }.into_owned();
    match row {
        Row::Sql(entry) => {
            add_noted("history.d_kind", kind_name(row).to_owned(), String::new());
            let label = model::connection_label(names, &entry.conn_uuid, entry.conn_name.as_deref());
            add_noted("history.d_connection", label.name.clone(), deleted_note(&label));
            add_noted("history.d_database", entry.database.clone(), String::new());
            add_noted("history.d_table", entry.collection.clone(), String::new());
            add_noted("history.d_time", model::format_full_time(entry.timestamp), String::new());
            add_noted("history.d_duration", entry.duration_ms.map(|ms| model::format_duration(ms.max(0) as u64)).unwrap_or_default(), String::new());
            if !entry.failed() && !entry.unconfirmed() {
                add_noted("history.d_rows", entry.result_count.to_string(), String::new());
            }
            let said = if entry.unconfirmed() { t!("history.status_unconfirmed").into_owned() } else { status(entry.failed()) };
            add_noted("history.d_status", said, String::new());
        }
        Row::Mcp(call) => {
            add_noted("history.d_tool", call.tool.clone(), String::new());
            add_noted("history.d_kind", kind_name(row).to_owned(), String::new());
            let label = call.connection_id.as_deref().map(|id| model::connection_label(names, id, None));
            add_noted("history.d_connection", label.as_ref().map(|label| label.name.clone()).unwrap_or_default(), label.as_ref().map(deleted_note).unwrap_or_default());
            add_noted("history.d_time", model::format_full_time(call.time), String::new());
            add_noted("history.d_duration", model::format_duration(call.duration_ms), String::new());
            let said = if call.unconfirmed() { t!("history.status_unconfirmed").into_owned() } else { status(!call.ok()) };
            add_noted("history.d_status", said, String::new());
            // A known code reads as its label with the code after it, muted.
            match model::outcome_label(&call.outcome) {
                Some(label) => add_noted("history.d_outcome", label, format!("({})", call.outcome)),
                None => add_noted("history.d_outcome", call.outcome.clone(), String::new()),
            }
            add_noted("history.d_rows", call.rows.map(|rows| rows.to_string()).unwrap_or_default(), String::new());
            add_noted("history.d_approval", call.approval.clone().unwrap_or_default(), String::new());
        }
    }
    fields
}

/// The muted note after a connection's name in the detail pane: "(deleted)" when it is gone.
fn deleted_note(label: &model::ConnectionLabel) -> String {
    if label.deleted && label.named { t!("history.deleted_note").into_owned() } else { String::new() }
}

fn kind_name(row: &Row) -> String {
    if row.is_mcp() {
        return t!("history.k_mcp").into_owned();
    }
    match row.kind() {
        history::KIND_DATA_CHANGE => t!("history.k_data"),
        history::KIND_SCHEMA_CHANGE => t!("history.k_schema"),
        _ => t!("history.k_query"),
    }
    .into_owned()
}

/// The background half of a reload: the audit log (once), the scope choices and the first page.
fn read_first_page(
    query: Query,
    names: Arc<Names>,
    audit: Option<std::path::PathBuf>,
    cached: Option<Arc<(Vec<McpCall>, Vec<String>)>>,
    generation: u64,
) -> Loaded {
    let mut error = None;
    let wants_mcp = query.takes_mcp() || query.source == Source::Mcp;
    let mcp = match (cached, wants_mcp, audit) {
        (Some(cached), ..) => Some(cached),
        (None, true, Some(path)) => match model::read_mcp(&path) {
            Ok(read) => Some(Arc::new(read)),
            Err(why) => {
                error = Some(why);
                None
            }
        },
        _ => None,
    };
    let empty = (Vec::new(), Vec::new());
    let calls = mcp.as_deref().unwrap_or(&empty);
    let mut pager = Pager::new(&query, &calls.0, model::storage_fetch());
    let stored = history::scope_options().unwrap_or_default();
    // A connection that is not saved any more is named from what its runs kept.
    let ids = stored.iter().map(|(id, _)| id.as_str()).chain(calls.0.iter().filter_map(|call| call.connection_id.as_deref()));
    let names = Arc::new(names.with_gone(model::stored_names(&names, ids)));
    let options = scope_options(&names, stored);
    let (pager, rows) = match pager.next(PAGE as usize) {
        Ok(rows) => (Ok(pager), rows.into_iter().map(|row| RowView::new(row, &names)).collect()),
        Err(why) => (Err(why.to_string()), Vec::new()),
    };
    Loaded { generation, pager, rows, options, names: Names::clone(&names), mcp, error }
}

/// The Time column's width: the widest `MM-DD HH:MM:SS` the font can make (the digits are not all as wide
/// in a proportional font, so each digit is tried) and the cell's padding.
fn time_column_width(window: &Window, cx: &gpui::App, size: f32, family: Option<&SharedString>) -> f32 {
    let family = family.cloned().unwrap_or_else(|| gpui_component::theme::Theme::global(cx).font_family.clone());
    let widest = ('0'..='9')
        .map(|digit| {
            let text: String = "00-00 00:00:00".chars().map(|ch| if ch == '0' { digit } else { ch }).collect();
            let run = gpui::TextRun {
                len: text.len(),
                font: gpui::font(family.clone()),
                color: theme::text().into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            f32::from(window.text_system().layout_line(&text, px(size), &[run], None).width)
        })
        .fold(0.0_f32, f32::max);
    (widest + TIME_CELL_PADDING).ceil()
}

/// The filter's connections: the saved ones first (as the storage lists them), then the deleted ones
/// by name. Two deleted connections of one name show their ids' start to be told apart.
fn scope_options(names: &Names, stored: Vec<(String, Vec<String>)>) -> Vec<ScopeOption> {
    let mut labelled: Vec<(String, Vec<String>, model::ConnectionLabel)> =
        stored.into_iter().map(|(id, databases)| { let label = model::connection_label(names, &id, None); (id, databases, label) }).collect();
    labelled.sort_by(|a, b| {
        a.2.deleted.cmp(&b.2.deleted).then_with(|| if a.2.deleted { a.2.name.to_lowercase().cmp(&b.2.name.to_lowercase()) } else { std::cmp::Ordering::Equal })
    });
    let mut taken: HashMap<String, usize> = HashMap::new();
    for (.., label) in labelled.iter().filter(|(.., label)| label.deleted) {
        *taken.entry(label.text()).or_default() += 1;
    }
    labelled
        .into_iter()
        .map(|(id, databases, label)| {
            let name = if label.deleted && taken.get(&label.text()).is_some_and(|count| *count > 1) { label.text_with_id(&id) } else { label.text() };
            ScopeOption { name, id, databases, deleted: label.deleted }
        })
        .collect()
}

// ---- drawing -------------------------------------------------------------------------------------------

impl HistoryView {
    fn scope_summary(&self) -> String {
        let scopes = &self.query.scopes;
        if scopes.is_empty() {
            return t!("history.scope_all").into_owned();
        }
        let whole = scopes.iter().filter(|scope| scope.databases.is_empty()).count();
        let databases: usize = scopes.iter().map(|scope| scope.databases.len()).sum();
        let mut parts = Vec::new();
        if whole > 0 {
            parts.push(model::counted(whole, "history.scope_count_connection_one", "history.scope_count_connections"));
        }
        if databases > 0 {
            parts.push(model::counted(databases, "history.scope_count_database_one", "history.scope_count_databases"));
        }
        parts.join(" / ")
    }

    fn range_summary(&self) -> String {
        match self.quick {
            Some(Quick::AllTime) => t!("history.range_all").into_owned(),
            Some(Quick::Today) => t!("history.range_today").into_owned(),
            Some(Quick::Week) => t!("history.range_week").into_owned(),
            Some(Quick::Month) => t!("history.range_month").into_owned(),
            None => {
                let (start, end) = (self.start_date_text(), self.end_date_text());
                format!("{} \u{2192} {}", if start.is_empty() { "\u{2026}" } else { &start }, if end.is_empty() { "\u{2026}" } else { &end })
            }
        }
    }

    fn start_date_text(&self) -> String {
        self.query.since.map(|secs| model::format_full_time(secs)[..10].to_owned()).unwrap_or_default()
    }

    fn end_date_text(&self) -> String {
        self.query
            .until
            .map(|secs| model::format_full_time(secs - 1.0)[..10].to_owned())
            .unwrap_or_default()
    }

    fn render_scope_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let needle = self.scope_search.read(cx).value().to_lowercase();
        let wanted = |text: &str| needle.is_empty() || text.to_lowercase().contains(&needle);
        let selected = |id: &str| self.query.scopes.iter().find(|scope| scope.conn_uuid == id);
        let mut connections = div().flex().flex_col().gap(px(2.0));
        let mut databases = div().flex().flex_col().gap(px(2.0));
        let any_selected = !self.query.scopes.is_empty();
        // A deleted connection reads fainter and slanted, as in the list; its label is the name still.
        let checkbox = |id: (&'static str, usize), text: String, deleted: bool| {
            let checkbox = Checkbox::new(id);
            if deleted {
                checkbox.accessibility_label(text.clone()).child(div().italic().text_color(theme::text_faint()).child(text))
            } else {
                checkbox.label(text)
            }
        };
        let mut shown = 0;
        for (index, option) in self.options.iter().enumerate() {
            let matches = wanted(&option.name) || option.databases.iter().any(|database| wanted(database));
            if !matches {
                continue;
            }
            shown += 1;
            let id = option.id.clone();
            let scope = selected(&option.id);
            connections = connections.child(
                div().debug_selector(move || format!("history-scope-connection-{index}")).self_start().child(
                    checkbox(("history-scope-connection", index), option.name.clone(), option.deleted)
                        .checked(scope.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_connection(&id, cx))),
                ),
            );
            if !any_selected || scope.is_some() {
                for (at, database) in option.databases.iter().enumerate() {
                    if !wanted(database) && !wanted(&option.name) {
                        continue;
                    }
                    let (id, name) = (option.id.clone(), database.clone());
                    let on = scope.is_some_and(|scope| scope.databases.contains(database));
                    databases = databases.child(
                        div().debug_selector(move || format!("history-scope-database-{index}-{at}")).self_start().child(
                            checkbox(("history-scope-database", index * 1000 + at), format!("{} \u{b7} {}", option.name, database), option.deleted)
                                .checked(on)
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_database(&id, &name, cx))),
                        ),
                    );
                }
            }
        }
        let section = |title: String, body: Div| {
            div().flex().flex_col().gap(px(4.0)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(title)).child(body)
        };
        div()
            .debug_selector(|| "history-scope-panel".into())
            .w(px(360.0))
            .max_h(px(420.0))
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().debug_selector(|| "history-scope-search".into()).child(Input::new(&self.scope_search).small()))
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(
                        Button::new("history-scope-current")
                            .label(t!("history.scope_current").into_owned())
                            .compact()
                            .outline()
                            .small()
                            .debug_selector(|| "history-scope-current".into())
                            .disabled(!self.current.as_ref().is_some_and(|current| self.options.iter().any(|option| option.id.eq_ignore_ascii_case(current))))
                            .on_click(cx.listener(|this, _, _, cx| this.select_current_scope(cx))),
                    )
                    .child(
                        Button::new("history-scope-reset")
                            .label(t!("history.scope_reset").into_owned())
                            .compact()
                            .ghost()
                            .small()
                            .debug_selector(|| "history-scope-reset".into())
                            .disabled(!any_selected)
                            .on_click(cx.listener(|this, _, _, cx| this.reset_scope(cx))),
                    ),
            )
            .child(
                div()
                    .id("history-scope-list")
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .overflow_y_scroll()
                    .when(shown == 0, |list| {
                        list.child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("history.scope_none").into_owned()))
                    })
                    .when(shown > 0, |list| {
                        list.child(section(t!("history.scope_connections").into_owned(), connections))
                            .child(section(t!("history.scope_databases").into_owned(), databases))
                    }),
            )
    }

    fn render_range_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let error = self.range_error.map(|error| match error {
            RangeError::BadStart | RangeError::BadEnd => t!("history.range_bad_date").into_owned(),
            RangeError::Inverted => t!("history.range_invalid").into_owned(),
        });
        let quick_buttons = Quick::ALL.iter().fold(div().flex().flex_wrap().gap(px(6.0)), |row, quick| {
            let quick = *quick;
            row.child(
                Button::new(("history-range-quick", quick as usize))
                    .label(match quick {
                        Quick::Today => t!("history.range_today"),
                        Quick::Week => t!("history.range_week"),
                        Quick::Month => t!("history.range_month"),
                        Quick::AllTime => t!("history.range_all"),
                    }
                    .into_owned())
                    .compact()
                    .small()
                    .outline()
                    .selected(self.quick == Some(quick))
                    .debug_selector(move || format!("history-range-{}", quick.key()))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_quick(quick, cx))),
            )
        });
        div()
            .debug_selector(|| "history-range-panel".into())
            .w(px(320.0))
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(quick_buttons)
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(div().debug_selector(|| "history-range-start".into()).flex_1().child(Input::new(&self.start_date).small()))
                    .child(div().debug_selector(|| "history-range-end".into()).flex_1().child(Input::new(&self.end_date).small())),
            )
            .children(error.map(|text| div().debug_selector(|| "history-range-error".into()).text_size(px(11.5)).text_color(theme::danger()).child(text)))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("history-range-clear")
                            .label(t!("history.range_clear").into_owned())
                            .compact()
                            .ghost()
                            .small()
                            .debug_selector(|| "history-range-clear".into())
                            .on_click(cx.listener(|this, _, window, cx| this.clear_range(window, cx))),
                    )
                    .child(
                        Button::new("history-range-apply")
                            .label(t!("history.range_apply").into_owned())
                            .compact()
                            .small()
                            .debug_selector(|| "history-range-apply".into())
                            .on_click(cx.listener(|this, _, window, cx| this.apply_range(window, cx))),
                    ),
            )
    }

    /// The pane in its window of its own (drawn by `HistorySurface`): its statement box is made here,
    /// in the window that shows it.
    pub(in crate::app) fn render_pane_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.window_preview.is_none() {
            let text = self.selected.as_ref().map(|row| row.row.statement().to_owned()).unwrap_or_default();
            self.window_preview = Some(new_preview(text, window, cx));
            self.window_preview_stale = false;
        } else if self.window_preview_stale {
            self.window_preview_stale = false;
            cx.defer_in(window, |this, window, cx| {
                let text = this.selected.as_ref().map(|row| row.row.statement().to_owned()).unwrap_or_default();
                if let Some(editor) = this.window_preview.clone() {
                    editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
                }
            });
        }
        div().size_full().child(self.render_pane(HistoryDetailPlace::Window, cx)).into_any_element()
    }

    /// The position menu: the control the Value panel and the Error Log have
    /// (`results::placement::panel_place_button`).
    fn render_place_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let root = self.root.clone();
        results::placement::panel_place_button(
            "history-place",
            "history-place",
            &PLACES,
            panel_place(self.place),
            t!("history.position").into_owned(),
            cx,
            move |choice, app| {
                let _ = root.update(app, |root, cx| root.move_panel(crate::app::panel_drag::DraggedPanel::History, choice, cx));
            },
        )
    }

    /// The pane's header: the actions of the selected entry as icon buttons (Delete last, apart), the
    /// position menu and the close button. In the popup the empty part is its drag handle.
    fn render_pane_header(&self, place: HistoryDetailPlace, row: Option<&RowView>, cx: &mut Context<Self>) -> Div {
        let analyze = row.is_some_and(|row| {
            !row.row.is_mcp() && self.root.read_with(cx, |root, _| root.history_ai_available(row.row.connection_id().unwrap_or_default())).unwrap_or(false)
        });
        let acts = row.map(|row| actions_for(&row.row, analyze)).unwrap_or_default();
        let has_acts = !acts.is_empty();
        let chrome = results::detail_view::chrome_button_variant(false, cx);
        let toolbar = acts.into_iter().fold(div().debug_selector(|| "history-preview-actions".into()).flex().items_center().gap(px(2.0)).min_w_0(), |bar, act| {
            let (selector, icon) = act_button(act);
            let picked = row.cloned();
            let bar = if act == Act::Delete {
                bar.child(div().w(px(1.0)).h(px(16.0)).mx(px(4.0)).flex_shrink_0().bg(theme::border()))
            } else {
                bar
            };
            bar.child(
                results::placement::panel_icon_button(selector, Icon::empty().path(icon), chrome)
                    .debug_selector(move || selector.into())
                    .tooltip(act_label(act))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(row) = picked.clone() {
                            this.act_in(place, act, row, window, cx);
                        }
                    })),
            )
        });
        results::placement::panel_header("history-preview-header", panel_place(place))
            .child(results::placement::panel_title(t!("history.pane_title").into_owned()))
            .child(
                // In a window of its own on Linux the empty part of the header moves the window.
                results::placement::move_window_on_linux(div(), place == HistoryDetailPlace::Window)
                    .debug_selector(|| "history-preview-drag".into())
                    .id("history-preview-drag")
                    .flex_1()
                    .min_w(px(8.0))
                    .h_full()
                    .when(place == HistoryDetailPlace::Popup, |handle| {
                        handle.cursor_grab().on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, window, cx| this.begin_popup_drag(PopupDragKind::Move, event.position, window, cx)),
                        )
                    })
                    // Docked, the empty part drags the pane to another place.
                    .when(matches!(place, HistoryDetailPlace::Right | HistoryDetailPlace::Bottom), |handle| {
                        crate::app::panel_drag::panel_drag_source(handle, self.root.clone(), crate::app::panel_drag::DraggedPanel::History)
                    }),
            )
            .child(toolbar)
            .when(has_acts, |header| header.child(ui::separator()))
            .child(div().flex_shrink_0().child(self.render_place_menu(cx)))
            .child(
                div().debug_selector(|| "history-preview-close".into()).flex_shrink_0().child(
                    results::placement::panel_icon_button("history-preview-close", Icon::new(IconName::Close), chrome)
                        .tooltip(t!("grid.close_panel").into_owned())
                        .on_click(cx.listener(|this, _, _, cx| this.close_pane(cx))),
                ),
            )
    }

    /// The detail pane in `place`: its header, then the statement of the selected entry, its error
    /// and its fields (beside each other in the bottom place, which is wide and short).
    fn render_pane(&self, place: HistoryDetailPlace, cx: &mut Context<Self>) -> AnyElement {
        let row = self.selected.clone();
        let header = self.render_pane_header(place, row.as_ref(), cx);
        let preview = if place == HistoryDetailPlace::Window { self.window_preview.clone() } else { Some(self.preview.clone()) };
        let body = match row {
            None => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .px(px(16.0))
                .text_size(px(12.0))
                .text_color(theme::text_muted())
                .child(t!("history.select_hint").into_owned())
                .into_any_element(),
            Some(row) => {
                let names = Arc::clone(&self.context.0);
                let fields = detail_fields(&row.row, &names);
                let list = fields.iter().fold(div().flex().flex_col().gap(px(2.0)), |list, field| list.child(field_row(field, 84.0, 8.0, 11.5)));
                let error = match &row.row {
                    Row::Sql(entry) => entry.error.clone(),
                    Row::Mcp(_) => None,
                };
                let statement = div()
                    .debug_selector(|| "history-preview-sql".into())
                    .flex_1()
                    .min_h(px(80.0))
                    .min_w_0()
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(theme::border())
                    .overflow_hidden()
                    .children(preview.map(|preview| Editor::new(&preview).readonly(true).appearance(false).bordered(false).h_full()));
                let error = error.map(|error| {
                    div()
                        .debug_selector(|| "history-preview-error".into())
                        .max_h(px(64.0))
                        .overflow_hidden()
                        .text_size(px(11.5))
                        .text_color(theme::danger())
                        .child(error)
                });
                let fields = div().debug_selector(|| "history-preview-fields".into()).child(list);
                // A call with no statement (open_session, list_connections...) has no box: the fields move up.
                let has_statement = !row.row.statement().trim().is_empty();
                let beside = place == HistoryDetailPlace::Bottom && has_statement;
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(!beside, |body| body.flex_col())
                    .gap(px(8.0))
                    .p(px(10.0))
                    .when(has_statement, |body| body.child(statement))
                    .child(div().flex().flex_col().gap(px(8.0)).when(beside, |side| side.w(px(280.0)).flex_shrink_0().overflow_hidden()).children(error).child(fields))
                    .into_any_element()
            }
        };
        div()
            .debug_selector(|| "history-preview".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::surface())
            .map(|pane| match place {
                HistoryDetailPlace::Right => pane.border_l_1().border_color(theme::border()),
                HistoryDetailPlace::Bottom => pane.border_t_1().border_color(theme::border()),
                HistoryDetailPlace::Popup | HistoryDetailPlace::Window => pane,
            })
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// The pane as a floating panel over the list (`results::placement::floating_popup`, the Value
    /// panel's popup): dragged by its header, resized by its corner.
    fn render_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let viewport = window.viewport_size();
        let area = self.popup_area(viewport);
        let geometry = self.popup.geometry.clamped(area);
        let position = geometry.resolved_position(area);
        let dragging = self.popup.drag.is_some();
        let pane = self.render_pane(HistoryDetailPlace::Popup, cx);
        results::placement::floating_popup(
            results::placement::FloatingPopup { selector: "history-popup", geometry, position, viewport, dragging },
            pane,
            cx.listener(|this, event: &MouseDownEvent, window, cx| this.begin_popup_drag(PopupDragKind::Resize, event.position, window, cx)),
            cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                let area = this.popup_area(window.viewport_size());
                if this.popup.update_drag((f32::from(event.position.x), f32::from(event.position.y)), area) {
                    cx.notify();
                }
            }),
            cx.listener(|this, _: &gpui::MouseUpEvent, _, cx| {
                this.popup.end_drag();
                cx.notify();
            }),
        )
    }
}

impl Render for HistoryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(tools) = self.pending_tools.take() {
            cx.defer_in(window, move |this, window, cx| this.apply_tools(tools, window, cx));
        }
        self.sync_grid_font(window, cx);
        let source = self.query.source;
        let rows = self.row_count(cx);
        let more = self.pager.as_ref().is_some_and(|pager| !pager.exhausted());
        let can_clear = self.query.sql_filter().is_some();
        let source_group = ButtonGroup::new("history-source-group")
            .outline()
            .compact()
            .with_size(Size::XSmall)
            .children(Source::ALL.iter().enumerate().map(|(at, option)| {
                let key = option.key();
                Button::new(("history-source", at))
                    .debug_selector(move || format!("history-source-{key}"))
                    .label(match option {
                        Source::All => t!("history.source_all"),
                        Source::App => t!("history.source_app"),
                        Source::Mcp => t!("history.source_mcp"),
                    }
                    .into_owned())
                    .tooltip(match option {
                        Source::All => t!("history.source_all_tip"),
                        Source::App => t!("history.source_app_tip"),
                        Source::Mcp => t!("history.source_mcp_tip"),
                    }
                    .into_owned())
                    .selected(source == *option)
            }))
            .on_click(cx.listener(|this, selected: &Vec<usize>, _, cx| {
                if let Some(option) = selected.first().and_then(|index| Source::ALL.get(*index)) {
                    this.set_source(*option, cx);
                }
            }));
        let kind_group = ButtonGroup::new("history-kind-group")
            .outline()
            .compact()
            .with_size(Size::XSmall)
            .children(KindFilter::ALL.iter().enumerate().map(|(at, kind)| {
                let key = kind.key();
                Button::new(("history-kind", at))
                    .debug_selector(move || format!("history-kind-{key}"))
                    .label(match kind {
                        KindFilter::All => t!("history.kind_all"),
                        KindFilter::Read => t!("history.kind_read"),
                        KindFilter::DataChange => t!("history.kind_data"),
                        KindFilter::SchemaChange => t!("history.kind_schema"),
                    }
                    .into_owned())
                    .selected(self.query.kind == *kind)
            }))
            .on_click(cx.listener(|this, selected: &Vec<usize>, _, cx| {
                if let Some(kind) = selected.first().and_then(|index| KindFilter::ALL.get(*index)) {
                    this.set_kind(*kind, cx);
                }
            }));
        // Failed only and Not confirmed: toggles that keep their look and show their state in the dot (grey: off).
        let status = self.query.status;
        let status_button = |id: &'static str, only: StatusFilter, on: gpui::Rgba, label: String, tip: String| {
            Button::new(id)
                .debug_selector(move || id.into())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().size(px(7.0)).rounded_full().bg(if status == only { on } else { theme::text_faint() }))
                        .child(label),
                )
                .outline()
                .compact()
                .with_size(Size::XSmall)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_status(only, cx)))
        };
        let failed_button = status_button("history-failed", StatusFilter::Failed, theme::danger(), t!("history.failed_only").into_owned(), t!("history.failed_only_tip").into_owned());
        let unconfirmed_button = status_button("history-unconfirmed", StatusFilter::Unconfirmed, theme::warning(), t!("history.status_unconfirmed").into_owned(), t!("history.unconfirmed_only_tip").into_owned());
        let caption = |text: String| div().text_size(px(11.0)).text_color(theme::text_muted()).child(text);
        let scope_button = Button::new("history-scope")
            .debug_selector(|| "history-scope".into())
            .icon(Icon::empty().path("icons/database.svg").size(px(12.0)))
            .label(self.scope_summary())
            .compact()
            .small()
            .outline()
            .selected(!self.query.scopes.is_empty());
        let range_button = Button::new("history-range")
            .debug_selector(|| "history-range".into())
            .icon(Icon::empty().path("icons/calendar-clock.svg").size(px(12.0)))
            .label(self.range_summary())
            .compact()
            .small()
            .outline()
            .selected(self.quick != Some(Quick::AllTime));
        let scope_panel = self.scope_open.then(|| self.render_scope_panel(cx));
        let range_panel = self.range_open.then(|| self.render_range_panel(cx));
        let scope = Popover::new("history-scope-popover")
            .trigger(scope_button)
            .open(self.scope_open)
            .p(px(0.0))
            .bg(theme::surface())
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.scope_open = *open;
                cx.notify();
            }))
            .children(scope_panel);
        let range = Popover::new("history-range-popover")
            .trigger(range_button)
            .open(self.range_open)
            .p(px(0.0))
            .bg(theme::surface())
            .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                this.range_open = *open;
                if *open {
                    let (start, end) = (this.start_date_text(), this.end_date_text());
                    this.start_date.update(cx, |input, cx| input.set_value(start, window, cx));
                    this.end_date.update(cx, |input, cx| input.set_value(end, window, cx));
                    this.range_error = None;
                }
                cx.notify();
            }))
            .children(range_panel);
        let count = if self.loading && !self.loaded {
            t!("history.loading").into_owned()
        } else if more {
            t!("history.shown_more", count = rows).into_owned()
        } else {
            t!("history.shown", count = rows).into_owned()
        };
        let message = self.error.clone().map(|error| t!("history.read_error", error = error).into_owned());
        let notice = self.notice.clone();
        let clear_note = (source == Source::Mcp).then(|| t!("history.mcp_read_only").into_owned());
        // Measures the table; when its width changed, the Statement column is refitted to what the other
        // columns leave (a refresh of the columns, which a drag on a column border undoes).
        let (width_cell, table) = (self.table_width.clone(), self.table.clone());
        let table_probe = gpui::canvas(
            move |bounds, window, cx| {
                let width = f32::from(bounds.size.width);
                if (width_cell.replace(width) - width).abs() < 1.0 {
                    return;
                }
                let table = table.clone();
                window.defer(cx, move |_, cx| {
                    table.update(cx, |table, cx| {
                        let delegate = table.delegate_mut();
                        let others: f32 = delegate.time_width.unwrap_or(COLUMNS[0].1) + COLUMNS[1..COLUMNS.len() - 1].iter().map(|(_, width)| width).sum::<f32>();
                        delegate.statement_width = (width - TABLE_SCROLLBAR_WIDTH - others).max(STATEMENT_MIN_WIDTH);
                        table.refresh(cx);
                    });
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let list_column = div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(div().debug_selector(|| "history-table".into()).relative().flex_1().min_h_0().child(DataTable::new(&self.table)
                    .stripe(true)
                    .with_size(Size::Size(px(theme::ROW_HEIGHT)))
                    .header_row_height(px(theme::RESULT_GRID_HEADER_HEIGHT)))
                    .child(table_probe))
            .child(
                div()
                    .h(px(34.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .border_t_1()
                    .border_color(theme::border())
                    .child(div().debug_selector(|| "history-count".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(count))
                    .when(more, |footer| {
                        footer.child(
                            Button::new("history-load-more")
                                .debug_selector(|| "history-load-more".into())
                                .label(t!("history.load_more").into_owned())
                                .compact()
                                .small()
                                .outline()
                                .disabled(self.loading)
                                .on_click(cx.listener(|this, _, _, cx| this.load_more(cx))),
                        )
                    })
                    .children(notice.map(|text| div().debug_selector(|| "history-notice".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(text))),
            );
        let place = self.place;
        let pane_shown = !self.hidden;
        let popup_shown = pane_shown && place == HistoryDetailPlace::Popup;
        // Beside or under the list, resizable like the Value panel (the size is kept while the tab lives).
        let body = match (place, pane_shown) {
            (HistoryDetailPlace::Right, true) => {
                let view = cx.entity().downgrade();
                gpui_component::resizable::h_resizable("history-split-right")
                    .on_resize(move |state, _, app| {
                        let Some(size) = state.read(app).sizes().get(1).copied() else {
                            return;
                        };
                        let _ = view.update(app, |view, cx| {
                            view.right_width = f32::from(size);
                            cx.notify();
                        });
                    })
                    .child(gpui_component::resizable::resizable_panel().size_range(px(320.0)..gpui::Pixels::MAX).child(list_column))
                    .child(
                        gpui_component::resizable::resizable_panel()
                            .size(px(self.right_width))
                            .size_range(px(260.0)..px(640.0))
                            .child(self.render_pane(place, cx)),
                    )
                    .into_any_element()
            }
            (HistoryDetailPlace::Bottom, true) => {
                let view = cx.entity().downgrade();
                gpui_component::resizable::v_resizable("history-split-bottom")
                    .on_resize(move |state, _, app| {
                        let Some(size) = state.read(app).sizes().get(1).copied() else {
                            return;
                        };
                        let _ = view.update(app, |view, cx| {
                            view.bottom_height = f32::from(size);
                            cx.notify();
                        });
                    })
                    .child(gpui_component::resizable::resizable_panel().size_range(px(160.0)..gpui::Pixels::MAX).child(list_column))
                    .child(
                        gpui_component::resizable::resizable_panel()
                            .size(px(self.bottom_height))
                            .size_range(px(140.0)..px(520.0))
                            .child(self.render_pane(place, cx)),
                    )
                    .into_any_element()
            }
            // The popup floats over the list, the window has the pane; a closed pane leaves the list alone.
            _ => list_column.into_any_element(),
        };
        // Measures the list-and-pane area for the popup clamp; a refresh only when it changed.
        let bounds_cell = self.body_bounds.clone();
        let bounds_probe = gpui::canvas(
            move |bounds, window, _| {
                if bounds_cell.replace(Some(bounds)) != Some(bounds) {
                    window.refresh();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        div()
            .id("history-view")
            .debug_selector(|| "history-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| this.key_down(event, window, cx)))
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
                    .child(Icon::empty().path("icons/list-ordered.svg").size(px(16.0)).text_color(theme::accent()))
                    .child(div().debug_selector(|| "history-title".into()).flex_1().truncate().text_size(px(13.0)).child(t!("history.title").into_owned()))
                    .child(
                        Button::new("history-refresh")
                            .debug_selector(|| "history-refresh".into())
                            .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                            .tooltip(t!("history.refresh").into_owned())
                            .compact()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_from_button(cx))),
                    )
                    .child(
                        Button::new("history-clear")
                            .debug_selector(|| "history-clear".into())
                            .icon(Icon::empty().path("icons/trash.svg").size(px(12.0)))
                            .label(t!("history.clear").into_owned())
                            .compact()
                            .small()
                            .outline()
                            .disabled(!can_clear)
                            .when_some(clear_note, |button, note| button.tooltip(note))
                            .on_click(cx.listener(|this, _, window, cx| this.ask_clear(window, cx))),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .child(caption(t!("history.filter_source").into_owned()))
                    .child(div().debug_selector(|| "history-source".into()).child(source_group))
                    .child(caption(t!("history.filter_kind").into_owned()))
                    .child(div().debug_selector(|| "history-kinds".into()).child(kind_group))
                    .child(div().debug_selector(|| "history-status".into()).flex().gap(px(6.0)).child(failed_button).child(unconfirmed_button)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .child(div().debug_selector(|| "history-search".into()).flex_1().min_w(px(160.0)).child(Input::new(&self.search).small()))
                    .child(div().flex_shrink_0().child(scope))
                    .child(div().flex_shrink_0().child(range))
                    .when(source == Source::Mcp, |bar| {
                        bar.child(div().debug_selector(|| "history-tool".into()).w(px(170.0)).flex_shrink_0().child(Select::new(&self.tool_select).small().w_full()))
                    }),
            )
            .children(message.map(|text| {
                div()
                    .debug_selector(|| "history-error".into())
                    .flex_shrink_0()
                    .px(px(12.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(theme::border())
                    .text_size(px(11.5))
                    .text_color(theme::danger())
                    .child(text)
            }))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(bounds_probe)
                    .child(body)
                    .when(popup_shown, |area| area.child(self.render_popup(window, cx))),
            )
    }
}
