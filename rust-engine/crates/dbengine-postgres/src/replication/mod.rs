//! The PostgreSQL replication dialect: the constant SQL and the row parsers behind
//! the replication health and discovery exports.
//!
//! This module is feature-independent — the abi-v2 exports (`v2/replication.rs`)
//! and the abi-v1 flat exports (`lib.rs`) both serve from it — and depends only on
//! the wire types in `engine-driver-api`, never on the front end's crates.

pub mod checks;
pub mod discover;
