//! Replication groups: a set of saved connections that replicate to each other (a
//! PostgreSQL logical-replication mesh, say), stored once and then watched as one.
//!
//! * `model`: the group as data — nodes, topology, conflict policy — and the versioned
//!   JSON body [`engine_storage::replication`] stores. No window, no session, no statement.
//! * `checks`: the read-only health checks, as constant SQL and pure parsers over the
//!   rows they return.
//! * `discover`: auto-detection of the replication links between saved connections, as
//!   constant SQL and pure matching. A detection proposes; a person confirms.
//! * `groups`: the central Replication groups page — every saved group, its status map
//!   and its health history, and the live discovery view that finds a mesh around a
//!   seeded connection and saves it as a named group.
//! * `panels`: the looks shared by the page's cards.
//! * `map`: the polygon status map — node boxes on a circle, one bowed arc per directed
//!   pair, colored from the last recorded check (a saved group) or drawn muted from the
//!   live detection (the discovery view).
//! * `monitor`: the scheduled health run of a saved group, recorded in its history.
//!
//! Later branches add the setup plan, its execution and the scheduled compares, each
//! through the app's existing gates; nothing here changes a server.

use gpui::{Context, Window};

use super::*;
use crate::connections::ConnectionKind;
use engine_connect::tool_endpoint::ToolEndpoint;

pub(in crate::app) mod checks;
pub(in crate::app) mod discover;
pub(in crate::app) mod model;
#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::app) mod monitor;
mod groups;
mod map;
mod open;
mod panels;

pub(in crate::app) use groups::ReplicationGroupsUi;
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

    /// PostgreSQL connections only: logical replication is a PostgreSQL feature here.
    pub(in crate::app) fn replication_supported(&self, connection: &str) -> bool {
        self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Postgres && !saved.disabled)
    }

    /// "Replication" of a connection: the central groups page, with the live discovery
    /// seeded from this connection — its snapshot read first, then the candidates its
    /// upstreams and senders name among the saved connections. Read-only, like the page.
    /// A closed connection no longer refuses the page: the scan opens what it needs
    /// through the root and waits for the connections to answer. Only a real refusal
    /// (gone, wrong driver, tunnel down) still does.
    pub(in crate::app) fn open_replication(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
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
                let _ = view.update(cx, |view, cx| view.seed_detect(&connection, cx));
            }
        });
    }

    fn replication_notice(&mut self, text: &str, cx: &mut Context<Self>) {
        self.sidebar.notice = Some(text.to_owned());
        cx.notify();
    }
}
