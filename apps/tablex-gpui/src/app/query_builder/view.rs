//! The Query Builder tab: the canvas of tables, the design grid, the generated SQL and the results of a run.
//!
//! One `QueryBuilderView` entity per tab owns the [`Builder`] (what the query is) and the canvas state (positions, pan and zoom,
//! drags); `canvas` draws the boxes and joins with the ER diagram's layout, routes and line painter, `grid` draws the design grid.
//! Handlers only change the builder: the next render makes the row editors that are missing, drops the ones that went, and shows
//! the new SQL, so none of them needs a window.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{Bounds, Context, Entity, SharedString, Subscription, WeakEntity, Window};
use gpui_component::input::InputEvent;
use gpui_component::select::{SelectEvent, SelectState};
use gpui_component::IndexPath;

use super::super::data_transfer::Namespace;
use super::super::results::diagram::layout::{AttributeMode, DiagramLayout, DiagramPoint, DiagramRect, Metrics, RoutedRelation, Viewport};
use super::super::results::diagram::model::{DiagramEntity, DiagramGraph, DiagramRelation, EntityId, RelationOrigin, TableRef};
use super::super::results::diagram::view::METRICS;
use super::super::*;
use super::model::{Aggregate, Builder, Engine, JoinKind, Row, SortDir};
use super::sql::{generate, Problem};
use crate::catalog::TableProperties;

/// Width of the checkbox slot at the left of a column row (diagram units).
pub(super) const GUTTER: f32 = 22.0;
/// Width of the remove slot at the right of a box header (diagram units).
pub(super) const CLOSE: f32 = 24.0;
/// The limit a switched-on LIMIT starts with.
const DEFAULT_LIMIT: &str = "1000";

/// The geometry of a box: the diagram's, with a slot for the checkbox in every row.
pub(super) const BUILDER_METRICS: Metrics = Metrics { row_chrome: METRICS.row_chrome + GUTTER, ..METRICS };

pub(super) type SelectEntity = Entity<SelectState<Vec<SharedString>>>;

