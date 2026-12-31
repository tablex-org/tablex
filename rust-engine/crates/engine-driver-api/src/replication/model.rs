//! The neutral replication group model, shared by the front end and the engines as
//! the wire form of the group body: nodes, topology and pairs. The
//! storage envelope (versioned records, unknown-key preservation) stays with the front
//! end's crate.
//!
//! No window, no session, no statement: health checks and explicit topology editing
//! are later modules over this data.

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

/// The body of a group: what the wizard chose, as stored.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupBody {
    pub nodes: Vec<NodeRef>,
    pub topology: Topology,
    /// The pairs of a `Custom` topology; derived for the others.
    pub pairs: Vec<Pair>,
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

