//! Link detection over discovery snapshots: pure functions from per-node snapshots
//! to candidate edges, a topology and warnings. The snapshots come from the driver's
//! `replication.discovery` export; the matching stays with the front end, which is
//! the only caller that has every node's snapshot at once.

use crate::model::{NodeId, Topology};
use engine_driver_api::replication::discover::{host_addr, same_host, Conninfo, NodeSnapshot};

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

/// A saved connection a discovery can read, as the front end knows it: the app's
/// identity of the node and what its URI names. No server read goes into matching.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub node: NodeId,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
}

/// A server the scan saw only through another node's eyes: no saved connection
/// reached it, but the wire recovered what it could — the host, port, database and
/// user a subscription's upstream conninfo named, or the address a publisher's
/// sender row reported. First-class in a found mesh: the map draws it and the
/// listings name it, until a connection is bound to it.
#[derive(Debug, Clone, PartialEq)]
pub struct UnknownNode {
    /// A stable id of the recovered identity, `host:port/database` with `?` for the
    /// parts no sighting named.
    pub id: String,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub database: Option<String>,
    pub user: Option<String>,
    /// Every sighting that named this server, in the words of the scan.
    pub sightings: Vec<String>,
}

/// One end of a link the scan knows but cannot draw between two saved connections.
#[derive(Debug, Clone, PartialEq)]
pub enum PendingEndpoint {
    /// A snapshotted connection.
    Known(NodeId),
    /// The [`UnknownNode::id`] of a server seen only through another node's eyes.
    Unknown(String),
}

/// A directed link with one unknown end: a subscription whose upstream is unknown,
/// or a sender whose downstream subscriber is unknown.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingLink {
    pub publisher: PendingEndpoint,
    pub subscriber: PendingEndpoint,
    pub subscription: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Detection {
    pub edges: Vec<Edge>,
    /// The logical servers of the scan, one per server however many connections reached it.
    pub nodes: Vec<DetectedNode>,
    /// Subscriptions whose upstream matched no snapshotted node and named no
    /// recoverable identity (the conninfo read was denied, say).
    pub unmatched: Vec<(NodeId, String)>,
    /// Servers seen only through another node's eyes, with what the wire recovered.
    pub unknown: Vec<UnknownNode>,
    /// Directed links with one unknown end, in either direction.
    pub pending: Vec<PendingLink>,
    /// The derived topology; `None` when there are no edges to derive it from.
    pub topology: Option<Topology>,
    pub warnings: Vec<String>,
}

fn label(id: &NodeId) -> String {
    format!("{} ({})", id.connection_id, id.database)
}

