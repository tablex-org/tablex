//! Link detection over discovery snapshots: pure functions from per-node snapshots
//! to candidate edges, a topology and warnings. The snapshots come from the driver's
//! `replication.discovery` export; the matching stays with the front end, which is
//! the only caller that has every node's snapshot at once.

use crate::model::{NodeId, Topology};
use engine_driver_api::replication::discover::{same_host, Conninfo, NodeSnapshot};

/// How an edge was matched, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchVia {
    /// The upstream conninfo's host, port and database match the saved connection.
    ConninfoExact,
    /// Host and database match; the port does not or is not named (a tunnel, say).
    ConninfoHostDb,
    /// The subscription's slot name is an active sender slot on the publisher.
    SlotName,
    /// A sender on the publisher connects from the subscriber's address.
    SenderAddr,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub publisher: NodeId,
    pub subscriber: NodeId,
    pub subscription: String,
    pub via: MatchVia,
    /// Every connection that saw this link: the subscriber-side connections listing the
    /// subscription, then the publisher-side connections confirming the server. The tab
    /// shows them as credential pills.
    pub variants: Vec<NodeId>,
}

/// One logical server of a scan: snapshots naming the same database on the same server
/// merge into one node, however many credentials reach it.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectedNode {
    /// The representative connection: the first member, and the id a saved group keeps.
    pub node: NodeId,
    /// Every connection that saw this server, representative first.
    pub members: Vec<NodeId>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Detection {
    pub edges: Vec<Edge>,
    /// The logical servers of the scan, one per server however many connections reached it.
    pub nodes: Vec<DetectedNode>,
    /// Subscriptions whose upstream matched no snapshotted node.
    pub unmatched: Vec<(NodeId, String)>,
    /// The derived topology; `None` when there are no edges to derive it from.
    pub topology: Option<Topology>,
    pub warnings: Vec<String>,
}

fn label(id: &NodeId) -> String {
    format!("{} ({})", id.connection_id, id.database)
}

/// The conninfo of an upstream against one candidate publisher.
fn conninfo_match(upstream: &Conninfo, publisher: &NodeSnapshot) -> Option<MatchVia> {
    let host = upstream.host.as_deref()?;
    let host_ok = publisher.configured_host.as_deref().is_some_and(|h| same_host(host, h))
        || publisher.server_addr.as_deref().is_some_and(|a| same_host(host, a));
    if !host_ok {
        return None;
    }
    if upstream.dbname.as_deref().is_some_and(|db| db != publisher.node.database) {
        return None;
    }
    let port_ok = match (upstream.port, publisher.configured_port.or(publisher.server_port)) {
        (Some(upstream_port), Some(publisher_port)) => upstream_port == publisher_port,
        (Some(upstream_port), None) => upstream_port == 5432,
        (None, _) => true,
    };
    Some(if port_ok { MatchVia::ConninfoExact } else { MatchVia::ConninfoHostDb })
}

/// Two snapshots are the same server when they name the same database on the same
/// cluster, host:port or reported address: two connections with different credentials
/// to one server are one node, not two. A different database on one cluster stays a
/// separate node (slots and origins are cluster-wide, so the pair still warns).
fn same_server(a: &NodeSnapshot, b: &NodeSnapshot) -> bool {
    if a.node.database != b.node.database {
        return false;
    }
    if let (Some(cluster_a), Some(cluster_b)) = (&a.cluster, &b.cluster) {
        if cluster_a == cluster_b {
            return true;
        }
    }
    if let (Some(host_a), Some(host_b)) = (&a.configured_host, &b.configured_host) {
        if a.configured_port == b.configured_port && same_host(host_a, host_b) {
            return true;
        }
    }
    if let (Some(addr_a), Some(addr_b)) = (&a.server_addr, &b.server_addr) {
        if a.server_port == b.server_port && same_host(addr_a, addr_b) {
            return true;
        }
    }
    false
}

