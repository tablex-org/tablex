//! Build Query: a SELECT drawn instead of written. "Build Query…" in the menu of a table or view (it starts with that table), of a schema or
//! database (an empty canvas) and in the command palette opens a tab with three areas.
//!
//! * the canvas: boxes of tables (added by dragging from the navigator or with Add Table…, which is the Go to Object dialog picking a
//!   table of the connection), a checkbox per column, the joins between them (found from foreign keys, drawn by hand from a column to
//!   a column, their kind picked from the menu of the line);
//! * the design grid: one row per ticked column with its alias, aggregate, sort, sort order, filter and whether it is output; plus the
//!   DISTINCT and LIMIT switches;
//! * the generated SQL, read-only and rewritten at every change; Run shows the rows in the tab's own result area, Open in SQL Editor
//!   copies the SQL into a new SQL tab.
//!
//! The drawing goes one way: SQL is written from it and never read back into it.
//!
//! * `model`: the boxes, joins and grid rows and what changes them (no GPUI);
//! * `sql`: the statement per dialect (no GPUI);
//! * `view`, `canvas`, `grid`, `render`: the tab, on the ER diagram's layout, routes and line painter.

mod canvas;
mod grid;
pub(in crate::app) mod model;
mod render;
pub(in crate::app) mod sql;
mod view;

use gpui::{Context, WeakEntity, Window};

use super::data_transfer::Namespace;
use super::results::diagram::layout::DiagramPoint;
use super::results::diagram::model::TableRef;
use super::*;
use model::Engine;
pub(in crate::app) use view::{QueryBuilderView, QueryBuilderViews};

