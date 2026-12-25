//! The wire types of `replication.discovery`: the per-node snapshot the engine
//! reads. Link detection over the snapshots stays with the front end.

use serde::{Deserialize, Serialize};
use super::checks::PublicationHealth;
use super::model::NodeId;

/// The parts of an upstream connection string a match needs. No password, ever.
/// The serde form is the wire format of `replication.discovery`: the upstream
/// travels parsed, so the password never leaves the driver.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Conninfo {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub dbname: Option<String>,
    pub user: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubSnapshot {
    pub name: String,
    pub enabled: bool,
    pub origin: String,
    pub slot_name: Option<String>,
    /// The parsed upstream; `None` when the account cannot read `subconninfo`.
    pub upstream: Option<Conninfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SenderSnapshot {
    pub slot_name: Option<String>,
    pub application_name: Option<String>,
    pub client_addr: Option<String>,
    pub client_port: Option<u16>,
    pub state: String,
}

/// The serde form is the wire format of `replication.discovery`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeSnapshot {
    pub node: NodeId,
    /// What the saved connection names.
    pub configured_host: Option<String>,
    pub configured_port: Option<u16>,
    /// What the server reports (`inet_server_addr()`/`inet_server_port()`).
    pub server_addr: Option<String>,
    pub server_port: Option<u16>,
    /// The cluster id, when the account may read it.
    pub cluster: Option<String>,
    pub subscriptions: Vec<SubSnapshot>,
    pub senders: Vec<SenderSnapshot>,
    /// The publications this node serves, for the listings of a found mesh.
    pub publications: Vec<PublicationHealth>,
}

/// The `replication.discovery` request: which node the scan is for and what the
/// saved connection names. The server reads come from the connection itself; the
/// configured address is a match signal the server cannot report (a tunnel, say).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverRequest {
    /// The app's identity of the node, echoed back in the snapshot.
    pub node: NodeId,
    pub configured_host: Option<String>,
    pub configured_port: Option<u16>,
}

/// The `replication.discovery` reply: the node's snapshot and the notes of the
/// reads that failed. The upstream conninfo travels parsed ([`Conninfo`]), so the
/// password never leaves the driver.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoverReply {
    pub snapshot: NodeSnapshot,
    /// Failed reads and what they mean; a note, never a failed scan.
    pub notes: Vec<String>,
}

/// `localhost`, `127.0.0.1` and `::1` are the same host for matching.
fn norm_host(host: &str) -> &str {
    match host {
        "localhost" | "127.0.0.1" | "::1" => "localhost",
        other => other,
    }
}

/// Two host names name the same server: localhost aliases fold together, otherwise
/// the comparison ignores case.
pub fn same_host(a: &str, b: &str) -> bool {
    norm_host(a).eq_ignore_ascii_case(norm_host(b))
}

