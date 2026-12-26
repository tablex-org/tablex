//! The health-check wire types, re-exported from `engine-driver-api`.
//!
//! The PostgreSQL reads and their parsers — the constant SQL on the system views
//! and the pure functions from the rows to a [`NodeHealth`] — live in the driver
//! (`dbengine-postgres::replication::checks`), which serves them behind the
//! `replication.health` export. This module keeps the wire types and the display
//! helpers ([`subscription_ongoing`], [`active_senders`]) so the app names one
//! place for both.

pub use engine_driver_api::replication::checks::{active_senders, subscription_ongoing, Identity, NodeHealth, OriginHealth, PublicationHealth, SequenceHealth, SlotHealth, SubscriptionHealth, TableHealth, WorkerHealth};