/// One snapshot per logical server: the representative's identity, the first address
/// and cluster any member reported, subscriptions merged by name, senders by slot.
fn merge_group(snapshots: &[NodeSnapshot], group: &[usize]) -> NodeSnapshot {
    let first = &snapshots[group[0]];
    let mut merged = NodeSnapshot {
        node: first.node.clone(),
        configured_host: first.configured_host.clone(),
        configured_port: first.configured_port,
        server_addr: first.server_addr.clone(),
        server_port: first.server_port,
        cluster: first.cluster.clone(),
        ..Default::default()
    };
    for &index in group {
        let snap = &snapshots[index];
        if merged.configured_host.is_none() {
            merged.configured_host = snap.configured_host.clone();
            merged.configured_port = snap.configured_port;
        }
        if merged.server_addr.is_none() {
            merged.server_addr = snap.server_addr.clone();
            merged.server_port = snap.server_port;
        }
        if merged.cluster.is_none() {
            merged.cluster = snap.cluster.clone();
        }
        for sub in &snap.subscriptions {
            if !merged.subscriptions.iter().any(|existing| existing.name == sub.name) {
                merged.subscriptions.push(sub.clone());
            }
        }
        for sender in &snap.senders {
            if !merged.senders.iter().any(|existing| existing.slot_name == sender.slot_name) {
                merged.senders.push(sender.clone());
            }
        }
    }
    merged
}

/// Detect the replication links between the snapshotted nodes. Snapshots naming the
/// same database on the same server merge into one logical node first, so two
/// connections with different credentials to one server yield one node and one link
/// per subscription, with every connection that saw it kept as the edge's variants.
/// Each subscription is then matched against the other nodes, best signal first: the
/// upstream conninfo, then the slot name on the publisher's senders, then the sender
/// address.
pub fn detect(snapshots: &[NodeSnapshot]) -> Detection {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, snap) in snapshots.iter().enumerate() {
        match groups.iter_mut().find(|group| same_server(snap, &snapshots[group[0]])) {
            Some(group) => group.push(index),
            None => groups.push(vec![index]),
        }
    }
    let merged: Vec<NodeSnapshot> = groups.iter().map(|group| merge_group(snapshots, group)).collect();
    let mut detection = Detection {
        nodes: groups
            .iter()
            .map(|group| DetectedNode {
                node: snapshots[group[0]].node.clone(),
                members: group.iter().map(|&index| snapshots[index].node.clone()).collect(),
            })
            .collect(),
        ..Default::default()
    };
    for (subscriber_index, subscriber) in merged.iter().enumerate() {
        for sub in &subscriber.subscriptions {
            let mut found: Option<(MatchVia, usize)> = None;
            if let Some(upstream) = &sub.upstream {
                for (publisher_index, publisher) in merged.iter().enumerate() {
                    if publisher_index == subscriber_index {
                        continue;
                    }
                    if let Some(via) = conninfo_match(upstream, publisher) {
                        if found.as_ref().is_none_or(|(best, _)| via < *best) {
                            found = Some((via, publisher_index));
                        }
                    }
                }
            }
            if found.is_none() {
                if let Some(slot) = &sub.slot_name {
                    for (publisher_index, publisher) in merged.iter().enumerate() {
                        if publisher_index != subscriber_index
                            && publisher.senders.iter().any(|sender| sender.slot_name.as_deref() == Some(slot.as_str()))
                        {
                            found = Some((MatchVia::SlotName, publisher_index));
                            break;
                        }
                    }
                }
            }
            if found.is_none() {
                if let Some(addr) = subscriber.server_addr.as_deref().or(subscriber.configured_host.as_deref()) {
                    for (publisher_index, publisher) in merged.iter().enumerate() {
                        if publisher_index != subscriber_index
                            && publisher.senders.iter().any(|sender| sender.client_addr.as_deref().is_some_and(|ca| same_host(ca, addr)))
                        {
                            found = Some((MatchVia::SenderAddr, publisher_index));
                            break;
                        }
                    }
                }
            }
            match found {
                Some((via, publisher_index)) => {
                    let mut variants: Vec<NodeId> = Vec::new();
                    for &index in &groups[subscriber_index] {
                        if snapshots[index].subscriptions.iter().any(|seen| seen.name == sub.name) {
                            variants.push(snapshots[index].node.clone());
                        }
                    }
                    for &index in &groups[publisher_index] {
                        variants.push(snapshots[index].node.clone());
                    }
                    detection.edges.push(Edge {
                        publisher: merged[publisher_index].node.clone(),
                        subscriber: subscriber.node.clone(),
                        subscription: sub.name.clone(),
                        via,
                        variants,
                    });
                }
                None => detection.unmatched.push((subscriber.node.clone(), sub.name.clone())),
            }
        }
    }
    if detection.edges.is_empty() {
        if !detection.unmatched.is_empty() {
            detection.warnings.push(format!(
                "{} subscription(s) point at a server that is not among the scanned connections",
                detection.unmatched.len()
            ));
        }
        return detection;
    }
    detection.topology = Some(topology_of(&detection.edges));
    warn(&mut detection, &merged);
    detection
}

