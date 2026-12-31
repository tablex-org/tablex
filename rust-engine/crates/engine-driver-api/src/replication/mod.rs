//! The wire types of the replication operations, shared by the front end and the
//! engines so both sides parse the same JSON. The dialect logic (SQL, row parsers)
//! lives with each engine; this module is serde types and small pure helpers over
//! them only.

pub mod checks;
pub mod discover;
pub mod model;

use serde::{Deserialize, Serialize};

/// How worrying a replication health value is. The serde form is the wire format of
/// `replication.health` (snake_case), not the app's own run-history JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    #[default]
    Normal,
    /// An essential read failed, so the node cannot be called healthy.
    Unknown,
    Warn,
    Crit,
}

/// WAL a replication slot holds back from here on is a warning, and from here on critical (bytes).
pub const SLOT_WARN_BYTES: f64 = 1024.0 * 1024.0 * 1024.0;
pub const SLOT_CRIT_BYTES: f64 = 10.0 * 1024.0 * 1024.0 * 1024.0;

pub fn retained_level(bytes: f64) -> Level {
    if bytes >= SLOT_CRIT_BYTES {
        Level::Crit
    } else if bytes >= SLOT_WARN_BYTES {
        Level::Warn
    } else {
        Level::Normal
    }
}