/// The editors of one design grid row; made when the row appears, dropped when it goes.
pub(super) struct RowEditor {
    pub(super) id: u64,
    pub(super) alias: Entity<InputState>,
    pub(super) filter: Entity<InputState>,
    pub(super) order: Entity<InputState>,
    pub(super) aggregate: SelectEntity,
    pub(super) sort: SelectEntity,
    _subscriptions: Vec<Subscription>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Drag {
    Pan { last: gpui::Point<gpui::Pixels> },
    Box { index: usize, last: gpui::Point<gpui::Pixels> },
    /// From a column row to a column of another box: a join by hand.
    Link { table: usize, column: usize, pointer: gpui::Point<gpui::Pixels> },
}

pub(in crate::app) struct QueryBuilderView {
    pub(super) root: WeakEntity<AppRoot>,
    pub(super) tab_id: u64,
    pub(super) namespace: Namespace,
    pub(super) kind: ConnectionKind,
    pub(super) engine: Engine,
    pub(super) builder: Builder,
    /// What is known of the tables read so far, so a second box of one table asks nothing.
    cache: HashMap<TableRef, Arc<TableProperties>>,
    /// Tables being read.
    pub(super) loading: usize,
    pub(super) error: Option<String>,
    // ---- the canvas ----
    pub(super) graph: Arc<DiagramGraph>,
    pub(super) layout: DiagramLayout,
    /// `pinned[i]`: the user placed box `i` (dropped it, dragged it); a new layout leaves it where it is.
    pub(super) pinned: Vec<bool>,
    pub(super) routes: Arc<Vec<RoutedRelation>>,
    pub(super) viewport: Viewport,
    pub(super) area: Rc<Cell<Bounds<gpui::Pixels>>>,
    /// Fit the boxes as soon as the area is measured; kept on until the user pans, zooms or moves a box.
    pub(super) needs_fit: bool,
    pub(super) auto_fit: bool,
    /// The size of the area the last fit was made for: another one fits again while `auto_fit` holds.
    pub(super) fitted_size: gpui::Size<gpui::Pixels>,
    pub(super) drag: Option<Drag>,
    pub(super) hover_row: Option<(usize, usize)>,
    pub(super) selected_box: Option<usize>,
    /// Index into `builder.joins` (and `graph.relations`).
    pub(super) selected_join: Option<usize>,
    pub(super) focus_handle: gpui::FocusHandle,
    // ---- the grid, the SQL, the run ----
    pub(super) editors: Vec<RowEditor>,
    pub(super) limit_on: bool,
    pub(super) limit_input: Entity<InputState>,
    pub(super) sql: Result<String, Problem>,
    sql_editor: Entity<EditorState>,
    /// The text the SQL editor shows (`None`: nothing yet).
    shown_sql: Option<String>,
    pub(super) ran: bool,
    _subscriptions: Vec<Subscription>,
}

/// The entity of each Query Builder tab.
pub(in crate::app) type QueryBuilderViews = HashMap<u64, Entity<QueryBuilderView>>;

/// The graph the ER diagram's layout and painter work on: a box is an entity, a join a relation from `a` to `b` (dashed when drawn by hand).
fn build_graph(builder: &Builder) -> DiagramGraph {
    let entities: Vec<DiagramEntity> = builder
        .boxes
        .iter()
        .map(|b| DiagramEntity::from_properties(b.table.clone(), b.alias.clone(), &b.properties, &[], false))
        .collect();
    let at = |entity: usize, column: &str| entities[entity].columns.iter().position(|c| c.name == column);
    let relations = builder
        .joins
        .iter()
        .map(|join| DiagramRelation {
            name: String::new(),
            child: EntityId(join.a),
            child_columns: join.pairs.iter().filter_map(|(column, _)| at(join.a, column)).collect(),
            parent: EntityId(join.b),
            parent_columns: join.pairs.iter().filter_map(|(_, column)| at(join.b, column)).collect(),
            optional: false,
            unique: false,
            origin: if join.manual { RelationOrigin::Logical(0) } else { RelationOrigin::Declared },
        })
        .collect();
    DiagramGraph { entities, relations, external_relations: 0 }
}

pub(super) fn aggregate_label(aggregate: Aggregate) -> SharedString {
    match aggregate {
        Aggregate::None => t!("query_builder.none").into_owned().into(),
        Aggregate::Count => "COUNT".into(),
        Aggregate::CountDistinct => "COUNT DISTINCT".into(),
        Aggregate::Sum => "SUM".into(),
        Aggregate::Avg => "AVG".into(),
        Aggregate::Min => "MIN".into(),
        Aggregate::Max => "MAX".into(),
    }
}

pub(super) fn sort_label(sort: SortDir) -> SharedString {
    match sort {
        SortDir::None => t!("query_builder.none").into_owned().into(),
        SortDir::Asc => t!("query_builder.asc").into_owned().into(),
        SortDir::Desc => t!("query_builder.desc").into_owned().into(),
    }
}

fn input(placeholder: String, value: &str, window: &mut Window, cx: &mut Context<QueryBuilderView>) -> Entity<InputState> {
    let value = value.to_owned();
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

impl QueryBuilderView {
    pub(in crate::app) fn new(root: WeakEntity<AppRoot>, tab_id: u64, namespace: Namespace, kind: ConnectionKind, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let limit_input = input(String::new(), DEFAULT_LIMIT, window, cx);
        let sql_editor = cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(false).soft_wrap(true));
        let subscriptions = vec![cx.subscribe_in(&limit_input, window, |this: &mut Self, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.sync_limit(cx);
            }
        })];
        let mut view = Self {
            root,
            tab_id,
            namespace,
            kind,
            engine: Engine::of(kind).unwrap_or(Engine::Postgres),
            builder: Builder::default(),
            cache: HashMap::new(),
            loading: 0,
            error: None,
            graph: Arc::default(),
            layout: DiagramLayout::default(),
            pinned: Vec::new(),
            routes: Arc::default(),
            viewport: Viewport { origin: DiagramPoint::default(), zoom: 1.0, min_zoom: Viewport::MIN_ZOOM },
            area: Rc::default(),
            needs_fit: true,
            auto_fit: true,
            fitted_size: Default::default(),
            drag: None,
            hover_row: None,
            selected_box: None,
            selected_join: None,
            focus_handle: cx.focus_handle(),
            editors: Vec::new(),
            limit_on: false,
            limit_input,
            sql: Err(Problem::NoColumns),
            sql_editor,
            shown_sql: None,
            ran: false,
            _subscriptions: subscriptions,
        };
        view.refresh_sql();
        view
    }

    // ---- the tables --------------------------------------------------------------------------------------------

    /// Puts `table` on the canvas (at `at`, in diagram space, when given): from the cache, or after it is read.
    pub(in crate::app) fn add_table(&mut self, table: TableRef, at: Option<DiagramPoint>, cx: &mut Context<Self>) {
        if let Some(properties) = self.cache.get(&table).cloned() {
            return self.place(table, properties, at, cx);
        }
        self.loading += 1;
        self.error = None;
        let view = cx.entity().downgrade();
        let connection = self.namespace.connection.clone();
        let _ = self.root.update(cx, |root, cx| root.query_builder_describe(&connection, view, table, at, cx));
        cx.notify();
    }

    /// The columns of a table came back.
    pub(in crate::app) fn table_described(&mut self, table: TableRef, at: Option<DiagramPoint>, result: Result<TableProperties, String>, cx: &mut Context<Self>) {
        self.loading = self.loading.saturating_sub(1);
        match result {
            Ok(properties) => {
                let properties = Arc::new(properties);
                self.cache.insert(table.clone(), properties.clone());
                self.place(table, properties, at, cx);
            }
            Err(error) => {
                self.error = Some(t!("query_builder.read_failed", table = table.table, error = error).into_owned());
                cx.notify();
            }
        }
    }

    /// A new box: where it was dropped, or in the diagram's layered layout (tables a foreign key joins sit side by side, parents to the
    /// right). A box the user placed (dropped, dragged) keeps its place; the others follow the layout.
    fn place(&mut self, table: TableRef, properties: Arc<TableProperties>, at: Option<DiagramPoint>, cx: &mut Context<Self>) {
        let index = self.builder.add_table(table, properties);
        let graph = build_graph(&self.builder);
        let size = DiagramLayout::auto_schema(&graph, AttributeMode::All, &BUILDER_METRICS).rects[index];
        let rect = match at {
            Some(at) => DiagramRect { x: at.x - size.width / 2.0, y: at.y - METRICS.header_height / 2.0, ..size },
            None => size,
        };
        self.layout.rects.push(rect);
        self.pinned.push(at.is_some());
        self.relayout(&graph);
        self.graph_changed();
        self.selected_box = Some(index);
        self.selected_join = None;
        self.needs_fit |= self.auto_fit;
        cx.notify();
    }

    pub(super) fn remove_box(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.builder.boxes.len() {
            return;
        }
        self.builder.remove_table(index);
        self.layout.rects.remove(index);
        self.pinned.remove(index);
        let graph = build_graph(&self.builder);
        self.relayout(&graph);
        self.graph_changed();
        self.selected_box = None;
        self.selected_join = None;
        self.hover_row = None;
        cx.notify();
    }

    /// The boxes the user did not place take the automatic layout again; the others stay.
    fn relayout(&mut self, graph: &DiagramGraph) {
        self.layout.reflow(graph, AttributeMode::All, &BUILDER_METRICS, true, &self.pinned);
    }

    /// Rebuilds what is drawn from the builder after the boxes or joins changed, and the SQL.
    pub(super) fn graph_changed(&mut self) {
        self.graph = Arc::new(build_graph(&self.builder));
        self.routes = Arc::new(self.layout.route(&self.graph, AttributeMode::All, &METRICS));
        self.refresh_sql();
    }

    pub(super) fn refresh_sql(&mut self) {
        self.sql = generate(&self.builder, self.kind);
    }

    // ---- the columns -------------------------------------------------------------------------------------------

    pub(super) fn toggle_column(&mut self, table: usize, column: &str, cx: &mut Context<Self>) {
        self.builder.toggle_column(table, column);
        self.refresh_sql();
        cx.notify();
    }

    /// Applies `edit` to the row `id` and writes the SQL again.
    pub(super) fn edit_row(&mut self, id: u64, edit: impl FnOnce(&mut Row), cx: &mut Context<Self>) {
        if let Some(row) = self.builder.rows.iter_mut().find(|row| row.id == id) {
            edit(row);
        }
        self.refresh_sql();
        cx.notify();
    }

    pub(super) fn remove_row(&mut self, id: u64, cx: &mut Context<Self>) {
        self.builder.rows.retain(|row| row.id != id);
        self.refresh_sql();
        cx.notify();
    }

    // ---- joins -------------------------------------------------------------------------------------------------

    pub(super) fn set_join_kind(&mut self, join: usize, kind: JoinKind, cx: &mut Context<Self>) {
        self.builder.set_join_kind(join, kind);
        self.refresh_sql();
        cx.notify();
    }

    pub(super) fn remove_join(&mut self, join: usize, cx: &mut Context<Self>) {
        self.builder.remove_join(join);
        self.selected_join = None;
        self.graph_changed();
        cx.notify();
    }

    /// A join by hand from a column of box `a` to a column of box `b`.
    pub(super) fn link(&mut self, a: usize, a_column: usize, b: usize, b_column: usize, cx: &mut Context<Self>) {
        let (Some(a_name), Some(b_name)) = (
            self.graph.entities.get(a).and_then(|e| e.columns.get(a_column)).map(|c| c.name.clone()),
            self.graph.entities.get(b).and_then(|e| e.columns.get(b_column)).map(|c| c.name.clone()),
        ) else {
            return;
        };
        if let Some(join) = self.builder.add_join(a, &a_name, b, &b_name) {
            self.graph_changed();
            self.selected_join = Some(join);
            self.selected_box = None;
        }
        cx.notify();
    }

    // ---- distinct, limit ---------------------------------------------------------------------------------------

    pub(super) fn set_distinct(&mut self, on: bool, cx: &mut Context<Self>) {
        self.builder.distinct = on;
        self.refresh_sql();
        cx.notify();
    }

    pub(super) fn set_limit_on(&mut self, on: bool, cx: &mut Context<Self>) {
        self.limit_on = on;
        self.sync_limit(cx);
    }

    /// The limit follows the switch and the number in the field; a field that is not a positive number means no limit.
    fn sync_limit(&mut self, cx: &mut Context<Self>) {
        let text = self.limit_input.read(cx).value().to_string();
        self.builder.limit = self.limit_on.then(|| text.trim().parse::<u64>().ok().filter(|limit| *limit > 0)).flatten();
        self.refresh_sql();
        cx.notify();
    }

    // ---- run, copy, editor -------------------------------------------------------------------------------------

    pub(super) fn run(&mut self, cx: &mut Context<Self>) {
        let Ok(sql) = self.sql.clone() else { return };
        self.ran = true;
        let tab_id = self.tab_id;
        let _ = self.root.update(cx, |root, cx| root.query_builder_run(tab_id, sql, cx));
        cx.notify();
    }

    pub(super) fn open_in_editor(&mut self, cx: &mut Context<Self>) {
        let Ok(sql) = self.sql.clone() else { return };
        let namespace = self.namespace.clone();
        let _ = self.root.update(cx, |root, cx| root.query_builder_to_editor(&namespace, sql, cx));
    }

    pub(super) fn copy_sql(&mut self, cx: &mut Context<Self>) {
        if let Ok(sql) = &self.sql {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(sql.clone()));
        }
    }

    // ---- what render keeps in line -----------------------------------------------------------------------------

    /// Makes the editors of the rows that have none and drops those of rows that are gone.
    pub(super) fn sync_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editors.retain(|editor| self.builder.rows.iter().any(|row| row.id == editor.id));
        let missing: Vec<Row> = self.builder.rows.iter().filter(|row| !self.editors.iter().any(|editor| editor.id == row.id)).cloned().collect();
        for row in missing {
            let editor = Self::row_editor(&row, window, cx);
            self.editors.push(editor);
        }
    }

    fn row_editor(row: &Row, window: &mut Window, cx: &mut Context<Self>) -> RowEditor {
        let id = row.id;
        let alias = input(t!("query_builder.alias_hint").into_owned(), &row.alias, window, cx);
        let filter = input(t!("query_builder.filter_hint").into_owned(), &row.filter, window, cx);
        let order = input("#".to_owned(), &row.sort_order.map(|order| order.to_string()).unwrap_or_default(), window, cx);
        let labels = |count: usize, label: &dyn Fn(usize) -> SharedString| -> Vec<SharedString> { (0..count).map(label).collect() };
        let aggregate_items = labels(Aggregate::ALL.len(), &|at| aggregate_label(Aggregate::ALL[at]));
        let sort_items = labels(SortDir::ALL.len(), &|at| sort_label(SortDir::ALL[at]));
        let aggregate_at = Aggregate::ALL.iter().position(|a| *a == row.aggregate).unwrap_or(0);
        let sort_at = SortDir::ALL.iter().position(|s| *s == row.sort).unwrap_or(0);
        let aggregate = cx.new(|cx| SelectState::new(aggregate_items, Some(IndexPath::default().row(aggregate_at)), window, cx));
        let sort = cx.new(|cx| SelectState::new(sort_items, Some(IndexPath::default().row(sort_at)), window, cx));
        let text = |state: &Entity<InputState>, cx: &gpui::App| state.read(cx).value().to_string();
        let subscriptions = vec![
            cx.subscribe_in(&alias, window, move |this: &mut Self, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = text(state, cx);
                    this.edit_row(id, |row| row.alias = value, cx);
                }
            }),
            cx.subscribe_in(&filter, window, move |this: &mut Self, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = text(state, cx);
                    this.edit_row(id, |row| row.filter = value, cx);
                }
            }),
            cx.subscribe_in(&order, window, move |this: &mut Self, state, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = text(state, cx).trim().parse::<u32>().ok();
                    this.edit_row(id, |row| row.sort_order = value, cx);
                }
            }),
            cx.subscribe_in(&aggregate, window, move |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, _, cx| {
                if matches!(event, SelectEvent::Confirm(Some(_))) {
                    let at = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                    let aggregate = Aggregate::ALL.get(at).copied().unwrap_or_default();
                    this.edit_row(id, |row| row.aggregate = aggregate, cx);
                }
            }),
            cx.subscribe_in(&sort, window, move |this: &mut Self, select, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if !matches!(event, SelectEvent::Confirm(Some(_))) {
                    return;
                }
                let at = select.read(cx).selected_index(cx).map_or(0, |index| index.row);
                let sort = SortDir::ALL.get(at).copied().unwrap_or_default();
                let Some(position) = this.builder.rows.iter().position(|row| row.id == id) else { return };
                this.builder.set_sort(position, sort);
                // A row that starts sorting is numbered: the field shows it.
                let number = this.builder.rows[position].sort_order.map(|order| order.to_string()).unwrap_or_default();
                if let Some(editor) = this.editors.iter().find(|editor| editor.id == id) {
                    editor.order.update(cx, |state, cx| state.set_value(number, window, cx));
                }
                this.refresh_sql();
                cx.notify();
            }),
        ];
        RowEditor { id, alias, filter, order, aggregate, sort, _subscriptions: subscriptions }
    }

    /// The SQL editor shows what the builder wrote.
    pub(super) fn sync_sql_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(sql) = &self.sql else { return };
        if self.shown_sql.as_ref() != Some(sql) {
            let text = sql.clone();
            self.shown_sql = Some(text.clone());
            self.sql_editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        }
    }

    pub(super) fn sql_editor(&self) -> &Entity<EditorState> {
        &self.sql_editor
    }
}

