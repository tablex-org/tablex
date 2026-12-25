//! Auto-detection of replication links between saved connections: constant SQL on
//! The discovery wire types and the link detection over per-node snapshots.
//!
//! The PostgreSQL reads and the snapshot parser — the constant `SELECT`s on the
//! system views and the pure functions from the rows to a [`NodeSnapshot`] — live
//! in the driver (`dbengine-postgres::replication::discover`), which serves them
//! behind the `replication.discovery` export. `subconninfo` can hold a
//! plain-text password there, so it is read on its own and only a superuser gets
//! it: the password is never parsed into [`Conninfo`] and never kept.
//!
//! This module re-exports the wire types and the detection machinery from
//! [`crate::detect`], which the app runs over every node's snapshot at once.
//! Matching is heuristic (tunnels, `localhost` aliases, DNS names), so a detection
//! proposes and a person confirms; nothing is saved without that.

#[cfg(test)]
use crate::model::{NodeId, Topology};

pub use engine_driver_api::replication::discover::{same_host, Conninfo, DiscoverReply, DiscoverRequest, NodeSnapshot, SenderSnapshot, SubSnapshot};
pub use crate::detect::{detect, DetectedNode, Detection, Edge, MatchVia};

#[cfg(test)]
mod tests {
    use super::*;

    fn node(connection: &str, host: &str) -> NodeSnapshot {
        NodeSnapshot {
            node: NodeId { connection_id: connection.into(), database: "shop".into() },
            configured_host: Some(host.into()),
            configured_port: Some(5432),
            ..Default::default()
        }
    }

    fn sub(name: &str, upstream_host: &str, origin: &str) -> SubSnapshot {
        SubSnapshot {
            name: name.into(),
            enabled: true,
            origin: origin.into(),
            slot_name: Some(format!("slot_{name}")),
            upstream: Some(Conninfo {
                host: Some(upstream_host.into()),
                port: Some(5432),
                dbname: Some("shop".into()),
                user: Some("repl".into()),
            }),
        }
    }

    fn mesh() -> Vec<NodeSnapshot> {
        let mut a = node("a", "h1.example.com");
        let mut b = node("b", "h2.example.com");
        let mut c = node("c", "h3.example.com");
        a.subscriptions = vec![sub("sub_b", "h2.example.com", "none"), sub("sub_c", "h3.example.com", "none")];
        b.subscriptions = vec![sub("sub_a", "h1.example.com", "none"), sub("sub_c", "h3.example.com", "none")];
        c.subscriptions = vec![sub("sub_a", "h1.example.com", "none"), sub("sub_b", "h2.example.com", "none")];
        vec![a, b, c]
    }

    #[test]
    fn a_full_mesh_is_detected_with_exact_matches() {
        let detection = detect(&mesh());
        assert_eq!(detection.edges.len(), 6);
        assert!(detection.edges.iter().all(|edge| edge.via == MatchVia::ConninfoExact));
        assert_eq!(detection.topology, Some(Topology::FullMesh));
        assert!(detection.unmatched.is_empty());
        assert!(detection.warnings.is_empty(), "{:?}", detection.warnings);
    }

    #[test]
    fn a_mutual_pair_with_origin_any_warns_about_the_loop() {
        let mut snapshots = mesh();
        snapshots[0].subscriptions[0].origin = "any".into();
        let detection = detect(&snapshots);
        assert!(detection.warnings.iter().any(|warning| warning.contains("ping-pong")), "{:?}", detection.warnings);
    }

    #[test]
    fn a_ring_is_detected_and_warned_about() {
        let mut a = node("a", "h1.example.com");
        let mut b = node("b", "h2.example.com");
        let mut c = node("c", "h3.example.com");
        a.subscriptions = vec![sub("sub_c", "h3.example.com", "none")];
        b.subscriptions = vec![sub("sub_a", "h1.example.com", "none")];
        c.subscriptions = vec![sub("sub_b", "h2.example.com", "none")];
        let detection = detect(&[a, b, c]);
        assert_eq!(detection.edges.len(), 3);
        assert_eq!(detection.topology, Some(Topology::Ring));
        assert!(detection.warnings.iter().any(|warning| warning.contains("first hop")), "{:?}", detection.warnings);
    }

    #[test]
    fn the_slot_name_is_the_fallback_when_conninfo_is_not_readable() {
        let mut publisher = node("a", "h1.example.com");
        publisher.senders = vec![SenderSnapshot {
            slot_name: Some("slot_sub_b".into()),
            application_name: None,
            client_addr: Some("10.0.0.2".into()),
            client_port: Some(5432),
            state: "streaming".into(),
        }];
        let mut subscriber = node("b", "h2.example.com");
        subscriber.subscriptions = vec![SubSnapshot {
            name: "sub_b".into(),
            enabled: true,
            origin: "none".into(),
            slot_name: Some("slot_sub_b".into()),
            upstream: None,
        }];
        let detection = detect(&[publisher, subscriber]);
        assert_eq!(detection.edges.len(), 1);
        assert_eq!(detection.edges[0].via, MatchVia::SlotName);
        assert_eq!(detection.edges[0].publisher.connection_id, "a");
    }

