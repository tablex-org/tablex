//! The neutral replication group model, shared by the front end and the engines as
//! the wire form of the group body: nodes, topology, pairs and conflict policy. The
//! storage envelope (versioned records, unknown-key preservation) stays with the front
//! end's crate.
//!
//! No window, no session, no statement: the health checks and the detection scan are
//! later modules over this data.

use serde::{Deserialize, Serialize};

/// The identity of a node in an edge: its connection and database.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeId {
    pub connection_id: String,
    pub database: String,
}

/// A node of the group: a saved connection and the database on it that replicates.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeRef {
    pub connection_id: String,
    pub database: String,
    /// The connection admin work on this node runs on, when it is not `connection_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_connection_id: Option<String>,
    /// The address subscribers dial to reach this node, when it differs from the saved
    /// connection's URI — containers and NAT: the app still connects through the saved
    /// URI, but the `CREATE SUBSCRIPTION` conninfo quotes this address, because the
    /// subscription worker dials it from the subscribing server. `None`: the saved
    /// URI's own address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advertised: Option<AdvertisedAddress>,
    /// Initialize this node from its publishers: the subscriptions on this node are
    /// created with `copy_data = true`, so an empty node receives their data. Default
    /// false — a node that already holds the data must not copy: the copy collides with
    /// the rows it has and the sync worker retries forever.
    #[serde(skip_serializing_if = "is_false")]
    pub initialize: bool,
}

/// Serde helper: skip a false bool so the wire form is unchanged while the flag is off.
pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

/// The address a subscriber uses to reach a node, when it differs from the saved
/// connection's URI (containers, NAT). The port falls back to the saved URI's own when
/// it is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvertisedAddress {
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// The host and port a conninfo quotes for a node: the advertised address when the node
/// has one, else the connection's own endpoint. Shared by the plan's redacted conninfo
/// and the apply's resolved one, so the review shows what will run.
pub fn endpoint_with_advertised(host: String, port: Option<u16>, advertised: Option<&AdvertisedAddress>) -> (String, Option<u16>) {
    match advertised {
        Some(advertised) => (advertised.host.clone(), advertised.port.or(port)),
        None => (host, port),
    }
}

impl NodeRef {
    pub fn id(&self) -> NodeId {
        NodeId { connection_id: self.connection_id.clone(), database: self.database.clone() }
    }
}

/// One directed edge: `publisher` replicates to `subscriber`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Pair {
    pub publisher: NodeId,
    pub subscriber: NodeId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Topology {
    /// Every node replicates to every other (a PostgreSQL logical-replication mesh).
    #[default]
    FullMesh,
    /// Each node replicates to the next one, the last to the first.
    Ring,
    /// The pairs are the ones stored in the body.
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Not chosen yet: the setup plan asks before it plans active-active writes.
    #[default]
    Unspecified,
    /// Each row is written on one node only.
    DisjointOwnership,
    /// Last-apply-wins, with scheduled compares to detect the divergence it causes.
    DetectAndRepair,
}

/// The body of a group: what the wizard chose, as stored.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupBody {
    pub nodes: Vec<NodeRef>,
    pub topology: Topology,
    /// The pairs of a `Custom` topology; derived for the others.
    pub pairs: Vec<Pair>,
    pub conflict_policy: ConflictPolicy,
}

impl GroupBody {
    /// The directed edges of the topology over the nodes: both directions of every
    /// unordered pair of nodes for a mesh, the cycle for a ring, the stored pairs for a
    /// custom topology.
    pub fn pairs(&self) -> Vec<Pair> {
        match self.topology {
            Topology::Custom => self.pairs.clone(),
            Topology::FullMesh => {
                let mut pairs = Vec::new();
                for publisher in &self.nodes {
                    for subscriber in &self.nodes {
                        if publisher.id() != subscriber.id() {
                            pairs.push(Pair { publisher: publisher.id(), subscriber: subscriber.id() });
                        }
                    }
                }
                pairs
            }
            Topology::Ring => {
                if self.nodes.len() < 2 {
                    Vec::new()
                } else {
                    self.nodes
                        .iter()
                        .enumerate()
                        .map(|(index, node)| Pair { publisher: node.id(), subscriber: self.nodes[(index + 1) % self.nodes.len()].id() })
                        .collect()
                }
            }
        }
    }

    /// What is wrong with the body, as notes for the wizard (empty: usable).
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.nodes.len() < 2 {
            problems.push("a group needs at least two nodes".to_string());
        }
        for (index, node) in self.nodes.iter().enumerate() {
            if self.nodes[..index].iter().any(|other| other.id() == node.id()) {
                problems.push(format!("the node {} ({}) is listed twice", node.connection_id, node.database));
            }
        }
        if self.topology == Topology::Custom && self.pairs.is_empty() {
            problems.push("a custom topology needs at least one pair".to_string());
        }
        for pair in self.pairs() {
            let known = |id: &NodeId| self.nodes.iter().any(|node| node.id() == *id);
            if !known(&pair.publisher) || !known(&pair.subscriber) {
                problems.push(format!(
                    "the pair {} ({}) -> {} ({}) names a connection that is not a node",
                    pair.publisher.connection_id, pair.publisher.database, pair.subscriber.connection_id, pair.subscriber.database
                ));
            }
        }
        problems
    }
}

