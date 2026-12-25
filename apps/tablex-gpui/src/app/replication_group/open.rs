//! Auto-open: a replication action that names a closed connection opens it first, the
//! way the sidebar's own loads do ([`super::super::navigator_ui`]'s
//! `ensure_connected_then_load`), then runs once the connection answers.
//!
//! The central page keeps the deferred action and the connections still missing; this
//! module only fans the connect lifecycle out to it. The fan-out is deferred
//! (`cx.defer`): the connect-success update holds the root, and the page reads the root
//! back when its action runs. A connect that fails terminally tells the waiting page
//! why, the same place the source tabs are told ([`super::super::source_tab`]).

use gpui::Context;

use super::super::AppRoot;

/// The closed connections among `connections`, each opened through the root — the
/// session only, no tab — and returned. The house pattern: the sidebar's own loads
/// connect first, then read (`ensure_connected_then_load`).
pub(in crate::app) fn open_closed<T>(root: &gpui::WeakEntity<AppRoot>, connections: &[String], cx: &mut Context<T>) -> Vec<String> {
    let closed: Vec<String> = connections
        .iter()
        .filter(|connection| !root.read_with(cx, |root, _| root.replication_connected(connection)).unwrap_or(false))
        .cloned()
        .collect();
    for connection in &closed {
        let _ = root.update(cx, |root, cx| root.ensure_connected(connection.clone(), None, cx));
    }
    closed
}

impl AppRoot {
    /// A connection came up: the central page waiting on it runs its deferred action
    /// once none of its connections are missing any more.
    pub(in crate::app) fn replication_connection_came_up(&mut self, connection: &str, cx: &mut Context<Self>) {
        let connection = connection.to_owned();
        let groups = self.replication_groups.view.clone();
        cx.defer(move |cx| {
            if let Some(view) = groups {
                let _ = view.update(cx, |view, cx| view.connection_came_up(&connection, cx));
            }
        });
    }

    /// A connect attempt failed terminally: the page waiting on that connection stops
    /// waiting and shows why.
    pub(in crate::app) fn replication_connect_failed(&mut self, connection: &str, message: &str, cx: &mut Context<Self>) {
        let connection = connection.to_owned();
        let message = message.to_owned();
        let groups = self.replication_groups.view.clone();
        cx.defer(move |cx| {
            if let Some(view) = groups {
                let _ = view.update(cx, |view, cx| view.connection_failed(&connection, &message, cx));
            }
        });
    }
}