    #[test]
    fn the_sender_address_is_the_last_fallback() {
        let mut publisher = node("a", "h1.example.com");
        publisher.senders = vec![SenderSnapshot {
            slot_name: Some("other_slot".into()),
            application_name: None,
            client_addr: Some("127.0.0.1".into()),
            client_port: None,
            state: "streaming".into(),
        }];
        let mut subscriber = node("b", "localhost");
        subscriber.server_addr = Some("127.0.0.1".into());
        subscriber.subscriptions = vec![SubSnapshot {
            name: "sub_b".into(),
            enabled: true,
            origin: "none".into(),
            slot_name: Some("slot_sub_b".into()),
            upstream: None,
        }];
        let detection = detect(&[publisher, subscriber]);
        assert_eq!(detection.edges.len(), 1);
        assert_eq!(detection.edges[0].via, MatchVia::SenderAddr, "localhost and 127.0.0.1 are the same host");
    }

    #[test]
    fn an_upstream_outside_the_scanned_nodes_is_unmatched() {
        let mut snapshots = mesh();
        snapshots[0].subscriptions[0].upstream.as_mut().unwrap().host = Some("unknown.example.com".into());
        let detection = detect(&snapshots);
        assert_eq!(detection.unmatched.len(), 1);
        assert_eq!(detection.unmatched[0].1, "sub_b");
        assert!(detection.warnings.iter().any(|warning| warning.contains("not among the scanned")));
        assert_eq!(detection.edges.len(), 5);
    }

    #[test]
    fn two_nodes_of_one_cluster_are_noted() {
        // Two databases on one cluster stay separate nodes (slots are cluster-wide) and warn.
        let mut snapshots = mesh();
        snapshots[1].node.database = "warehouse".into();
        snapshots[0].cluster = Some("7123".into());
        snapshots[1].cluster = Some("7123".into());
        let detection = detect(&snapshots);
        assert!(detection.warnings.iter().any(|warning| warning.contains("same cluster")), "{:?}", detection.warnings);
    }

    #[test]
    fn two_connections_to_one_server_are_one_node_with_variants() {
        // The same server scanned through two credentials (owner and admin) is one node:
        // its subscriptions merge by name and the link lists every connection that saw it.
        let mut owner = node("owner-a", "h1.example.com");
        let mut admin = node("admin-a", "h1.example.com");
        owner.subscriptions = vec![sub("sub_b", "h2.example.com", "none")];
        admin.subscriptions = vec![sub("sub_b", "h2.example.com", "none")];
        let b = node("b", "h2.example.com");
        let detection = detect(&[owner, admin, b]);
        assert_eq!(detection.nodes.len(), 2, "{:?}", detection.nodes);
        assert_eq!(detection.nodes[0].members.len(), 2, "{:?}", detection.nodes);
        assert_eq!(detection.edges.len(), 1, "one link, not two: {:?}", detection.edges);
        let edge = &detection.edges[0];
        assert_eq!(edge.subscription, "sub_b");
        assert_eq!(edge.via, MatchVia::ConninfoExact);
        assert_eq!(edge.variants.len(), 3, "both subscriber connections and the publisher: {:?}", edge.variants);
        assert!(edge.variants.iter().any(|id| id.connection_id == "owner-a"), "{:?}", edge.variants);
        assert!(edge.variants.iter().any(|id| id.connection_id == "admin-a"), "{:?}", edge.variants);
        assert!(edge.variants.iter().any(|id| id.connection_id == "b"), "{:?}", edge.variants);
    }

    #[test]
    fn no_edges_means_no_topology() {
        let detection = detect(&[node("a", "h1.example.com")]);
        assert!(detection.edges.is_empty());
        assert_eq!(detection.topology, None);
    }

    #[test]
    fn the_discovery_wire_form_round_trips() {
        // The driver's reply parses back into the same snapshot, upstream included,
        // and unknown keys are ignored (the wire form is lenient).
        let mut snap = node("a", "pg1");
        snap.subscriptions.push(sub("sub_a", "pg2", "none"));
        snap.senders.push(SenderSnapshot {
            slot_name: Some("slot_b".into()),
            application_name: Some("sub_b".into()),
            client_addr: Some("10.0.0.2".into()),
            client_port: Some(5432),
            state: "streaming".into(),
        });
        let reply = DiscoverReply { snapshot: snap.clone(), notes: vec!["a note".into()] };
        let value = serde_json::to_value(&reply).expect("the reply serializes");
        let parsed: DiscoverReply = serde_json::from_value(value).expect("the reply parses");
        assert_eq!(parsed, reply);
        // No password ever travels: the conninfo wire form has no secret key.
        let upstream = &parsed.snapshot.subscriptions[0].upstream.clone().expect("the upstream");
        let value = serde_json::to_value(upstream).expect("the conninfo serializes");
        let mut keys: Vec<&str> = value.as_object().expect("an object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["dbname", "host", "port", "user"], "no password ever travels: {keys:?}");
        // The request round-trips too, and a bare {} is a valid (empty) request.
        let request = DiscoverRequest {
            node: NodeId { connection_id: "a".into(), database: "shop".into() },
            configured_host: Some("pg1".into()),
            configured_port: Some(5432),
        };
        let value = serde_json::to_value(&request).expect("the request serializes");
        let parsed: DiscoverRequest = serde_json::from_value(value).expect("the request parses");
        assert_eq!(parsed, request);
        let empty: DiscoverRequest = serde_json::from_value(serde_json::json!({})).expect("{} parses");
        assert_eq!(empty, DiscoverRequest::default());
    }
}
