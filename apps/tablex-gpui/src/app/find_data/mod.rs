//! Find Data: a value searched for in all the tables of a schema, the hits grouped by table. "Find Data…" in a schema's (or a
//! database's) menu and "Find Data in Database" in the command palette open a tab.
//!
//! * `sql`: the read-only SELECT per table and dialect, the columns searched, and the highlight (no GPUI, no driver);
//! * `run`: the search on sessions of its own (two lanes, one on a Production connection), cancel, the per-table timeout;
//! * `view`: the tab: the form, the progress, the hits as a virtual list, Copy SQL.
//!
//! Nothing but SELECTs the app writes itself is ever sent, and on a Production connection (or one that confirms executions) the
//! search is confirmed first. Double-clicking a hit opens its table in a data tab filtered to that row: the primary key, else the
//! value of the cell that matched. A table whose tab already has a filter is opened in a new tab, so the user's filter stays.

pub(in crate::app) mod run;
pub(in crate::app) mod sql;
mod view;
#[cfg(test)]
mod live;
#[cfg(feature = "ui-scenarios")]
mod scenario;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::data_transfer::Namespace;
use super::results::sql_table::SqlField;
use super::*;
use run::FindSource;
#[cfg(test)]
pub(in crate::app) use run::{FindSession, InjectedFind, SearchFail};
pub(in crate::app) use view::FindDataView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// The entity of each Find Data tab.
pub(in crate::app) type FindDataViews = HashMap<u64, Entity<FindDataView>>;

/// What a connection's settings say about searching it.
pub(super) struct FindGate {
    /// The search is confirmed first (Production, or a connection that confirms executions).
    pub(super) confirm: bool,
    /// A Production type: searched one table at a time.
    pub(super) production: bool,
    /// "Production · shop": the connection as the question names it.
    pub(super) subject: String,
}

impl AppRoot {
    /// The connection has a SQL dialect and its driver describes tables (MongoDB and Redis are not offered).
    pub(in crate::app) fn find_data_supported(&self, connection: &str) -> bool {
        self.schema_compare_supported(connection)
    }