impl AppRoot {
    /// The connection is SQL, one of the engines the builder writes for, and its driver describes tables.
    pub(in crate::app) fn query_builder_supported(&self, connection: &str) -> bool {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| Engine::of(saved.kind).is_some()) && self.schema_compare_supported(connection)
    }

    fn query_builder_connected(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection)
    }

    /// What a navigator row starts the builder with: a table, view or materialized view (that table on the canvas), a schema or a
    /// database that is one (an empty canvas that adds tables of it).
    pub(in crate::app) fn query_builder_start_of(&self, id: &NavigatorNodeId) -> Option<(Namespace, Option<String>)> {
        match id {
            NavigatorNodeId::Object { connection, database, schema, object } => {
                object_actions::ObjectKind::of(self.navigator.object_kind(id))?;
                self.query_builder_supported(connection).then(|| (Namespace { connection: connection.clone(), database: database.clone(), schema: schema.clone() }, Some(object.clone())))
            }
            _ => self.find_data_namespace_of(id).filter(|namespace| self.query_builder_supported(&namespace.connection)).map(|namespace| (namespace, None)),
        }
    }

    /// Build Query…: a tab on `namespace`, with `table` on the canvas when given.
    pub(in crate::app) fn open_query_builder(&mut self, namespace: Namespace, table: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.query_builder_supported(&namespace.connection) {
            self.sidebar.notice = Some(t!("query_builder.not_supported").into_owned());
            return cx.notify();
        }
        if !self.query_builder_connected(&namespace.connection) {
            self.sidebar.notice = Some(t!("query_builder.open_first").into_owned());
            return cx.notify();
        }
        let Some(kind) = self.saved_connections.iter().find(|saved| saved.matches_id(&namespace.connection)).map(|saved| saved.kind) else { return };
        let schema = Some(namespace.schema.as_str()).filter(|schema| !schema.is_empty());
        let tab_id = self.workspace.open_query_builder_tab(&namespace.connection, &namespace.database, schema, &t!("query_builder.tab_title"));
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| QueryBuilderView::new(root, tab_id, namespace.clone(), kind, window, cx));
        self.query_builders.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        if let Some(table) = table {
            let table = TableRef { database: namespace.database.clone(), schema: schema.map(str::to_owned), table };
            // After this update ends: the view reads the table through the app.
            window.defer(cx, move |_, cx| view.update(cx, |view, cx| view.add_table(table, None, cx)));
        }
        self.notify_chrome(cx);
        cx.notify();
    }

    /// The command palette's: the row selected in the navigator, else the schema of the active tab.
    pub(in crate::app) fn open_query_builder_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.query_builder_start_of(id));
        let from_tab = || {
            let tab = self.workspace.active_tab().filter(|tab| !tab.connection_id.is_empty() && !tab.database.is_empty())?;
            let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
            let namespace = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema };
            self.query_builder_supported(&namespace.connection).then_some((namespace, None))
        };
        match from_tree.or_else(from_tab) {
            Some((namespace, table)) => self.open_query_builder(namespace, table, window, cx),
            None => {
                self.sidebar.notice = Some(t!("query_builder.pick_schema").into_owned());
                cx.notify();
            }
        }
    }

    /// Reads the columns and keys of `table` for the builder `view` (which gets them in `table_described`).
    pub(in crate::app) fn query_builder_describe(&mut self, connection: &str, view: WeakEntity<QueryBuilderView>, table: TableRef, at: Option<DiagramPoint>, cx: &mut Context<Self>) {
        let key = crate::properties_model::PropertiesKey {
            connection: connection.to_owned(),
            database: table.database.clone(),
            schema: table.schema.clone().unwrap_or_default(),
            object: table.table.clone(),
            session: self.driver_runtime.connection_ids.get(connection).copied().unwrap_or(0),
        };
        self.describe_table(key, cx, move |_, result, cx| {
            // A failure that is known at once comes back inside the view's own update: hand it over after that.
            cx.defer(move |cx| {
                let _ = view.update(cx, |view, cx| view.table_described(table, at, result, cx));
            });
        });
    }

    /// Run: the tab's own result area takes the rows. The statement goes the way a typed one does: a read-only connection and a
    /// Production one are asked first, and it is kept in the history.
    pub(in crate::app) fn query_builder_run(&mut self, tab_id: u64, sql: String, cx: &mut Context<Self>) {
        if let Some(tab) = self.workspace.tab_mut(tab_id) {
            tab.sql = sql.clone();
        }
        self.run_typed_sql(tab_id, sql, true, cx);
        cx.notify();
    }

    /// Open in SQL Editor: a new SQL tab on the same connection and schema holds the statement.
    pub(in crate::app) fn query_builder_to_editor(&mut self, namespace: &Namespace, sql: String, cx: &mut Context<Self>) {
        let metadata = TabMetadata {
            connection_id: namespace.connection.clone(),
            database: namespace.database.clone(),
            schema: Some(namespace.schema.clone()).filter(|schema| !schema.is_empty()),
            ..Default::default()
        };
        let tab = self.workspace.open_query_tab_with_metadata("Query", metadata);
        if let Some(tab) = self.workspace.tab_mut(tab) {
            tab.sql = sql;
        }
        self.notify_chrome(cx);
        cx.notify();
    }

    /// Add Table… chose `node`: a table or view of the builder's connection goes on its canvas.
    pub(in crate::app) fn query_builder_add_node(&mut self, tab_id: u64, node: &NavigatorNodeId, cx: &mut Context<Self>) {
        let Some(view) = self.query_builders.get(&tab_id).cloned() else { return };
        let connection = view.read(cx).namespace.connection.clone();
        match node {
            NavigatorNodeId::Object { connection: chosen, database, schema, object } if *chosen == connection => {
                let table = TableRef { database: database.clone(), schema: Some(schema.clone()).filter(|schema| !schema.is_empty()), table: object.clone() };
                self.activate_tab_ui(tab_id, cx);
                // After this update ends: the view reads the table through the app.
                cx.defer(move |cx| view.update(cx, |view, cx| view.add_table(table, None, cx)));
            }
            _ => {
                self.sidebar.notice = Some(t!("query_builder.pick_table").into_owned());
                cx.notify();
            }
        }
    }
}
