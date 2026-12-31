//! The PostgreSQL replication dialect: the constant SQL and the row parsers behind
//! the replication health export.
//!
//! The abi-v2 export (`v2/replication.rs`) serves this module, which depends only
//! on the wire types in `engine-driver-api`, never on the front end's crates.

pub mod checks;
pub mod discover;
