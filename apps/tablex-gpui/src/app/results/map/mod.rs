//! Maps of geometry: the "Map" view of one cell's value (value panel) and the "Map" presentation of a whole
//! result (rail button next to Grid, Properties, Diagram, Plan and Chart).
//!
//! * [`view`] is the map itself, one entity: pan, zoom, fit, hover, click. [`draw`] paints it, [`pick`]
//!   finds the shape under the pointer, [`tiles_layer`] is the opt-in OpenStreetMap layer.
//! * A result is read once per page and column on the background executor into one [`GeoSet`] (flat
//!   buffers, see `crate::geo`); a newer page or column cancels the older read, and a late answer for an
//!   older page is dropped. Nothing is an entity per shape.
//! * The rail button shows only when the result has a column of geometry: declared as one (`geometry`,
//!   `geography`, `point`, ...) or a text / binary column whose first values read as geometry (a SQL Server
//!   `udt`, PostGIS hex, WKT).
//! * A click on a shape selects its row in the grid (the same selection a click in the grid makes).

use super::super::*;
use crate::columns_panel::Presentation;
use crate::geo::parse::{bytes_look_like_geometry, bytes_look_like_sql_server, text_looks_like_geometry};
use crate::geo::{classify_column, ColumnGeo, GeoBuilder, GeoSet, Hint, Parser};
use gpui::{SharedString, Subscription};
use gpui_component::searchable_list::SearchableListItem;
use gpui_component::select::{Select, SearchableVec, SelectEvent, SelectState};
use gpui_component::IndexPath;
use std::cell::RefCell;
use std::rc::Rc;

mod draw;
mod pick;
mod tiles_layer;
mod value;
mod view;

#[cfg(test)]
pub(in crate::app) use tiles_layer::MAX_LOADED as MAX_LOADED_TILES;
pub(in crate::app) use value::GeoValueState;
pub(in crate::app) use view::{MapEvent, MapView, Space};

/// A column the result can be drawn from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct GeoColumn {
    /// Source column (what the grid's cell reads take).
    pub source: usize,
    pub name: String,
    pub hint: Hint,
}

/// Why a value cannot be drawn, in the language of the app (`ParseError`'s own text is English, for logs and tests).
pub(in crate::app) fn issue_text(error: crate::geo::ParseError) -> String {
    use crate::geo::ParseError;
    match error {
        ParseError::Truncated => t!("map.issue_truncated").into_owned(),
        ParseError::Invalid(why) => {
            let why = match why {
                "hex" => t!("map.why_hex"),
                "byte order" => t!("map.why_byte_order"),
                "geometry type" => t!("map.why_geometry_type"),
                "bytes after the value" => t!("map.why_trailing_bytes"),
                "nested too deep" => t!("map.why_nested"),
                "version" => t!("map.why_version"),
                "properties" => t!("map.why_properties"),
                "figure" => t!("map.why_figure"),
                "shape type" => t!("map.why_shape_type"),
                "SRID" => t!("map.why_srid"),
                "text after the value" => t!("map.why_trailing_text"),
                "WKT syntax" => t!("map.why_wkt_syntax"),
                "WKT number" => t!("map.why_wkt_number"),
                "WKT type" => t!("map.why_wkt_type"),
                "unknown form" => t!("map.why_unknown_form"),
                other => other.into(),
            };
            t!("map.issue_invalid", why = why).into_owned()
        }
        ParseError::Unsupported(what) => {
            let what = match what {
                "circular string" => t!("map.what_circular_string"),
                "compound curve" => t!("map.what_compound_curve"),
                "curve polygon" => t!("map.what_curve_polygon"),
                "curve or surface collection" => t!("map.what_curve_collection"),
                "polyhedral surface" => t!("map.what_polyhedral_surface"),
                "triangulated surface" => t!("map.what_triangulated_surface"),
                "triangle" => t!("map.what_triangle"),
                "curve" => t!("map.what_curve"),
                "full globe" => t!("map.what_full_globe"),
                "curve or surface" => t!("map.what_curve_or_surface"),
                other => other.into(),
            };
            t!("map.issue_unsupported", what = what).into_owned()
        }
    }
}

/// Rows and values looked at to tell a text or binary column holds geometry.
const SNIFF_ROWS: usize = 64;
const SNIFF_VALUES: usize = 8;
/// Bigger values are judged by their header alone: reading one in full is work for the background read, not for the
/// UI thread that detects the columns.
const SNIFF_PARSE_MAX: usize = 64 * 1024;

