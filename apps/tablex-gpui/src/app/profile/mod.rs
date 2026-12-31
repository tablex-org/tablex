//! Column Profile: what is in each column of a table or view, read from the server. "Profile Table…" in the menu of a table or view (and
//! in the command palette) and "Profile Column" in the menu of a column header of a table's data tab open a tab.
//!
//! * `sql`: the read-only SELECTs per dialect (one column at a time, on the table or on a sample of it), no GPUI and no driver;
//! * `model`: a column's numbers, the histogram and the text that is copied as Markdown or CSV;
//! * `run`: the profile on a session of its own, cancellable, off the UI thread, each column sent as it is done;
//! * `view`: the tab: the columns as a virtual list, the selected column's numbers, values and histogram.
//!
//! The sessions are the ones Find Data opens (a second session of the connection, read-only where the server has it, never a SQL tab's),
//! with the server's own statement limit set to `sql::STATEMENT_SECS`. Nothing but SELECTs the app writes itself is ever sent.

pub(in crate::app) mod model;
pub(in crate::app) mod run;
pub(in crate::app) mod sql;
mod view;
mod live;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::object_actions::ObjectKind;
use super::*;
pub(in crate::app) use view::ProfileView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// The entity of each Column Profile tab.
pub(in crate::app) type ProfileViews = HashMap<u64, Entity<ProfileView>>;

/// What a profile is of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct ProfileTarget {
    pub(in crate::app) connection: String,
    pub(in crate::app) database: String,
    pub(in crate::app) schema: String,
    pub(in crate::app) table: String,
    pub(in crate::app) kind: ConnectionKind,
    /// A table (not a view): the engines that sample by page can.
    pub(in crate::app) is_table: bool,
}

impl AppRoot {
    /// The table, view or materialized view a navigator row stands for, when it can be profiled (a SQL connection whose driver
    /// describes tables).
    pub(in crate::app) fn profile_target_of(&self, id: &NavigatorNodeId) -> Option<ProfileTarget> {
        let NavigatorNodeId::Object { connection, database, schema, object } = id else { return None };
        // N/A on Spanner for now: a profile reads the whole table (billed) with functions written for a kind's one dialect.
        // N/A on BigQuery for now: a profile is several queries, each billed, and its functions are not written for GoogleSQL.
        if !self.find_data_supported(connection) || !self.compares_structure(connection) {
            return None;
        }
        let kind = self.saved_connections.iter().find(|saved| saved.matches_id(connection))?.kind;
        let object_kind = ObjectKind::of(self.navigator.object_kind(id))?;
        Some(ProfileTarget { connection: connection.clone(), database: database.clone(), schema: schema.clone(), table: object.clone(), kind, is_table: object_kind == ObjectKind::Table })
    }

    /// The table a data tab shows, when it can be profiled.
    pub(in crate::app) fn profile_target_of_tab(&self, tab_id: u64) -> Option<ProfileTarget> {
        let tab = self.workspace.tab(tab_id).filter(|tab| tab.kind == TabKind::Query && tab.query_mode.is_table_data() && !tab.connection_id.is_empty() && !tab.collection.is_empty())?;
        let schema = tab.schema.clone().unwrap_or_else(|| self.default_schema_of_database(&tab.connection_id, &tab.database));
        self.profile_target_of(&NavigatorNodeId::Object { connection: tab.connection_id.clone(), database: tab.database.clone(), schema, object: tab.collection.clone() })
    }

    /// A tab for `target` (nothing is read yet); `only`: just that column.
    pub(in crate::app) fn create_profile_tab(&mut self, target: ProfileTarget, only: Option<String>, cx: &mut Context<Self>) -> Entity<ProfileView> {
        let title = match &only {
            Some(column) => t!("profile.tab_title_column", table = target.table.clone(), column = column.clone()).into_owned(),
            None => t!("profile.tab_title", name = target.table.clone()).into_owned(),
        };
        let schema = Some(target.schema.as_str()).filter(|schema| !schema.is_empty());
        let tab_id = self.workspace.open_profile_tab(&target.connection, &target.database, schema, &target.table, &title);
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| ProfileView::new(root, tab_id, target, only, cx));
        self.profiles.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        self.notify_chrome(cx);
        cx.notify();
        view
    }

    /// "Profile Table…" and "Profile Column": a tab for `target` that starts reading at once.
    pub(in crate::app) fn open_profile(&mut self, target: ProfileTarget, only: Option<String>, cx: &mut Context<Self>) {
        if !self.find_data_connected(&target.connection) {
            self.sidebar.notice = Some(t!("profile.open_first").into_owned());
            return cx.notify();
        }
        let source = self.find_data_source(&target.connection);
        let view = self.create_profile_tab(target, only, cx);
        view.update(cx, |view, cx| view.start_with(source, false, cx));
    }

    /// The command palette's: the table or view selected in the navigator, else the one of the active data tab.
    pub(in crate::app) fn open_profile_from_context(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let from_tree = self.navigator.selected().and_then(|id| self.profile_target_of(id));
        let from_tab = || self.workspace.active_tab().and_then(|tab| self.profile_target_of_tab(tab.id));
        match from_tree.or_else(from_tab) {
            Some(target) => self.open_profile(target, None, cx),
            None => {
                self.sidebar.notice = Some(t!("profile.pick_table").into_owned());
                cx.notify();
            }
        }
    }

    /// "Profile Column" in the header menu of the data tab `tab_id`: the column shown at `display_column`.
    pub(in crate::app) fn profile_column_of_tab(&mut self, tab_id: u64, display_column: usize, cx: &mut Context<Self>) {
        let Some(target) = self.profile_target_of_tab(tab_id) else { return };
        let Some(source) = self.source_column_for_display(tab_id, display_column) else { return };
        let Some(name) = self.grid(tab_id).column_name(source).map(str::to_owned) else { return };
        self.open_profile(target, Some(name), cx);
    }
}
