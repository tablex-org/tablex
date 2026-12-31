//! Explicit replication clusters and read-only health.
//!
//! * `model`: the stored nodes, directed pairs, and presentation metadata.
//! * `checks`: the read-only health adapter through `replication.health`.
//! * `groups`: the central topology map, discovery Save, and monitoring actions.
//! * `clusters`: saved sidebar membership and health-only publication/subscription rows.
//! * `discover` / `scan`: an explicit read-only snapshot of one selected database,
//!   with grey unbound peers and automatic node-by-node display completion.
//! * `map`: the polygon status map colored from recorded health runs.
//! * `monitor`: manual and scheduled health execution and run history.
//!
//! Discovery runs only from its context-menu action; no module changes a server or
//! automatically matches a peer to a saved connection.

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
mod scan;

pub(in crate::app) use groups::ReplicationGroupsUi;
#[cfg(test)]
pub(in crate::app) use scan::DISCOVERY_DRAFT_ID;
pub(in crate::app) use model::Target;

impl AppRoot {
    /// The saved PostgreSQL connections offered by discovery Selects and used for
    /// health reads. A URI without a database cannot be a node.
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

    /// PostgreSQL connections only in this read-only implementation.
    pub(in crate::app) fn replication_supported(&self, connection: &str) -> bool {
        self.saved_connections
            .iter()
            .any(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Postgres && !saved.disabled)
    }

    /// The original Replication… action: discover read-only from this one database.
    /// Reported peers stay grey and unbound until the user explicitly binds them.
    pub(in crate::app) fn open_replication(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_replication_discovery(connection, window, cx);
    }

    /// Opens a read-only scan of exactly this connection. The initial action reads no
    /// peer; reported remotes stay unbound until the user chooses and reads them.
    pub(in crate::app) fn open_replication_discovery(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.replication_supported(connection) {
            return self.replication_notice(&t!("replication.not_supported"), cx);
        }
        self.open_replication_groups(window, cx);
        let view = self.replication_groups.view.clone();
        let connection = connection.to_owned();
        window.defer(cx, move |window, cx| {
            if let Some(view) = view {
                let _ = view.update(cx, |view, cx| view.seed_discovery(&connection, window, cx));
            }
        });
    }

    fn replication_notice(&mut self, text: &str, cx: &mut Context<Self>) {
        self.sidebar.notice = Some(text.to_owned());
        cx.notify();
    }
}