#[derive(Clone)]
struct ColumnChoice {
    title: SharedString,
    value: usize,
}

impl SearchableListItem for ColumnChoice {
    type Value = usize;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &usize {
        &self.value
    }
}

type ColumnSelect = gpui::Entity<SelectState<SearchableVec<ColumnChoice>>>;

/// The column picker, what it listens to, and the columns (source and name) it was made for.
type Picker = (ColumnSelect, Subscription, Vec<(usize, String)>);

/// The geometry columns found on one page (named by its key: the cache must not keep a replaced page alive).
type Detected = (crate::grid::PageKey<GridContentSource>, Rc<Vec<GeoColumn>>);

/// What the map shows now: the page and column it was read from, and the shapes.
struct Shown {
    page: GridState<GridContentSource>,
    column: usize,
    set: Arc<GeoSet>,
}

struct Pending {
    page: GridState<GridContentSource>,
    column: usize,
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Map state of one tab (`TabView::map`).
#[derive(Default)]
pub(in crate::app) struct MapTabState {
    /// The geometry columns of the page, found once per page.
    detect: RefCell<Option<Detected>>,
    /// The column the user picked (a source column), when more than one holds geometry.
    column: Option<usize>,
    shown: Option<Shown>,
    pending: Option<Pending>,
    view: Option<gpui::Entity<MapView>>,
    _subscription: Option<Subscription>,
    /// The picker and the columns it was made for (source column and name): it is made again when they change.
    select: Option<Picker>,
    /// Reads of a result started (tests).
    #[cfg(test)]
    pub(in crate::app) reads: usize,
}

impl MapTabState {
    /// The entities belong to a window: made again, in the window that shows the map, on the next draw.
    pub(in crate::app) fn forget_window_bound(&mut self) {
        self.view = None;
        self._subscription = None;
        self.select = None;
    }

    /// Forgets every clone of a grid page (the shown and the pending read): each pins that page's buffers,
    /// which a driver unload has to wait for. (The detected columns are named by a key that pins nothing.)
    pub(in crate::app) fn forget_pages(&mut self) {
        *self.detect.get_mut() = None;
        self.pending = None;
        self.shown = None;
    }

    /// The picker, if there is one, was made for exactly these columns.
    fn picker_is_current(&self, columns: &[GeoColumn]) -> bool {
        self.select.as_ref().is_some_and(|(_, _, made_for)| {
            made_for.iter().map(|(source, name)| (*source, name.as_str())).eq(columns.iter().map(|column| (column.source, column.name.as_str())))
        })
    }

    fn release(&mut self) {
        self.forget_pages();
        self.view = None;
        self._subscription = None;
        self.select = None;
    }

    #[cfg(test)]
    pub(in crate::app) fn view_for_test(&self) -> Option<gpui::Entity<MapView>> {
        self.view.clone()
    }

    /// Whether any clone of a grid page is kept (tests).
    #[cfg(test)]
    pub(in crate::app) fn holds_pages_for_test(&self) -> bool {
        self.shown.is_some() || self.pending.is_some()
    }

    #[cfg(test)]
    pub(in crate::app) fn shown_for_test(&self) -> Option<Arc<GeoSet>> {
        self.shown.as_ref().map(|shown| shown.set.clone())
    }

    /// The columns the picker offers, `None` without a picker (tests).
    #[cfg(test)]
    pub(in crate::app) fn picker_columns_for_test(&self) -> Option<Vec<String>> {
        self.select.as_ref().map(|(_, _, made_for)| made_for.iter().map(|(_, name)| name.clone()).collect())
    }

    #[cfg(test)]
    pub(in crate::app) fn picked_for_test(&self) -> Option<usize> {
        self.column
    }

