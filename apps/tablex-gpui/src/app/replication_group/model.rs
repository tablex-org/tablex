//! App compatibility re-exports for the explicit replication group model, and the
//! app-side types the replication views share.

pub(in crate::app) use engine_replication::model::*;

/// One saved PostgreSQL connection offered by discovery Selects or used for health.
#[derive(Debug, Clone)]
pub(in crate::app) struct Target {
    pub(in crate::app) connection_id: String,
    pub(in crate::app) name: String,
    /// Displayed in the connection picker; never used to infer a peer.
    pub(in crate::app) user: String,
    /// The database the connection's URI names: logical replication runs between databases.
    pub(in crate::app) database: String,
    /// Displayed in the connection picker; never used to infer a peer.
    pub(in crate::app) host: Option<String>,
    pub(in crate::app) port: Option<u16>,
}

/// The explicitly assigned name of one directed link. This is app-owned presentation
/// metadata, kept beside the engine's endpoint pair rather than changing its model.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::app) struct LinkName {
    pub(in crate::app) publisher: NodeId,
    pub(in crate::app) subscriber: NodeId,
    pub(in crate::app) subscription: String,
}

/// Stable ordering and deduplication for discovery and sidebar link metadata.
pub(in crate::app) fn normalize_link_names(mut names: Vec<LinkName>) -> Vec<LinkName> {
    fn key(name: &LinkName) -> (&str, &str, &str, &str, &str) {
        (
            &name.publisher.connection_id,
            &name.publisher.database,
            &name.subscriber.connection_id,
            &name.subscriber.database,
            &name.subscription,
        )
    }
    names.retain(|name| !name.subscription.trim().is_empty());
    names.sort_by(|a, b| key(a).cmp(&key(b)));
    names.dedup();
    names
}

/// An action asked for while its connections were closed: run when they all answer.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(in crate::app) enum PendingAction {
    /// The central page's Check now for a saved cluster.
    CheckNow,
}
