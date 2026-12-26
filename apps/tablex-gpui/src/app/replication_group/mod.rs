//! Replication groups: a set of saved connections that replicate to each other (a
//! PostgreSQL logical-replication mesh, say), stored once and then watched as one.
//!
//! * `model`: the group as data — nodes, topology, conflict policy — and the versioned
//!   JSON body [`engine_storage::replication`] stores. No window, no session, no statement.
//! * `checks`: the read-only health checks, as constant SQL and pure parsers over the
//!   rows they return.
//! * `discover`: auto-detection of the replication links between saved connections, as
//!   constant SQL and pure matching. A detection proposes; a person confirms.
//! * `groups`: the singleton central topology and the transient discovery draft that
//!   finds a mesh around a seeded connection and saves it as a named cluster.
//! * `clusters`: the sidebar's non-exclusive cluster references, membership actions and
//!   lazy publication/subscription rows.
//! * `map`: the polygon status map — node boxes on a circle, one bowed arc per directed
//!   pair, colored from the last recorded check (a saved group) or drawn muted from the
//!   live detection (the discovery draft).
//! * `monitor`: the scheduled health run of a saved group, recorded in its history.
//!
//! Later branches add the setup plan, its execution and the scheduled compares, each
//! through the app's existing gates; nothing here changes a server.

use std::collections::BTreeSet;

use gpui::{Context, Window};

use super::*;
use crate::connections::ConnectionKind;
use engine_connect::tool_endpoint::ToolEndpoint;

pub(in crate::app) mod checks;
pub(in crate::app) mod clusters;
pub(in crate::app) mod discover;
pub(in crate::app) mod model;
pub(in crate::app) mod monitor;
mod groups;
mod map;
mod open;

pub(in crate::app) use groups::ReplicationGroupsUi;
#[cfg(test)]
pub(in crate::app) use groups::DISCOVERY_DRAFT_ID;
pub(in crate::app) use model::Target;

impl AppRoot {
    /// The saved PostgreSQL connections a discovery can read. A connection whose URI
    /// does not name a database cannot be a node and is left out.
    pub(in crate::app) fn replication_targets(&self) -> Vec<Target> {
        self.saved_connections
            .iter()
            .filter(|saved| saved.kind == ConnectionKind::Postgres && !saved.disabled)
            .filter_map(|saved| {
                let endpoint = ToolEndpoint::parse(ConnectionKind::Postgres, &saved.uri).ok()?;
                Some(Target {
                    connection_id: saved.id.to_string(),
                    name: saved.name.clone(),
                    user: endpoint.user.clone().unwrap_or_default(),
                    database: endpoint.database,
                    host: if endpoint.host.is_empty() { None } else { Some(endpoint.host) },
                    port: endpoint.port,
                })
            })
            .collect()
    }

    /// The stored members when discovery was started from a named cluster or one of
    /// its rows. Scoping the candidate list to these ids keeps the other credential
    /// variants of the same servers out of that named mesh's refresh.
    pub(in crate::app) fn replication_discovery_members(&self) -> Option<BTreeSet<String>> {
        let selected = self.navigator.selected()?;
        let cluster = match selected {
            NavigatorNodeId::Cluster { id } => id,
            NavigatorNodeId::ClusterConnection { cluster, .. }
            | NavigatorNodeId::ClusterPublication { cluster, .. }
            | NavigatorNodeId::ClusterLink { cluster, .. } => cluster,
            _ => return None,
        };
        self.navigator.cluster(cluster).map(|cluster| {
            cluster
                .members
                .iter()
                .map(|member| member.connection_id.clone())
                .collect()
        })
    }

    /// The exact credential variant a new discovery should read. A selected cluster
    /// uses its stored member; another selected row uses its owning connection. The
    /// first target is only a fallback when the sidebar has no usable selection.
    pub(in crate::app) fn replication_discovery_seed(&self) -> Option<String> {
        let targets = self.replication_targets();
        let selected = self.navigator.selected().cloned();
        let seed = match &selected {
            Some(NavigatorNodeId::Cluster { id }) => self
                .navigator
                .cluster(id)
                .and_then(|cluster| cluster.members.first())
                .map(|member| member.connection_id.clone()),
            Some(id) => super::navigator_ui::row_connection_id(id).map(str::to_owned),
            None => None,
        };
        seed.filter(|id| targets.iter().any(|target| target.connection_id == *id))
            .or_else(|| targets.first().map(|target| target.connection_id.clone()))
    }

    /// PostgreSQL connections only: logical replication is a PostgreSQL feature here.
    pub(in crate::app) fn replication_supported(&self, connection: &str) -> bool {
        self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Postgres && !saved.disabled)
    }

    /// "Replication" of a connection: an explicitly unscoped live discovery. This is
    /// the connection menu's path, even when a named cluster is selected elsewhere.
    pub(in crate::app) fn open_replication(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replication_inner(connection, None, window, cx);
    }

    /// Discover from the selected sidebar cluster, scoped to its stored members.
    pub(in crate::app) fn open_replication_selected(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        let members = self.replication_discovery_members();
        self.open_replication_inner(connection, members, window, cx);
    }

    /// Discover with the member scope chosen by the central page's current selection.
    pub(in crate::app) fn open_replication_with_members(
        &mut self,
        connection: &str,
        members: Option<BTreeSet<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_replication_inner(connection, members, window, cx);
    }

    /// A closed connection no longer refuses the page: the scan opens what it needs
    /// through the root and waits for the connections to answer. Only a real refusal
    /// (gone, wrong driver, tunnel down) still does. All paths are read-only.
    fn open_replication_inner(
        &mut self,
        connection: &str,
        members: Option<BTreeSet<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.replication_supported(connection) {
            return self.replication_notice(&t!("replication.not_supported"), cx);
        }
        let source = self.source_unavailable(connection);
        if let Err(crate::app::dashboard::SourceUnavailable::Refused(message)) = &source {
            return self.replication_notice(message, cx);
        }
        self.open_replication_groups(window, cx);
        // The seeding reads the root back (the targets) and the page's own store (the
        // group peers), so it runs deferred, once this update is over.
        let view = self.replication_groups.view.clone();
        let connection = connection.to_owned();
        cx.defer(move |cx| {
            if let Some(view) = view {
                let _ = view.update(cx, |view, cx| view.seed_detect(&connection, members, cx));
            }
        });
    }

    fn replication_notice(&mut self, text: &str, cx: &mut Context<Self>) {
        self.sidebar.notice = Some(text.to_owned());
        cx.notify();
    }
}
