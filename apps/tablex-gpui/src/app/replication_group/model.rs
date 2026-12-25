//! App compatibility re-exports for the UI-free replication group model, and the
//! app-side types the replication views share.

pub(in crate::app) use engine_replication::model::*;

/// One saved PostgreSQL connection a discovery can read.
#[derive(Debug, Clone)]
pub(in crate::app) struct Target {
    pub(in crate::app) connection_id: String,
    pub(in crate::app) name: String,
    /// The username the connection's URI names: the credential pill on a detected link.
    pub(in crate::app) user: String,
    /// The database the connection's URI names: logical replication runs between databases.
    pub(in crate::app) database: String,
    /// What the URI names, for matching an upstream conninfo against (`None`: the server's
    /// own report decides).
    pub(in crate::app) host: Option<String>,
    pub(in crate::app) port: Option<u16>,
}

/// An action asked for while its connections were closed: run when they all answer.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(in crate::app) enum PendingAction {
    /// Continue the live discovery (the next read or the matching).
    Discover,
    /// The central page's Check now (the map slice).
    CheckNow,
}
