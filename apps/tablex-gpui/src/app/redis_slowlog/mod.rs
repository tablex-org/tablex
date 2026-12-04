//! Redis Slowlog: the commands the server logged for being slower than its threshold. "Redis Slowlog" in a Redis database's menu, in the
//! connection's menu and in the command palette opens one tab per connection.
//!
//! * `view`: the tab: the table, the count and refresh choices, the selected entry, and Reset Slowlog;
//! * the session it reads through is `redis_session`'s: a second one of the connection, off the UI thread.
//!
//! Safety. Reading is harmless. Reset Slowlog deletes what the server logged, so it goes through a dialog that says how many entries,
//! a read-only connection cannot do it, and a Production connection (or one that confirms executions) wants its explicit confirmation
//! ticked first, the same gates as the Process List's.

mod view;

use std::collections::HashMap;

use gpui::{Context, Entity, Window};

use super::*;
use engine_driver_api::Capability;
pub(in crate::app) use view::SlowlogView;
#[cfg(test)]
pub(in crate::app) use view::Snapshot;

/// The entity of each Slowlog tab.
pub(in crate::app) type SlowlogViews = HashMap<u64, Entity<SlowlogView>>;

impl AppRoot {
    /// "Redis Slowlog" of a connection: its tab (one per connection), read from the server.
    pub(in crate::app) fn open_redis_slowlog(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.redis_panels_supported(connection) {
            self.sidebar.notice = Some(t!("redis.select_a_redis_connection").into_owned());
            return cx.notify();
        }
        if !self.redis_panel_connected(connection) {
            self.sidebar.notice = Some(t!("redis.open_the_connection_first").into_owned());
            return cx.notify();
        }
        let existing = self.workspace.tabs().iter().find(|tab| tab.kind == TabKind::RedisSlowlog && tab.connection_id == connection).map(|tab| tab.id);
        if let Some(tab_id) = existing {
            return self.activate_tab_ui(tab_id, cx);
        }
        let tab_id = self.workspace.open_redis_panel_tab(TabKind::RedisSlowlog, connection, tstatic!("redis.slowlog"));
        let root = cx.entity().downgrade();
        let connection_id = connection.to_owned();
        let driver = self.redis_panel_driver(connection, Capability::QueryRedisSlowlog);
        let view = cx.new(|cx| SlowlogView::new(root, tab_id, connection_id.clone(), window, cx));
        self.redis_slowlogs.insert(tab_id, view.clone());
        self.activate_tab_ui(tab_id, cx);
        let source = self.redis_panel_source(&connection_id, Capability::QueryRedisSlowlog);
        view.update(cx, |view, cx| view.start(source, driver, cx));
        cx.notify();
    }

    /// The command palette's.
    pub(in crate::app) fn open_redis_slowlog_from_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(connection) = self.redis_panel_connection_from_context(cx) {
            self.open_redis_slowlog(&connection, window, cx);
        }
    }

    pub(super) fn redis_slowlog_views_of(&self, connection: &str) -> Vec<Entity<SlowlogView>> {
        self.workspace
            .tabs()
            .iter()
            .filter(|tab| tab.kind == TabKind::RedisSlowlog && tab.connection_id == connection)
            .filter_map(|tab| self.redis_slowlogs.get(&tab.id).cloned())
            .collect()
    }

    /// The tab is the one shown in a pane.
    pub(super) fn redis_panel_shown(&self, tab_id: u64) -> bool {
        self.workspace.panes().panes().any(|pane| pane.active() == Some(tab_id))
    }
}
