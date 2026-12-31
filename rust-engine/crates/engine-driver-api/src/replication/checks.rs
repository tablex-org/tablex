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
    /// Whether the server actually reports `suborigin` (PostgreSQL 16+). Before 16 the
    /// implicit `any` is the only behavior and the option does not exist, so it is not
    /// warning evidence; older replies omitting this field count as not reported.
    #[serde(default)]
    pub origin_reported: bool,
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

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeHealth {
    pub identity: Identity,
    pub subscriptions: Vec<SubscriptionHealth>,
    pub slots: Vec<SlotHealth>,
    /// The publications of the node as publisher.
    pub publications: Vec<PublicationHealth>,
    /// Failed reads and what they mean. Optional capability denials are notes only.
    pub notes: Vec<String>,
    /// Whether an essential read failed. Such a node is never reported as healthy,
    /// even when no subscription or slot row could be parsed.
    #[serde(default)]
    pub read_failed: bool,
    /// The worst level of anything on the node.
    pub level: Level,
}

/// Whether a subscription is replicating now: enabled and its apply worker is up.
/// PostgreSQL keeps a stats row with a NULL PID while the worker is down, so the
/// row's presence alone is not evidence that replication is ongoing.
pub fn subscription_ongoing(subscription: &SubscriptionHealth) -> bool {
    subscription.enabled
        && subscription.worker.as_ref().is_some_and(|worker| worker.pid.is_some())
}

/// The active logical slots of the node as publisher: the subscribers streaming from
/// it right now. PostgreSQL does not record which publication each one reads, so this
/// server-level count is the status shown next to every publication.
pub fn active_senders(slots: &[SlotHealth]) -> usize {
    slots.iter().filter(|slot| slot.active).count()
}

