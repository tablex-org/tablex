//! Data Compare: the rows of a table on one connection set against the rows of a table on another (or the same), the differences
//! listed by key and a script that makes the target like the source.
//!
//! * `core`: how values compare, the merge and partition walks over pages, the script (no GPUI, tested with pages in memory);
//! * `read`: the catalog of a side and the statement its rows are read with;
//! * `run`: the sessions of a run (dedicated, read-only) and the choice between the walks;
//! * `view`: the tab: the two tables, the options, the differences in a virtualised grid, the script and its actions.
//!
//! Both sides are only ever read. Nothing is written by the compare: Execute hands the checked rows, as statements, to the structure
//! editor's review dialog (a dedicated session, a transaction, the connection's read-only and Production gates, a confirmation of
//! deletes); Open in editor, Copy and Save to file only hand the text over.

pub(in crate::app) mod core;
#[cfg(test)]
mod live;
mod read;
pub(in crate::app) mod run;
mod view;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::data_transfer::{Namespace, TargetConnection};
use super::*;
use crate::connections::ConnectionKind;
pub(in crate::app) use read::Access;
#[cfg(test)]
pub(in crate::app) use read::{Catalog, TableInfo};
pub(in crate::app) use view::DataCompareView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// The entity of each Data Compare tab.
pub(in crate::app) type DataCompareViews = HashMap<u64, Entity<DataCompareView>>;

/// What a compare tab remembers for the next one.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(in crate::app) struct RememberedOptions {
    pub(in crate::app) mode: run::Mode,
    pub(in crate::app) guard_updates: bool,
}

/// Test double: where Data Compare tabs get their catalogs and their pages from.
#[cfg(test)]
pub(in crate::app) struct InjectedFeeds {
    pub(in crate::app) catalog: Box<CatalogOf>,
    pub(in crate::app) feed: Box<FeedOf>,
}

#[cfg(test)]
type CatalogOf = dyn Fn(&Namespace) -> Box<dyn read::Catalog> + Send + Sync;
#[cfg(test)]
type FeedOf = dyn Fn(&Namespace, &str) -> Box<dyn super::data_transfer::reader::PageFeed + Send> + Send + Sync;

/// What a connection's settings say about comparing it.
pub(super) struct CompareGate {
    /// The compare is confirmed first (Production, or a connection that confirms executions).
    pub(super) confirm: bool,
    /// "Production · shop": the connection as the question names it.
    pub(super) subject: String,
}

impl AppRoot {
    /// A SQL connection whose driver describes tables, other than ClickHouse (its key is a sorting key: several rows can share it).
    pub(in crate::app) fn data_compare_supported(&self, connection: &str) -> bool {
        self.schema_compare_supported(connection) && self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| saved.kind != ConnectionKind::Clickhouse)
    }

    fn data_compare_connected(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection)
    }

    /// The open connections that can be compared.
    pub(in crate::app) fn data_compare_connections(&self) -> Vec<TargetConnection> {
        self.transfer_connections().into_iter().filter(|connection| self.data_compare_supported(&connection.id)).collect()
    }

    /// The schemas of `connection` the navigator has loaded, `current` included.
    pub(in crate::app) fn data_compare_namespaces(&self, connection: &str, current: &Namespace) -> Vec<Namespace> {
        self.transfer_namespaces(connection, current)
    }

    pub(super) fn data_compare_gate(&self, connection: &str) -> CompareGate {
        let effective = self.effective_for(connection);
        let production = effective.connection_type.as_ref().is_some_and(|ty| ty.is_production());
        CompareGate { confirm: effective.confirm_execute || production, subject: self.connection_subject(connection, &effective) }
    }

    /// Where the sessions of `connection` come from: a second session of it (never a SQL tab's), set to read only where the driver can.
    pub(super) fn data_compare_access(&self, connection: &str) -> Result<Access, String> {
        if !self.data_compare_connected(connection) {
            return Err(t!("data_compare.closed").into_owned());
        }
        #[cfg(test)]
        if let Some(injected) = &self.data_compare_injected {
            return Ok(Access::Injected(std::sync::Arc::clone(injected)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).cloned().ok_or_else(|| t!("data_compare.gone").into_owned())?;
        let read_only = self.driver_capabilities(connection, saved.kind.driver_id()).is_some_and(|capabilities| capabilities.has(engine_driver_api::Capability::QueryReadOnly));
        self.secondary_session_spec(&saved, connection).map(|spec| Access::Driver { spec: Box::new(spec), read_only, kind: saved.kind })
    }

    /// The table a navigator row stands for, when it can be compared.
    pub(in crate::app) fn data_compare_table_of(&self, id: &NavigatorNodeId) -> Option<(Namespace, String)> {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else { return None };
        if !matches!(self.navigator.object_kind(id), Some(crate::navigator::KindOfObject::Table) | None) || !self.data_compare_supported(connection) {
            return None;
        }
        Some((Namespace { connection: connection.clone(), database: database.clone(), schema: schema.clone() }, object.clone()))
    }

    /// "Compare Data…": a tab for `table` of `source`, its target chosen from the open connections.
    pub(in crate::app) fn open_data_compare(&mut self, source: Namespace, table: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.data_compare_supported(&source.connection) {
            self.sidebar.notice = Some(t!("data_compare.not_supported").into_owned());
            return cx.notify();
        }
        if !self.data_compare_connected(&source.connection) {
            self.sidebar.notice = Some(t!("data_compare.open_first").into_owned());
            return cx.notify();
        }
        let Some(source_kind) = self.saved_connections.iter().find(|saved| saved.matches_id(&source.connection)).map(|saved| saved.kind) else { return };
        let connections = self.data_compare_connections();
        let connection_name = connections.iter().find(|connection| connection.id == source.connection).map(|connection| connection.name.to_string()).unwrap_or_default();
        let title = t!("data_compare.tab_title", name = table.clone()).into_owned();
        let tab_id = self.workspace.open_data_compare_tab(&source.connection, &title);
        let options = self.data_compare_options;
        let (source_connection, source_namespace) = (source.connection.clone(), source.clone());
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| view::DataCompareView::new(root, tab_id, source, table, source_kind, connection_name, connections, options, window, cx));
        self.data_compares.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        let (source_access, target_access) = (self.data_compare_access(&source_connection), self.data_compare_access(&source_connection));
        let namespaces = self.data_compare_namespaces(&source_connection, &source_namespace);
        view.update(cx, |view, cx| view.start(source_access, target_access, namespaces, window, cx));
        self.notify_chrome(cx);
        cx.notify();
    }

    /// The command palette's: the table selected in the navigator, else the table of the active table tab.
    pub(in crate::app) fn open_data_compare_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.data_compare_table_of(id));
        let from_tab = || {
            let tab = self.workspace.active_tab().filter(|tab| tab.query_mode.is_table_data() && !tab.connection_id.is_empty() && !tab.collection.is_empty())?;
            let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
            let namespace = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema };
            self.data_compare_supported(&namespace.connection).then(|| (namespace, tab.collection.clone()))
        };
        match from_tree.or_else(from_tab) {
            Some((namespace, table)) => self.open_data_compare(namespace, table, window, cx),
            None => {
                self.sidebar.notice = Some(t!("data_compare.pick_table").into_owned());
                cx.notify();
            }
        }
    }

    /// A tab's own options, remembered for the next one.
    pub(in crate::app) fn remember_data_compare_options(&mut self, options: RememberedOptions) {
        self.data_compare_options = options;
    }
}
