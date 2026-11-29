//! Schema Compare: two schemas (of one connection, or of two of the same kind; MySQL and MariaDB also compare with each other) read
//! on sessions of their own, the objects that differ listed by status, and a script that makes the target like the source.
//!
//! * `read`: the two sides read off the UI thread (dedicated sessions, cancel between calls, "N of M tables");
//! * `view`: the tab: options, target, the list, the source and target DDL side by side, the script and its actions;
//! * the diff and the script themselves are `sql_ddl::compare` (no GPUI).
//!
//! Nothing runs by itself. Preview script only writes the text; Execute hands the checked changes to the structure editor's review
//! dialog (a dedicated session, a transaction where the server has transactional DDL, the connection's read-only and Production
//! gates, the confirmation of destructive changes); Open in editor, Copy and Save to file only hand the text over.

pub(super) mod read;
mod view;
#[cfg(test)]
mod live;
#[cfg(feature = "ui-scenarios")]
mod scenario;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::data_transfer::{Namespace, TargetConnection};
use super::*;
use crate::connections::ConnectionKind;
#[cfg(test)]
pub(in crate::app) use read::{InjectedReader, SchemaReader};
use read::ReaderSource;
pub(in crate::app) use view::SchemaCompareView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// The entity of each Schema Compare tab.
pub(in crate::app) type SchemaCompareViews = HashMap<u64, Entity<SchemaCompareView>>;

/// Two kinds compare when they are the same, or MySQL and MariaDB.
pub(in crate::app) fn comparable_kinds(a: ConnectionKind, b: ConnectionKind) -> bool {
    a == b || matches!((a, b), (ConnectionKind::Mysql, ConnectionKind::Mariadb) | (ConnectionKind::Mariadb, ConnectionKind::Mysql))
}

/// Why `source` and `target` cannot be compared, if they cannot. A SQLite statement cannot name an attached database here, so two
/// schemas of one SQLite connection would run on the wrong one.
pub(in crate::app) fn compare_refusal(source: &Namespace, source_kind: ConnectionKind, target: &Namespace, target_kind: ConnectionKind) -> Option<String> {
    if !comparable_kinds(source_kind, target_kind) {
        return Some(t!("schema_compare.err_kind").into_owned());
    }
    (source_kind == ConnectionKind::Sqlite && source.connection == target.connection)
        .then(|| t!("schema_compare.err_sqlite").into_owned())
}