/// The subscriptions pointing at a server no scanned connection answered. A
/// downstream pending link comes from a sender row, not an unread subscription, so
/// it does not count as an unresolved subscription.
fn unresolved_subscriptions(detection: &Detection) -> usize {
    detection.unmatched.len()
        + detection
            .pending
            .iter()
            .filter(|link| matches!(link.publisher, PendingEndpoint::Unknown(_)))
            .count()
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

/// An upstream conninfo against one saved connection: host, database and port must
/// match, then the conninfo user ranks credential variants. An exact user wins; a
/// mismatch remains only as a fallback when no better candidate exists for that upstream.
fn conninfo_candidate_score(upstream: &Conninfo, candidate: &Candidate) -> Option<i32> {
    let host = upstream.host.as_deref()?;
    if !candidate.host.as_deref().is_some_and(|h| same_host(host, h)) {
        return None;
    }
    if upstream.dbname.as_deref().is_some_and(|db| db != candidate.node.database) {
        return None;
    }
    let port_ok = match (upstream.port, candidate.port) {
        (Some(upstream_port), Some(candidate_port)) => upstream_port == candidate_port,
        (Some(upstream_port), None) => upstream_port == 5432,
        (None, _) => true,
    };
    if !port_ok {
        return None;
    }
    let user_score = match (&upstream.user, &candidate.user) {
        (Some(expected), Some(actual)) if expected == actual => 16,
        (Some(_), _) => -8,
        (None, _) => 0,
    };
    Some(user_score)
}

fn same_candidate_endpoint(a: &Candidate, b: &Candidate) -> bool {
    a.node.database == b.node.database
        && a.port == b.port
        && match (&a.host, &b.host) {
            (Some(a), Some(b)) => same_host(a, b),
            _ => false,
        }
}

/// The saved connections a snapshot points at: the upstreams its subscriptions name
/// and the downstreams its senders connect from, matched against what the saved
/// connections name. Pure URI matching — no server reads; only the returned
/// candidates are worth reading. The snapshot's own node is never returned. Sender
/// rows cannot reintroduce a variant that conninfo user matching already rejected.
pub fn candidates(snapshot: &NodeSnapshot, saved: &[Candidate]) -> Vec<NodeId> {
    let mut out: Vec<NodeId> = Vec::new();
    let mut preferred: Vec<Candidate> = Vec::new();
    for sub in &snapshot.subscriptions {
        let Some(upstream) = &sub.upstream else {
            continue;
        };
        let matches: Vec<(&Candidate, i32)> = saved
            .iter()
            .filter(|candidate| candidate.node != snapshot.node)
            .filter_map(|candidate| conninfo_candidate_score(upstream, candidate).map(|score| (candidate, score)))
            .collect();
        let Some(best) = matches.iter().map(|(_, score)| *score).max() else {
            continue;
        };
        for (candidate, score) in matches {
            if score != best {
                continue;
            }
            if !preferred.iter().any(|preferred| preferred.node == candidate.node) {
                preferred.push(candidate.clone());
            }
            if !out.contains(&candidate.node) {
                out.push(candidate.node.clone());
            }
        }
    }
    for sender in &snapshot.senders {
        let Some(addr) = &sender.client_addr else {
            continue;
        };
        for candidate in saved {
            if candidate.node == snapshot.node || out.contains(&candidate.node) {
                continue;
            }
            if !candidate.host.as_deref().is_some_and(|h| same_host(addr, h)) {
                continue;
            }
            if preferred.iter().any(|preferred| same_candidate_endpoint(preferred, candidate)) {
                continue;
            }
            out.push(candidate.node.clone());
        }
    }
    out
}

/// The saved connections to the snapshot's database, for the fallback when the
/// direct [`candidates`] search finds nobody. Docker DNS and localhost port mappings
/// can hide every direct address even though the peer is saved; its cluster id and
/// slot names can still identify it once read. A snapshot with no replication peers
/// has no reason to read other connections.
pub fn same_database_candidates(snapshot: &NodeSnapshot, saved: &[Candidate]) -> Vec<NodeId> {
    if snapshot.subscriptions.is_empty() && snapshot.senders.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<NodeId> = Vec::new();
    for candidate in saved {
        if candidate.node != snapshot.node
            && candidate.node.database == snapshot.node.database
            && !out.contains(&candidate.node)
        {
            out.push(candidate.node.clone());
        }
    }
    out
}

/// The id of a recovered identity: `host:port/database`, `?` for what no sighting named.
fn unknown_id(host: &Option<String>, port: Option<u16>, database: &Option<String>) -> String {
    format!(
        "{}:{}/{}",
        host.as_deref().map(host_addr).unwrap_or("?"),
        port.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
        database.as_deref().unwrap_or("?")
    )
}

/// Record one sighting of a server no saved connection reached, merging sightings
/// that name the same server (localhost aliases fold, a missing part never
/// contradicts). Answers the id of the unknown node the sighting belongs to.
fn unknown_sighting(
    unknown: &mut Vec<UnknownNode>,
    host: Option<String>,
    port: Option<u16>,
    database: Option<String>,
    user: Option<String>,
    sighting: String,
) -> String {
    let host = host.map(|host| host_addr(&host).to_owned());
    let found = unknown.iter_mut().find(|u| {
        let host_ok = match (&u.host, &host) {
            (Some(a), Some(b)) => same_host(a, b),
            _ => true,
        };
        let port_ok = match (u.port, port) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        let db_ok = match (&u.database, &database) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        host_ok && port_ok && db_ok
    });
    match found {
        Some(u) => {
            if u.host.is_none() {
                u.host = host;
            }
            if u.port.is_none() {
                u.port = port;
            }
            if u.database.is_none() {
                u.database = database;
            }
            if u.user.is_none() {
                u.user = user;
            }
            u.sightings.push(sighting);
            u.id.clone()
        }
        None => {
            let id = unknown_id(&host, port, &database);
            unknown.push(UnknownNode { id: id.clone(), host, port, database, user, sightings: vec![sighting] });
            id
        }
    }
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
    // The network address each subscription's WAL receiver reports, owned by the
    // publisher the subscription matched (or by the unknown node it recovered). A
    // full-mesh seed reports the same peer address again in its own sender rows;
    // this map folds those sightings into one logical peer instead of a duplicate.
    let mut address_owners: Vec<(String, PendingEndpoint)> = Vec::new();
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
                    let publisher = merged[publisher_index].node.clone();
                    if let Some(address) = &sub.sender_host {
                        address_owners.push((address.clone(), PendingEndpoint::Known(publisher.clone())));
                    }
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
                        publisher,
                        subscriber: subscriber.node.clone(),
                        subscription: sub.name.clone(),
                        via,
                        variants,
                    });
                }
                None => match &sub.upstream {
                    // The upstream named an identity no scanned connection answers:
                    // recover what the conninfo knows as an unknown node, and keep
                    // the link as pending until a connection is bound to it.
                    Some(upstream) => {
                        let id = unknown_sighting(
                            &mut detection.unknown,
                            upstream.host.clone(),
                            upstream.port,
                            upstream.dbname.clone(),
                            upstream.user.clone(),
                            format!("subscription {} on {}", sub.name, label(&subscriber.node)),
                        );
                        if let Some(address) = &sub.sender_host {
                            address_owners.push((address.clone(), PendingEndpoint::Unknown(id.clone())));
                        }
                        detection.pending.push(PendingLink {
                            publisher: PendingEndpoint::Unknown(id),
                            subscriber: PendingEndpoint::Known(subscriber.node.clone()),
                            subscription: sub.name.clone(),
                        });
                    }
                    None => detection.unmatched.push((subscriber.node.clone(), sub.name.clone())),
                },
            }
        }
    }
    // The downstream direction: a sender no scanned node answers is an unknown
    // subscriber. Correlate its address with the WAL-receiver addresses above first:
    // in a full mesh the same peer appears once as a conninfo hostname and once as
    // this sender address, and must stay one node with links in both directions.
    for publisher in &merged {
        for sender in &publisher.senders {
            let Some(addr) = &sender.client_addr else {
                continue;
            };
            let seen = merged
                .iter()
                .any(|node| {
                    node.server_addr.as_deref().is_some_and(|a| same_host(a, addr))
                        || node.configured_host.as_deref().is_some_and(|h| same_host(h, addr))
                })
                || address_owners.iter().any(|(owner_addr, owner)| {
                    matches!(owner, PendingEndpoint::Known(_)) && same_host(owner_addr, addr)
                });
            if seen {
                continue;
            }
            let subscription = sender
                .application_name
                .clone()
                .or_else(|| sender.slot_name.clone())
                .unwrap_or_else(|| "?".into());
            let sighting = format!("sender {} on {}", sender.slot_name.as_deref().unwrap_or("?"), label(&publisher.node));
            let mut correlated: Vec<&str> = address_owners
                .iter()
                .filter(|(owner_addr, _)| same_host(owner_addr, addr))
                .filter_map(|(_, owner)| match owner {
                    PendingEndpoint::Unknown(id) => Some(id.as_str()),
                    PendingEndpoint::Known(_) => None,
                })
                .collect();
            correlated.sort_unstable();
            correlated.dedup();
            // More than one unknown owner makes the address ambiguous; keep the
            // sightings separate rather than merging two possible servers by guess.
            let unknown = if correlated.len() == 1 {
                detection.unknown.iter_mut().find(|unknown| unknown.id.as_str() == correlated[0])
            } else {
                None
            };
            let id = match unknown {
                Some(unknown) => {
                    unknown.sightings.push(sighting);
                    unknown.id.clone()
                }
                None => unknown_sighting(&mut detection.unknown, Some(addr.clone()), None, None, None, sighting),
            };
            detection.pending.push(PendingLink {
                publisher: PendingEndpoint::Known(publisher.node.clone()),
                subscriber: PendingEndpoint::Unknown(id),
                subscription,
            });
        }
    }
    if detection.edges.is_empty() {
        let pointing = unresolved_subscriptions(&detection);
        if pointing > 0 {
            detection.warnings.push(format!(
                "{} subscription(s) point at a server that is not among the scanned connections",
                pointing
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
    let pointing = unresolved_subscriptions(detection);
    if pointing > 0 {
        detection.warnings.push(format!(
            "{} subscription(s) point at a server that is not among the scanned connections",
            pointing
        ));
    }
}