    #[cfg(test)]
    pub(in crate::app) fn choose_column_for_test(&mut self, column: usize) {
        self.column = Some(column);
    }
}

/// Whether the cell at `position` (a source column, a display row) looks like geometry, from its first bytes.
fn cell_looks_like_geometry(grid: &GridState<GridContentSource>, position: CellPosition, hint: Hint) -> bool {
    if let Some(bytes) = grid.cell_bytes(position) {
        let sql_server = matches!(hint, Hint::SqlServer | Hint::SqlServerGeometry | Hint::SqlServerGeography);
        return bytes_look_like_geometry(bytes) || (sql_server && bytes_look_like_sql_server(bytes));
    }
    grid.cell_str(position).is_some_and(text_looks_like_geometry)
}

/// Whether the cell at `position` reads in full as geometry (a curve the map cannot draw is still geometry). The
/// header test above is only a cheap first look: a zero-padded number has the header of a point. A value over
/// [`SNIFF_PARSE_MAX`] is not parsed here (the header test stands), so detection costs a bounded amount per value.
fn cell_reads_as_geometry(grid: &GridState<GridContentSource>, position: CellPosition, hint: Hint, parser: &mut Parser) -> bool {
    let mut scratch = GeoBuilder::default();
    let result = if let Some(bytes) = grid.cell_bytes(position) {
        if bytes.len() > SNIFF_PARSE_MAX {
            return true;
        }
        parser.bytes(&mut scratch, bytes, hint)
    } else if let Some(text) = grid.cell_str(position) {
        if text.len() > SNIFF_PARSE_MAX {
            return true;
        }
        parser.text(&mut scratch, text, hint)
    } else {
        return false;
    };
    !matches!(result, Err(crate::geo::ParseError::Truncated | crate::geo::ParseError::Invalid(_)))
}

fn sniff_column(grid: &GridState<GridContentSource>, source: usize, hint: Hint) -> bool {
    let mut parser = Parser::default();
    let mut seen = 0;
    for row in 0..grid.row_count().min(SNIFF_ROWS) {
        let position = CellPosition { row, column: source };
        if grid.cell_is_null(position) {
            continue;
        }
        if !cell_looks_like_geometry(grid, position, hint) || !cell_reads_as_geometry(grid, position, hint, &mut parser) {
            return false;
        }
        seen += 1;
        if seen >= SNIFF_VALUES {
            break;
        }
    }
    seen > 0
}

/// The columns of `grid` that hold geometry.
fn detect_columns(grid: &GridState<GridContentSource>) -> Vec<GeoColumn> {
    (0..grid.column_count())
        .filter_map(|source| {
            let type_name = grid.native_type(source).or_else(|| grid.column_type(source)).unwrap_or_default();
            let hint = match classify_column(type_name) {
                ColumnGeo::No => return None,
                ColumnGeo::Declared(hint) => hint,
                ColumnGeo::Sniff(hint) => sniff_column(grid, source, hint).then_some(hint)?,
            };
            Some(GeoColumn { source, name: grid.column_name(source).unwrap_or_default().to_owned(), hint })
        })
        .collect()
}

/// Reads every row's geometry of one column into a set. `cancel` stops it early (the set is then partial and dropped).
fn read_column(grid: &GridState<GridContentSource>, column: &GeoColumn, cancel: &AtomicBool) -> GeoSet {
    let mut builder = GeoBuilder::default();
    let mut parser = Parser::default();
    for row in 0..grid.row_count() {
        if row % 512 == 0 && cancel.load(Ordering::Relaxed) {
            break;
        }
        let position = CellPosition { row, column: column.source };
        if grid.cell_is_null(position) {
            continue;
        }
        builder.set_row(row);
        if let Some(bytes) = grid.cell_bytes(position) {
            builder.add_bytes(&mut parser, bytes, column.hint);
        } else if let Some(text) = grid.cell_str(position) {
            builder.add_text(&mut parser, text, column.hint);
        }
    }
    builder.finish()
}

impl AppRoot {
    /// The geometry columns of the tab's result (none for a document store or Redis).
    pub(in crate::app) fn map_columns(&self, tab_id: u64) -> Rc<Vec<GeoColumn>> {
        let Some(tab) = self.workspace.tab(tab_id) else { return Rc::default() };
        if tab.query_mode.is_mongo() || tab.query_mode.is_redis() {
            return Rc::default();
        }
        let grid = self.grid(tab_id);
        let mut cache = self.view(tab_id).map.detect.borrow_mut();
        if let Some((page, columns)) = cache.as_ref() {
            if page.is(grid) {
                return columns.clone();
            }
        }
        let columns = Rc::new(detect_columns(grid));
        *cache = Some((grid.page_key(), columns.clone()));
        columns
    }

    /// The rail button is offered: the result has a column of geometry.
    pub(in crate::app) fn map_available(&self, tab_id: u64) -> bool {
        !self.map_columns(tab_id).is_empty()
    }

    /// True while the tab's grid area shows the map.
    pub(in crate::app) fn map_presentation_active(&self, tab_id: u64) -> bool {
        self.workspace
            .runtime(tab_id)
            .is_some_and(|runtime| runtime.columns_panel.presentation == Presentation::Map)
            && self.map_available(tab_id)
    }

