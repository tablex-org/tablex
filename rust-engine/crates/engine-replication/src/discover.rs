//! Wire types for an explicit, read-only scan of one selected database.
//!
//! The PostgreSQL constant `SELECT`s and row parsers live in the driver. This module
//! only re-exports their neutral wire form for the app. It deliberately has no link
//! detector: reported peers stay unbound until the user chooses a saved connection,
//! and no snapshot is matched to a connection by address, slot, conninfo, or login.

pub use engine_driver_api::replication::discover::{
    host_addr, Conninfo, DiscoverReply, DiscoverRequest, NodeSnapshot, SenderSnapshot, SubSnapshot,
};
