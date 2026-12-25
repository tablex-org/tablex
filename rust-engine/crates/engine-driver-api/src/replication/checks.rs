//! The wire types of `replication.health`: the per-node health snapshot the engine
//! reads from its system views and the front end renders. The SQL and the row
//! parsers that fill it live with the engine.

use serde::{Deserialize, Serialize};
use super::Level;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Identity {
    pub database: String,
    pub user: String,
    pub version: String,
    pub addr: Option<String>,
    pub port: Option<u16>,
    pub cluster: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerHealth {
    pub pid: Option<u32>,
    pub received_lsn: Option<String>,
    pub latest_end_lsn: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionHealth {
    pub name: String,
    pub enabled: bool,
    /// The origin filter: `none` (only changes without an origin are requested) or `any`.
    pub origin: String,
    pub slot: Option<String>,
    pub disable_on_error: bool,
    pub publications: Vec<String>,
    pub worker: Option<WorkerHealth>,
    pub apply_errors: Option<u64>,
    pub sync_errors: Option<u64>,
    pub level: Level,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlotHealth {
    pub name: String,
    pub active: bool,
    pub wal_status: String,
    /// WAL the slot holds back, in bytes.
    pub retained_bytes: Option<f64>,
    pub unconfirmed_bytes: Option<f64>,
    pub level: Level,
    pub warnings: Vec<String>,
}

/// One publication of the node as publisher: what it publishes. The subscriber status
/// is the server's, not the publication's (see [`PUBLICATIONS_SQL`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicationHealth {
    pub name: String,
    pub all_tables: bool,
    pub tables: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OriginHealth {
    pub external_id: String,
    pub remote_lsn: Option<String>,
    pub local_lsn: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SequenceHealth {
    pub schema: String,
    pub name: String,
    pub last_value: Option<i64>,
    pub increment_by: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableHealth {
    pub schema: String,
    pub name: String,
    /// The estimated row count from the statistics (n_live_tup): approximate.
    pub rows: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeHealth {
    pub identity: Identity,
    pub subscriptions: Vec<SubscriptionHealth>,
    pub slots: Vec<SlotHealth>,
    pub origins: Vec<OriginHealth>,
    pub sequences: Vec<SequenceHealth>,
    pub tables: Vec<TableHealth>,
    /// The publications of the node as publisher.
    pub publications: Vec<PublicationHealth>,
    /// Failed reads and what they mean; a note, never a failed check.
    pub notes: Vec<String>,
    /// The worst level of anything on the node.
    pub level: Level,
}

/// Whether a subscription is replicating now: enabled and its apply worker is up.
/// A disabled subscription, or one whose worker is down, is unused.
pub fn subscription_ongoing(subscription: &SubscriptionHealth) -> bool {
    subscription.enabled && subscription.worker.is_some()
}

/// The active logical slots of the node as publisher: the subscribers streaming from
/// it right now. PostgreSQL does not record which publication each one reads, so this
/// server-level count is the status shown next to every publication.
pub fn active_senders(slots: &[SlotHealth]) -> usize {
    slots.iter().filter(|slot| slot.active).count()
}