/// What the visual sweep does to a builder: the model is changed and the editors are made to show it (the editors themselves change the
/// model, so a render never writes the model into them).
#[cfg(all(test, feature = "bench"))]
impl QueryBuilderView {
    /// A table with these columns and keys on the canvas, as if it had been read.
    pub(in crate::app) fn place_for_test(&mut self, table: TableRef, properties: Arc<TableProperties>, cx: &mut Context<Self>) {
        self.place(table, properties, None, cx);
    }

    pub(in crate::app) fn tick_for_test(&mut self, table: usize, column: &str, cx: &mut Context<Self>) {
        self.toggle_column(table, column, cx);
    }

    /// Changes grid row `at` the way the editors do.
    pub(in crate::app) fn edit_row_for_test(&mut self, at: usize, edit: impl FnOnce(&mut Row), cx: &mut Context<Self>) {
        let id = self.builder.rows[at].id;
        self.edit_row(id, edit, cx);
    }

    pub(in crate::app) fn sort_for_test(&mut self, at: usize, sort: SortDir, cx: &mut Context<Self>) {
        self.builder.set_sort(at, sort);
        self.refresh_sql();
        cx.notify();
    }

    pub(in crate::app) fn join_for_test(&mut self, join: usize, kind: Option<JoinKind>, cx: &mut Context<Self>) {
        if let Some(kind) = kind {
            self.set_join_kind(join, kind, cx);
        }
        self.selected_join = Some(join);
        self.selected_box = None;
        cx.notify();
    }

