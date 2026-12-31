//! UI-free replication-group types and read-only health wire helpers.
//!
//! The app owns windows, saved-connection prompts, explicit topology editing and session
//! lifecycle. This crate owns the neutral group model, the storage envelope and health
//! types. The PostgreSQL dialect — the reads and the parsers — lives in the driver
//! (`dbengine-postgres::replication`), which serves health behind the replication export;
//! the wire types live in `engine-driver-api`, which this crate re-exports. Live session
//! opening, credential prompts and GPUI rendering stay in the front end; those adapters
//! are deliberately not dependencies of this crate.

pub mod checks;
pub mod discover;
pub mod model;

pub use engine_driver_api::replication::{retained_level, Level, SLOT_CRIT_BYTES, SLOT_WARN_BYTES};