    /// Rail "Map": shows the map, or goes back to the grid when it is already shown.
    pub(in crate::app) fn toggle_map_presentation(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let shown = self
            .workspace
            .runtime(tab_id)
            .is_some_and(|runtime| runtime.columns_panel.presentation == Presentation::Map);
        if shown {
            self.show_grid_presentation(tab_id, cx);
            return;
        }
        if !self.map_available(tab_id) {
            return;
        }
        // A cell editor open in the grid belongs to the view being left.
        self.commit_inline_edit(tab_id, InlineEditExit::FocusLoss, None, cx);
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.columns_panel.presentation = Presentation::Map;
        }
        self.notify_tab(tab_id, cx);
    }

    /// The column drawn: the one the user picked, else the first of the result.
    fn map_column(&self, tab_id: u64) -> Option<GeoColumn> {
        let columns = self.map_columns(tab_id);
        let picked = self.view(tab_id).map.column;
        picked
            .and_then(|source| columns.iter().find(|column| column.source == source))
            .or_else(|| columns.first())
            .cloned()
    }

    /// A column picked on an earlier result is forgotten when this result's geometry columns are not the ones
    /// the picker was made for (the same count, other columns, counts too), or has none to pick from.
    fn forget_stale_map_choice(&mut self, tab_id: u64) {
        let columns = self.map_columns(tab_id);
        let state = &mut self.view_mut(tab_id).map;
        let changed = state.select.is_some() && !state.picker_is_current(&columns);
        let missing = state.column.is_some_and(|source| !columns.iter().any(|column| column.source == source));
        if changed || missing || columns.len() <= 1 {
            state.column = None;
        }
    }

    /// Called every frame of a tab's results: keeps the map's entity, its data and its settings in step
    /// with the grid page, the picked column, the grid selection and the settings; frees all of it when the
    /// map is left.
    pub(in crate::app) fn sync_map(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.map_presentation_active(tab_id) {
            if let Some(view) = self.tab_views.get_mut(&tab_id) {
                if view.map.view.is_some() || view.map.shown.is_some() || view.map.pending.is_some() {
                    view.map.release();
                }
            }
            return;
        }
        self.forget_stale_map_choice(tab_id);
        let Some(column) = self.map_column(tab_id) else { return };
        let grid = self.grid(tab_id).clone();
        // The map entity (made in the window that shows it) and, if more than one column holds geometry, the picker.
        if self.view(tab_id).map.view.is_none() {
            let map = cx.new(|cx| MapView::new(true, cx));
            let subscription = cx.subscribe(&map, move |this: &mut AppRoot, _, event: &MapEvent, cx| match event {
                MapEvent::Select(row) => this.map_select_row(tab_id, *row, cx),
            });
            let state = &mut self.view_mut(tab_id).map;
            state.view = Some(map);
            state._subscription = Some(subscription);
        }
        let columns = self.map_columns(tab_id);
        let current = self.view(tab_id).map.picker_is_current(&columns);
        if columns.len() <= 1 {
            self.view_mut(tab_id).map.select = None;
        } else if !current {
            let choices: Vec<ColumnChoice> = columns
                .iter()
                .map(|column| ColumnChoice { title: column.name.clone().into(), value: column.source })
                .collect();
            let selected = columns.iter().position(|c| c.source == column.source).map(|row| IndexPath::default().row(row));
            let select = cx.new(|cx| SelectState::new(SearchableVec::new(choices), selected, window, cx).searchable(true));
            let subscription = cx.subscribe(&select, move |this: &mut AppRoot, _, event: &SelectEvent<SearchableVec<ColumnChoice>>, cx| {
                if let SelectEvent::Confirm(Some(source)) = event {
                    this.view_mut(tab_id).map.column = Some(*source);
                    this.notify_tab(tab_id, cx);
                }
            });
            let made_for = columns.iter().map(|column| (column.source, column.name.clone())).collect();
            self.view_mut(tab_id).map.select = Some((select, subscription, made_for));
        }
        // The shapes of this page and column: present, or being read.
        let have = self
            .view(tab_id)
            .map
            .shown
            .as_ref()
            .is_some_and(|shown| shown.page.same_page(&grid) && shown.column == column.source);
        let reading = self
            .view(tab_id)
            .map
            .pending
            .as_ref()
            .is_some_and(|pending| pending.page.same_page(&grid) && pending.column == column.source);
        if !have && !reading {
            self.start_map_read(tab_id, grid.clone(), column.clone(), cx);
        }
        let osm = self.settings.results.map_osm_tiles;
        let selected = self
            .view(tab_id)
            .grid_ui
            .selection
            .borrow()
            .range
            .map(|range| range.end.row);
        let (map, set) = {
            let state = &self.view(tab_id).map;
            (state.view.clone(), state.shown.as_ref().filter(|shown| shown.page.same_page(&grid) && shown.column == column.source).map(|shown| shown.set.clone()))
        };
        if let Some(map) = map {
            map.update(cx, |map, cx| {
                map.set_osm(osm, cx);
                map.set_data(set, cx);
                map.set_selected_row(selected, cx);
            });
        }
    }

