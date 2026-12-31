//! Wire types for `replication.discovery`: one explicitly requested database scan.
//!
//! A snapshot describes only what the server reported. It contains no saved-
//! connection identity, cluster identity, credential scoring, or link matching;
//! the app shows reported peers as unbound until the user chooses a connection.

use serde::{Deserialize, Serialize};

use super::checks::PublicationHealth;
use super::model::NodeId;

/// Non-secret display fields parsed from an upstream connection string. The raw
/// conninfo and its password never leave the driver.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Conninfo {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub dbname: Option<String>,
    pub user: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubSnapshot {
    pub name: String,
    pub enabled: bool,
    pub slot_name: Option<String>,
    /// Publications named by the subscription. Empty when the account cannot read
    /// them, so the app must not infer a full data scope.
    #[serde(default)]
    pub publications: Vec<String>,
    /// The parsed upstream, or `None` when `subconninfo` is unavailable.
    pub upstream: Option<Conninfo>,
    /// A static, non-secret parse/ambiguity error. An ambiguous upstream stays
    /// unbound rather than being guessed.
    #[serde(default)]
    pub upstream_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderSnapshot {
    pub slot_name: Option<String>,
    pub application_name: Option<String>,
    pub client_addr: Option<String>,
    pub client_port: Option<u16>,
    pub state: String,
}

/// The serde form of one explicitly scanned database.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeSnapshot {
    /// The app's node identity, echoed back; this is not inferred from a peer.
    pub node: NodeId,
    /// What the server reports (`inet_server_addr()` / `inet_server_port()`).
    pub server_addr: Option<String>,
    pub server_port: Option<u16>,
    pub subscriptions: Vec<SubSnapshot>,
    pub senders: Vec<SenderSnapshot>,
    pub publications: Vec<PublicationHealth>,
    /// Whether an essential read or row parse failed. Optional denials, such as
    /// `subconninfo` for a non-superuser, leave a usable partial snapshot.
    #[serde(default)]
    pub read_failed: bool,
}

/// The request names only the connection the user explicitly asked to scan.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverRequest {
    pub node: NodeId,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverReply {
    pub snapshot: NodeSnapshot,
    /// Failed reads and what they mean; a note is not a healthy empty reply.
    pub notes: Vec<String>,
}

/// Formats a reported address for display: PostgreSQL can render an `inet` with a
/// netmask (`10.89.1.4/32`), and IPv6 may be bracketed. This is not a matching helper.
pub fn host_addr(host: &str) -> &str {
    let address = match host.split_once('/') {
        Some((address, prefix)) if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()) => address,
        _ => host,
    };
    address
        .strip_prefix('[')
        .and_then(|address| address.strip_suffix(']'))
        .unwrap_or(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_addresses_are_only_sanitized_for_display() {
        assert_eq!(host_addr("10.89.1.4/32"), "10.89.1.4");
        assert_eq!(host_addr("[::1]"), "::1");
        assert_eq!(host_addr("db1.example.com"), "db1.example.com");
    }

    #[test]
    fn the_request_has_no_peer_matching_fields() {
        let request = DiscoverRequest {
            node: NodeId { connection_id: "chosen".into(), database: "shop".into() },
        };
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value, serde_json::json!({"node": {"connection_id": "chosen", "database": "shop"}}));
    }
}
