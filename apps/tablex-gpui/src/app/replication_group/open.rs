//! Auto-open: a replication action that names a closed connection opens it first, the
//! way the sidebar's own loads do ([`super::super::navigator_ui`]'s
//! `ensure_connected_then_load`), then runs once the connection answers.
//!
//! The central page keeps the deferred action and the connections still missing; this
//! module only fans the connect lifecycle out to it. The fan-out is deferred
//! (`cx.defer`): the connect-success update holds the root, and the page reads the root
//! back when its action runs. A connect that fails terminally tells the waiting page
//! why, the same place the source tabs are told ([`super::super::source_tab`]).

use std::collections::HashSet;

use gpui::Context;

use super::super::AppRoot;
use super::groups::{DeletedReplicationResume, GroupsView};
use super::model::{PendingAction, Target};
use super::scan::{ScanAction, DISCOVERY_DRAFT_ID};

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

impl GroupsView {
    /// Reconciles live health and discovery state after saved connections are deleted.
    /// The caller reloads stored rows first and defers the returned actions until its
    /// own update ends, so a resumed open cannot re-enter the root recursively.
    pub(in crate::app) fn connections_deleted(
        &mut self,
        deleted: &HashSet<String>,
        targets: Vec<Target>,
        cx: &mut Context<Self>,
    ) -> DeletedReplicationResume {
        let mut resume = DeletedReplicationResume::default();
        self.targets = targets;
        self.health_failures.retain(|connection, _| !deleted.contains(connection));
        let selected_has_members = self.selected_row().is_some_and(|row| !row.body.nodes.is_empty());

        if self.health_connections.iter().any(|connection| deleted.contains(connection)) {
            self.stop_health();
            self.check_queued = false;
            resume.health = selected_has_members;
        }
        let health_wait_done = self.pending.as_mut().is_some_and(|(_, waiting)| {
            waiting.retain(|connection| !deleted.contains(connection));
            waiting.is_empty()
        });
        if health_wait_done {
            let action = self.pending.take().map(|(action, _)| action);
            if matches!(action, Some(PendingAction::CheckNow)) && selected_has_members {
                resume.health = true;
            }
        }

        let seed_deleted = self
            .live
            .as_ref()
            .is_some_and(|live| deleted.contains(&live.scan.seed.connection_id));
        if seed_deleted {
            self.clear_discovery();
            if self.selected.as_deref() == Some(DISCOVERY_DRAFT_ID) {
                self.selected = self.rows.first().map(|row| row.id.clone());
            }
            resume.sidebar = true;
        } else if self.live.is_some() {
            let assignment_deleted = self.live.as_ref().is_some_and(|live| {
                live.assignment.as_ref().is_some_and(|key| {
                    live.scan.node(key).and_then(|node| node.binding.as_ref()).is_some_and(|binding| {
                        deleted.contains(&binding.connection_id)
                    })
                })
            });
            if self.scan_busy && assignment_deleted {
                self.stop_scan();
            }
            let failures_before = self.live.as_ref().map_or(0, |live| live.failures.len());
            let changed = self.live.as_mut().is_some_and(|live| {
                let changed = live.scan.unbind_deleted(deleted);
                live.failures.retain(|connection, _| !deleted.contains(connection));
                if live.assignment.as_ref().is_some_and(|key| {
                    live.scan.node(key).and_then(|node| node.binding.as_ref()).is_none()
                }) {
                    live.assignment = None;
                }
                live.remote_selects.retain(|key, _| live.scan.node(key).is_some());
                changed || assignment_deleted || live.failures.len() != failures_before
            });
            resume.sidebar = changed;

            let scan_wait_done = self.scan_pending.as_mut().is_some_and(|(_, waiting)| {
                waiting.retain(|connection| !deleted.contains(connection));
                waiting.is_empty()
            });
            if scan_wait_done {
                let action = self.scan_pending.take().map(|(action, _)| action);
                let valid = match action {
                    Some(ScanAction::Seed) => self.live.is_some(),
                    Some(ScanAction::Assigned) => {
                        self.live.as_ref().is_some_and(|live| live.assignment.is_some())
                    }
                    None => false,
                };
                if valid {
                    resume.discovery = action;
                }
            }
        }
        cx.notify();
        resume
    }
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