    pub(in crate::app) fn find_data_connected(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection)
    }

    /// The schema (or database) a navigator row stands for, when it can be searched.
    pub(in crate::app) fn find_data_namespace_of(&self, id: &NavigatorNodeId) -> Option<Namespace> {
        self.schema_compare_namespace_of(id)
    }

    /// The open connections that can be searched.
    pub(in crate::app) fn find_data_connections(&self) -> Vec<super::data_transfer::TargetConnection> {
        self.transfer_connections().into_iter().filter(|connection| self.find_data_supported(&connection.id)).collect()
    }

    /// The schemas of `connection` the navigator has loaded.
    pub(in crate::app) fn find_data_namespaces(&self, connection: &str) -> Vec<Namespace> {
        let empty = Namespace { connection: connection.to_owned(), database: String::new(), schema: String::new() };
        self.transfer_namespaces(connection, &empty)
    }

    pub(super) fn find_data_gate(&self, connection: &str) -> FindGate {
        let effective = self.effective_for(connection);
        let production = effective.connection_type.as_ref().is_some_and(|ty| ty.is_production());
        FindGate { confirm: effective.confirm_execute || production, production, subject: self.connection_subject(connection, &effective) }
    }

    /// Where a session of the search comes from: a second session of the connection (never a SQL tab's).
    pub(super) fn find_data_source(&self, connection: &str) -> Result<FindSource, String> {
        if !self.find_data_connected(connection) {
            return Err(t!("find_data.closed").into_owned());
        }
        #[cfg(test)]
        if let Some(make) = &self.find_data_injected {
            return Ok(FindSource::Injected(std::sync::Arc::clone(make)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or("This connection no longer exists.")?;
        self.secondary_session_spec(&saved, connection).map(|spec| FindSource::Driver(Box::new(spec)))
    }

    /// "Find Data…": a tab for `namespace`, its tables read.
    pub(in crate::app) fn open_find_data(&mut self, namespace: Namespace, window: &mut Window, cx: &mut Context<Self>) {
        if !self.find_data_supported(&namespace.connection) {
            self.sidebar.notice = Some(t!("find_data.not_supported").into_owned());
            return cx.notify();
        }
        if !self.find_data_connected(&namespace.connection) {
            self.sidebar.notice = Some(t!("find_data.open_first").into_owned());
            return cx.notify();
        }
        let connections = self.find_data_connections();
        let Some(connection) = connections.iter().position(|connection| connection.id == namespace.connection) else { return };
        let mut namespaces = self.transfer_namespaces(&namespace.connection, &namespace);
        if !namespaces.contains(&namespace) {
            namespaces.insert(0, namespace.clone());
        }
        let at = namespaces.iter().position(|candidate| *candidate == namespace);
        let title = t!("find_data.tab_title", name = connections[connection].name.to_string()).into_owned();
        let tab_id = self.workspace.open_find_data_tab(&namespace.connection, &title);
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| FindDataView::new(root, tab_id, connections, connection, namespaces, at, window, cx));
        self.find_datas.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        let source = self.find_data_source(&namespace.connection);
        view.update(cx, |view, cx| view.load_tables_from(source, cx));
        self.notify_chrome(cx);
        cx.notify();
    }

    /// The command palette's: the schema selected in the navigator, else the one of the active tab.
    pub(in crate::app) fn open_find_data_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.find_data_namespace_of(id));
        let from_tab = || {
            let tab = self.workspace.active_tab().filter(|tab| !tab.connection_id.is_empty() && !tab.database.is_empty())?;
            let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
            let namespace = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema };
            self.find_data_supported(&namespace.connection).then_some(namespace)
        };
        match from_tree.or_else(from_tab) {
            Some(namespace) => self.open_find_data(namespace, window, cx),
            None => {
                self.sidebar.notice = Some(t!("find_data.pick_schema").into_owned());
                cx.notify();
            }
        }
    }

    /// A hit was opened: its table in a data tab filtered by `filter`. The table's own tab is used when it has no filter (and nothing
    /// staged), or already has this one; otherwise a new tab opens, and what the user typed stays.
    pub(in crate::app) fn open_found_row(&mut self, namespace: &Namespace, table: &str, filter: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (connection, database, schema) = (namespace.connection.as_str(), namespace.database.as_str(), namespace.schema.as_str());
        let is_table = |tab: &Tab| {
            tab.kind == TabKind::Query
                && tab.query_mode.is_table_data()
                && tab.connection_id == connection
                && tab.database == database
                && tab.schema.as_deref() == Some(schema)
                && tab.collection == table
        };
        let free = self
            .workspace
            .tabs()
            .iter()
            .find(|tab| {
                is_table(tab)
                    && ((tab.applied_where.trim().is_empty() && tab.table_where.trim().is_empty() && !self.workspace.tab_has_staged_changes(tab.id)) || (tab.applied_where == filter && tab.table_where == filter))
            })
            .map(|tab| tab.id);
        let tab_id = match free {
            Some(id) => {
                self.workspace.activate_tab(id);
                id
            }
            None => {
                let id = self.workspace.open_query_tab_with_metadata(
                    table,
                    TabMetadata {
                        connection_id: connection.into(),
                        database: database.into(),
                        schema: Some(schema.into()),
                        collection: table.into(),
                        query_mode: Some(QueryMode::SqlTable),
                        ..Default::default()
                    },
                );
                let dialect = self.sql_dialect_for_connection(connection).unwrap_or(crate::sql_table::SqlDialect::POSTGRES);
                let base = crate::sql_table::base_select(dialect, Some(schema), table).unwrap_or_default();
                if let Some(tab) = self.workspace.tab_mut(id) {
                    tab.sql = base;
                }
                id
            }
        };
        if self.sessions.is_connected(connection) {
            self.load_table_structure(tab_id, connection, database.to_owned(), schema.to_owned(), table.to_owned(), cx);
        }
        self.write_sql_table_field(tab_id, SqlField::Where, filter, window, cx);
        self.rerun_sql_table(tab_id, SqlField::Where, filter, cx);
        self.notify_chrome(cx);
    }
}