    fn start_map_read(&mut self, tab_id: u64, grid: GridState<GridContentSource>, column: GeoColumn, cx: &mut Context<Self>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let work = {
            let (grid, column, cancel) = (grid.clone(), column.clone(), cancel.clone());
            cx.background_executor().spawn(async move {
                let set = read_column(&grid, &column, &cancel);
                (!cancel.load(Ordering::Relaxed)).then(|| Arc::new(set))
            })
        };
        let (page, source) = (grid.clone(), column.source);
        let task = cx.spawn(async move |this, cx| {
            let Some(set) = work.await else { return };
            let _ = this.update(cx, |this, cx| this.map_read(tab_id, page, source, set, cx));
        });
        let state = &mut self.view_mut(tab_id).map;
        #[cfg(test)]
        {
            state.reads += 1;
        }
        state.pending = Some(Pending { page: grid, column: column.source, cancel, _task: task });
    }

    fn map_read(&mut self, tab_id: u64, page: GridState<GridContentSource>, column: usize, set: Arc<GeoSet>, cx: &mut Context<Self>) {
        let current = self
            .view(tab_id)
            .map
            .pending
            .as_ref()
            .is_some_and(|pending| pending.page.same_page(&page) && pending.column == column);
        if !current {
            return;
        }
        let state = &mut self.view_mut(tab_id).map;
        state.pending = None;
        state.shown = Some(Shown { page, column, set });
        self.notify_tab(tab_id, cx);
    }

    /// A click on a shape: its row becomes the grid's selection (the cell of the geometry column), and the
    /// grid scrolls to it for when it is shown again.
    fn map_select_row(&mut self, tab_id: u64, row: usize, cx: &mut Context<Self>) {
        let Some(column) = self.map_column(tab_id) else { return };
        let display = {
            let visible = &self.view(tab_id).grid_ui.visible_columns;
            if visible.is_empty() {
                Some(column.source)
            } else {
                visible.iter().position(|source| *source == column.source)
            }
        }
        .unwrap_or(0);
        if row >= self.grid(tab_id).row_count() {
            return;
        }
        self.select_grid_cell(tab_id, CellPosition { row, column: display });
        self.view(tab_id).grid_scroll.scroll_to_item(row, gpui::ScrollStrategy::Center);
        self.notify_tab(tab_id, cx);
    }

    /// The Map presentation: a strip (the column, when more than one holds geometry) above the map.
    pub(in crate::app) fn render_map_pane(&mut self, tab_id: u64, _cx: &mut Context<Self>) -> Div {
        let state = &self.view(tab_id).map;
        let map = state.view.clone();
        let select = state.select.as_ref().map(|(select, ..)| select.clone());
        let column = self.map_column(tab_id);
        let strip = div()
            .id(("map-settings", tab_id))
            .debug_selector(|| "map-settings".into())
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(12.0))
            .h(px(36.0))
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme::border())
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("map.column")))
            .child(match select {
                Some(select) => div()
                    .debug_selector(|| "map-column".into())
                    .w(px(200.0))
                    .child(
                        Select::new(&select)
                            .id(("map-column-select", tab_id))
                            .with_size(Size::Small)
                            .search_placeholder(t!("map.search_columns"))
                            .menu_width(px(240.0)),
                    )
                    .into_any_element(),
                None => div()
                    .debug_selector(|| "map-column".into())
                    .text_size(px(12.0))
                    .text_color(theme::text())
                    .child(column.map(|column| column.name).unwrap_or_default())
                    .into_any_element(),
            });
        div()
            .debug_selector(|| "map-pane".into())
            .size_full()
            .flex()
            .flex_col()
            .child(strip)
            .child(div().flex_1().min_h_0().w_full().children(map))
    }
}