/// The topology the edges form: a full mesh when every pair replicates both ways, a
/// ring when the edges are a single cycle, otherwise custom.
fn topology_of(edges: &[Edge]) -> Topology {
    let mut involved: Vec<NodeId> = Vec::new();
    for edge in edges {
        for id in [&edge.publisher, &edge.subscriber] {
            if !involved.contains(id) {
                involved.push(id.clone());
            }
        }
    }
    let has = |from: &NodeId, to: &NodeId| edges.iter().any(|edge| edge.publisher == *from && edge.subscriber == *to);
    if involved.iter().all(|a| involved.iter().all(|b| a == b || (has(a, b) && has(b, a)))) {
        return Topology::FullMesh;
    }
    let out_one = involved.iter().all(|node| edges.iter().filter(|edge| edge.publisher == *node).count() == 1);
    let in_one = involved.iter().all(|node| edges.iter().filter(|edge| edge.subscriber == *node).count() == 1);
    if out_one && in_one && involved.len() >= 2 {
        let start = involved[0].clone();
        let mut current = start.clone();
        let mut visited = 1usize;
        loop {
            match edges.iter().find(|edge| edge.publisher == current).map(|edge| edge.subscriber.clone()) {
                Some(next) if next == start => {
                    if visited == involved.len() {
                        return Topology::Ring;
                    }
                    break;
                }
                Some(next) => {
                    visited += 1;
                    if visited > involved.len() {
                        break;
                    }
                    current = next;
                }
                None => break,
            }
        }
    }
    Topology::Custom
}

/// The warnings a detection carries: loop risk on mutual pairs, a ring that vanilla
/// PostgreSQL cannot propagate around, nodes that are one cluster, unmatched upstreams.
fn warn(detection: &mut Detection, snapshots: &[NodeSnapshot]) {
    for edge in &detection.edges {
        let mutual = detection.edges.iter().any(|other| other.publisher == edge.subscriber && other.subscriber == edge.publisher);
        if !mutual {
            continue;
        }
        let sub = snapshots
            .iter()
            .find(|snap| snap.node == edge.subscriber)
            .and_then(|snap| snap.subscriptions.iter().find(|sub| sub.name == edge.subscription));
        if let Some(sub) = sub {
            if sub.origin != "none" {
                detection.warnings.push(format!(
                    "{} on {} replicates back from {} but has origin '{}': changes ping-pong until it is 'none'",
                    edge.subscription,
                    label(&edge.subscriber),
                    label(&edge.publisher),
                    sub.origin
                ));
            }
        }
    }
    if detection.topology == Some(Topology::Ring) {
        detection.warnings.push(
            "ring topology: vanilla PostgreSQL logical replication does not forward a change past the first hop; every node must subscribe to the origin directly"
                .to_string(),
        );
    }
    for (index, a) in snapshots.iter().enumerate() {
        for b in &snapshots[index + 1..] {
            if let (Some(cluster_a), Some(cluster_b)) = (&a.cluster, &b.cluster) {
                if cluster_a == cluster_b {
                    detection.warnings.push(format!("{} and {} are the same cluster (system_identifier {cluster_a})", label(&a.node), label(&b.node)));
                }
            }
        }
    }
    if !detection.unmatched.is_empty() {
        detection.warnings.push(format!(
            "{} subscription(s) point at a server that is not among the scanned connections",
            detection.unmatched.len()
        ));
    }
}