    /// Makes the editors show the rows after the model was changed behind their back (a capture does that; the editors themselves
    /// change the model, so a render never writes the model into them).
    pub(in crate::app) fn show_rows_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_rows(window, cx);
        for row in &self.builder.rows {
            let Some(editor) = self.editors.iter().find(|editor| editor.id == row.id) else { continue };
            for (state, text) in [(&editor.alias, &row.alias), (&editor.filter, &row.filter)] {
                let text = text.clone();
                state.update(cx, |state, cx| state.set_value(text, window, cx));
            }
            let order = row.sort_order.map(|order| order.to_string()).unwrap_or_default();
            editor.order.update(cx, |state, cx| state.set_value(order, window, cx));
            let aggregate_at = Aggregate::ALL.iter().position(|a| *a == row.aggregate).unwrap_or(0);
            let sort_at = SortDir::ALL.iter().position(|s| *s == row.sort).unwrap_or(0);
            editor.aggregate.update(cx, |select, cx| select.set_selected_index(Some(IndexPath::default().row(aggregate_at)), window, cx));
            editor.sort.update(cx, |select, cx| select.set_selected_index(Some(IndexPath::default().row(sort_at)), window, cx));
        }
    }

    /// The Run button was pressed and the rows are in the tab's grid (a capture puts them there).
    pub(in crate::app) fn mark_ran_for_test(&mut self, cx: &mut Context<Self>) {
        self.ran = true;
        cx.notify();
    }
}