impl AppRoot {
    fn schema_compare_kind(&self, connection: &str) -> Option<ConnectionKind> {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| saved.kind)
    }

    /// The connection has a SQL dialect and its driver describes tables.
    pub(in crate::app) fn schema_compare_supported(&self, connection: &str) -> bool {
        let Some(saved) = self.saved_connections.iter().find(|saved| saved.matches_id(connection)) else { return false };
        crate::sql_ddl::dialect_for(saved.kind).is_some()
            && self.driver_capabilities(connection, saved.kind.driver_id()).is_none_or(|capabilities| capabilities.has(engine_driver_api::Capability::MetadataTableProperties))
    }

    fn schema_compare_connected(&self, connection: &str) -> bool {
        self.scenario_ui.service.is_some() || self.driver_runtime.sessions.contains_key(connection)
    }

    /// The open connections a schema of `source`'s kind can be compared with.
    pub(in crate::app) fn schema_compare_targets(&self, source: &Namespace) -> Vec<TargetConnection> {
        let Some(kind) = self.schema_compare_kind(&source.connection) else { return Vec::new() };
        self.transfer_connections().into_iter().filter(|connection| comparable_kinds(kind, connection.kind) && self.schema_compare_supported(&connection.id)).collect()
    }

    /// The schemas of `connection` the navigator has loaded, without the source itself.
    pub(in crate::app) fn schema_compare_namespaces(&self, connection: &str, source: &Namespace) -> Vec<Namespace> {
        let empty = Namespace { connection: connection.to_owned(), database: String::new(), schema: String::new() };
        let mut namespaces = self.transfer_namespaces(connection, &empty);
        namespaces.retain(|namespace| namespace != source);
        // See `compare_refusal`.
        if self.schema_compare_kind(connection) == Some(ConnectionKind::Sqlite) && connection == source.connection {
            namespaces.clear();
        }
        namespaces
    }

    /// The schema (or database) a navigator row stands for; `None` for a row that is not one, or a connection that cannot compare.
    pub(in crate::app) fn schema_compare_namespace_of(&self, id: &NavigatorNodeId) -> Option<Namespace> {
        let namespace = match id {
            NavigatorNodeId::Schema { connection, database, schema } => Namespace { connection: connection.clone(), database: database.clone(), schema: schema.clone() },
            // A database is a schema of its own where the engine has no schema level.
            NavigatorNodeId::Database { connection, database } => {
                let kind = self.schema_compare_kind(connection)?;
                if !matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse | ConnectionKind::Sqlite) {
                    return None;
                }
                Namespace { connection: connection.clone(), database: database.clone(), schema: self.default_schema_of_database(connection, database) }
            }
            _ => return None,
        };
        self.schema_compare_supported(&namespace.connection).then_some(namespace)
    }

    /// The two schemas "Compare Schemas" compares: `id` and the other one of exactly two selected schemas.
    pub(in crate::app) fn schema_compare_pair(&self, id: &NavigatorNodeId) -> Option<(Namespace, Namespace)> {
        let selected = self.navigator.selection_in_visible_order();
        if selected.len() != 2 || !selected.contains(id) {
            return None;
        }
        let (a, b) = (self.schema_compare_namespace_of(&selected[0])?, self.schema_compare_namespace_of(&selected[1])?);
        let (kind_a, kind_b) = (self.schema_compare_kind(&a.connection)?, self.schema_compare_kind(&b.connection)?);
        compare_refusal(&a, kind_a, &b, kind_b).is_none().then_some((a, b))
    }

    fn schema_compare_reader(&self, namespace: &Namespace) -> Result<ReaderSource, String> {
        if !self.schema_compare_connected(&namespace.connection) {
            return Err(t!("schema_compare.err_closed").into_owned());
        }
        #[cfg(test)]
        if let Some(make) = &self.schema_compare_injected {
            return Ok(ReaderSource::Injected(std::sync::Arc::clone(make)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(&namespace.connection)).cloned().ok_or_else(|| t!("schema_compare.err_gone").into_owned())?;
        self.secondary_session_spec(&saved, &namespace.connection).map(|spec| ReaderSource::Driver(Box::new(spec)))
    }

    /// "Compare Schema With…" and friends: a tab for `source`, with `target` chosen when it is known.
    pub(in crate::app) fn open_schema_compare(&mut self, source: Namespace, target: Option<Namespace>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source_kind) = self.schema_compare_kind(&source.connection).filter(|_| self.schema_compare_supported(&source.connection)) else {
            self.sidebar.notice = Some(t!("schema_compare.notice_sql_only").into_owned());
            return cx.notify();
        };
        if !self.schema_compare_connected(&source.connection) {
            self.sidebar.notice = Some(t!("schema_compare.notice_open_first").into_owned());
            return cx.notify();
        }
        let connections = self.schema_compare_targets(&source);
        // A picked target that cannot be compared (see `compare_refusal`) is told so and left out.
        let refusal = target.as_ref().and_then(|target| self.schema_compare_kind(&target.connection).and_then(|kind| compare_refusal(&source, source_kind, target, kind)));
        let target = match refusal {
            Some(refusal) => {
                self.sidebar.notice = Some(refusal);
                None
            }
            None => target,
        };
        // The default target: the given one, else the first other connection, else another schema of this one.
        let target = target.filter(|target| connections.iter().any(|connection| connection.id == target.connection)).or_else(|| {
            let other = connections.iter().find(|connection| connection.id != source.connection).or_else(|| connections.first())?;
            self.schema_compare_namespaces(&other.id, &source).into_iter().next()
        });
        let mut namespaces = target.as_ref().map(|target| self.schema_compare_namespaces(&target.connection, &source)).unwrap_or_default();
        // A target that was picked is always one of the options, loaded in the navigator or not.
        if let Some(target) = target.as_ref().filter(|target| !namespaces.contains(target)) {
            namespaces.insert(0, target.clone());
        }
        let title = t!("schema_compare.title", name = source.label()).into_owned();
        let tab_id = self.workspace.open_schema_compare_tab(&source.connection, &title);
        let name = self.saved_connections.iter().find(|saved| saved.matches_id(&source.connection)).map_or(String::new(), |saved| saved.name.clone());
        let options = self.schema_compare_options;
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| view::SchemaCompareView::new(root, tab_id, source, source_kind, name, connections, namespaces, target, options, window, cx));
        self.schema_compares.insert(tab_id, view);
        self.activate_tab_ui(tab_id, cx);
        self.notify_chrome(cx);
        cx.notify();
    }

    /// A new SQL tab on `target` with `script` in it, not run.
    pub(in crate::app) fn open_schema_compare_script(&mut self, target: &Namespace, script: String, cx: &mut Context<Self>) {
        let id = if target.schema.is_empty() {
            NavigatorNodeId::Database { connection: target.connection.clone(), database: target.database.clone() }
        } else {
            NavigatorNodeId::Schema { connection: target.connection.clone(), database: target.database.clone(), schema: target.schema.clone() }
        };
        if self.open_new_query_for_node(&id, cx) {
            if let Some(tab) = self.workspace.active_tab_mut() {
                tab.sql = script;
            }
            cx.notify();
        }
    }

    /// The command palette's: the schema selected in the navigator, else the one of the active tab.
    pub(in crate::app) fn open_schema_compare_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.schema_compare_namespace_of(&id));
        let from_tab = || {
            let tab = self.workspace.active_tab().filter(|tab| !tab.connection_id.is_empty() && !tab.database.is_empty())?;
            let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
            let namespace = Namespace { connection: tab.connection_id.clone(), database: tab.database.clone(), schema };
            self.schema_compare_supported(&namespace.connection).then_some(namespace)
        };
        match from_tree.or_else(from_tab) {
            Some(source) => self.open_schema_compare(source, None, window, cx),
            None => {
                self.sidebar.notice = Some(t!("schema_compare.notice_select").into_owned());
                cx.notify();
            }
        }
    }

    /// A compare tab's own options, remembered for the next one.
    pub(in crate::app) fn remember_schema_compare_options(&mut self, options: crate::sql_ddl::compare::CompareOptions) {
        self.schema_compare_options = options;
    }
}
