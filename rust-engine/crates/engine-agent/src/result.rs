//! The data a statement tool returns.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: String,
}

/// Why a result holds fewer rows than the statement produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Truncation {
    /// The row limit was reached.
    RowLimit,
    /// The total byte cap was reached.
    ByteLimit,
}

/// Result of `execute_query`, `explain_query` and `execute_redis_command`.
///
/// Cells are text as the driver renders it (`NULL` for SQL NULL). A cell
/// longer than the cell limit is cut and ends with a `[truncated, N bytes in
/// total]` marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryResult {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<String>>,
    pub row_count: usize,
    /// More rows exist than were returned.
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<Truncation>,
    /// Cells that were cut.
    pub cells_truncated: usize,
    /// Rows changed by a write; absent for statements that return rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_rows: Option<u64>,
    /// The row limit that applied.
    pub row_limit: usize,
    /// The driver ran the statement read-only (a write would have failed in the
    /// database). `false` for writes, for Redis and for drivers without the
    /// `query.read_only` capability: the denylist and classifier were then the
    /// only guards.
    #[serde(default)]
    pub read_only_enforced: bool,
    pub elapsed_ms: u64,
    #[serde(flatten)]
    pub paging: Paging,
}

/// How a result goes on, and what a read of DynamoDB says beside its rows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paging {
    /// Sent back as `row_offset` with the same statement, reads on. Every kind of connection but DynamoDB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_row_offset: Option<u64>,
    /// DynamoDB: sent back as `next_token` with the same statement, reads on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_token: Option<String>,
    /// How the rows were read, when the driver says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<ReadSummary>,
    /// What the rows alone do not tell (rows in no fixed order; on DynamoDB a scan, a read that stopped early, `MISSING` cells).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl QueryResult {
    /// Says where a cut result goes on, after the `offset` rows this one passed over. `ordered`: the statement fixes the order of its rows.
    pub(crate) fn mark_next_rows(&mut self, offset: u64, ordered: bool) {
        if !self.truncated || self.columns.is_empty() {
            return;
        }
        self.paging.next_row_offset = Some(offset.saturating_add(self.row_count as u64));
        if !ordered {
            self.paging.notes.push("the statement has no ORDER BY, so the next page may repeat or miss rows: order by a unique key before reading on".to_owned());
        }
    }
}

/// The driver's account of one read (`engine_driver_api::READ_SUMMARY_METADATA`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadSummary {
    /// `query` or `scan`.
    pub operation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
    /// Items are dropped after they are read.
    pub filtered: bool,
    /// Items DynamoDB read.
    pub scanned: u64,
    pub returned: u64,
    /// The call stopped at its bound, not at the end of the page or of the data.
    pub stopped_early: bool,
}