/// Test helpers: what the interaction tests read and do.
#[cfg(test)]
impl QueryBuilderView {
    /// A table read from the connection, as Add Table… and a drop from the navigator do.
    pub(in crate::app) fn add_table_for_test(&mut self, table: TableRef, cx: &mut Context<Self>) {
        self.add_table(table, None, cx);
    }

    pub(in crate::app) fn builder(&self) -> &Builder {
        &self.builder
    }

    pub(in crate::app) fn sql_text(&self) -> Result<String, Problem> {
        self.sql.clone()
    }

    pub(in crate::app) fn loading(&self) -> bool {
        self.loading > 0
    }

    pub(in crate::app) fn error(&self) -> Option<String> {
        self.error.clone()
    }

    pub(in crate::app) fn selected_join(&self) -> Option<usize> {
        self.selected_join
    }

    /// The position of `column` among the columns the box `table` draws (the primary key comes first).
    pub(in crate::app) fn column_at(&self, table: usize, column: &str) -> Option<usize> {
        self.graph.entities.get(table)?.columns.iter().position(|c| c.name == column)
    }

    pub(in crate::app) fn column_name(&self, table: usize, at: usize) -> String {
        self.graph.entities[table].columns[at].name.clone()
    }

    /// The `(aggregate, sort)` the Selects of grid row `at` show.
    pub(in crate::app) fn selects_at(&self, at: usize, cx: &gpui::App) -> (Option<usize>, Option<usize>) {
        let editor = &self.editors[at];
        (editor.aggregate.read(cx).selected_index(cx).map(|i| i.row), editor.sort.read(cx).selected_index(cx).map(|i| i.row))
    }

    pub(in crate::app) fn order_text(&self, at: usize, cx: &gpui::App) -> String {
        self.editors[at].order.read(cx).value().to_string()
    }

    pub(in crate::app) fn zoom(&self) -> f32 {
        self.viewport.zoom
    }

    pub(in crate::app) fn box_rect(&self, index: usize) -> DiagramRect {
        self.layout.rects[index]
    }
}
