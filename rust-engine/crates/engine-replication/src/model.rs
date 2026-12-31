//! The replication group as data: the nodes (saved connections) that replicate to each
//! other and the topology between them, as the versioned JSON body
//! this module writes into `engine_storage::replication` (with the `records` feature).
//!
//! * A node names a saved connection and a database on it, and never holds a credential:
//!   the connection's own saved credentials are used when a run needs them. Two databases
//!   of one server are two nodes — logical replication runs between databases, not
//!   servers.
//! * `Topology` derives the directed pairs of a full mesh or a ring; `Custom` keeps the
//!   pairs stored in the body. Warnings that belong to one engine (vanilla PostgreSQL
//!   logical replication does not propagate a change around a ring past the first hop)
//!   are the dialect's job, not this model's.
//! * The body is read and written like a task's settings (`tasks`):
//!   the keys this build does not know stay when the group is saved again, so a group a
//!   newer build wrote is not damaged.
//!
//! No window, no session, no statement: health checks and explicit topology editing
//! are later modules over this data.

use serde_json::{Map, Value};

#[cfg(feature = "records")]
use engine_connect::records::ConnectionKind;
#[cfg(feature = "records")]
use engine_storage::replication::GroupRecord;

pub use engine_driver_api::replication::model::{GroupBody, NodeId, NodeRef, Pair, Topology};

/// The version of the body object this build writes (the `v` key).
pub const BODY_VERSION: u32 = 1;


/// A stored group, read. Record reading needs the `records` feature (the app builds
/// with it; the driver does not).
#[cfg(feature = "records")]
#[derive(Debug, Clone)]
pub struct Group {
    pub record: GroupRecord,
    pub kind: ConnectionKind,
    pub body: GroupBody,
}

#[cfg(feature = "records")]
impl Group {
    /// `None` for a family or body version this build does not know: the group stays
    /// in the database as it is, as a task of an unknown kind does. Missing `v` is v1.
    pub fn from_record(record: GroupRecord) -> Option<Self> {
        let kind = ConnectionKind::from_persisted(&record.family)?;
        let value: Value = serde_json::from_str(&record.body_json).unwrap_or(Value::Null);
        let version = value.get("v").and_then(Value::as_u64).unwrap_or(1);
        if version != 1 {
            return None;
        }
        let body = serde_json::from_value(value).unwrap_or_default();
        Some(Self { record, kind, body })
    }
}

/// `body` written over the JSON it was read from (`previous`): its keys replace the old
/// ones, the keys it does not have stay, so a group a newer build wrote is not damaged.
/// This is the v1 writer; a newer versioned document is returned unchanged rather than
/// silently downgraded.
pub fn body_json(previous: Option<&str>, body: &GroupBody) -> String {
    if let Some(previous) = previous {
        if let Ok(value) = serde_json::from_str::<Value>(previous) {
            if value.get("v").and_then(Value::as_u64).is_some_and(|version| version != 1) {
                return previous.to_string();
            }
        }
    }
    let mut object = previous.and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok()).unwrap_or_default();
    if let Ok(Value::Object(new)) = serde_json::to_value(body) {
        object.extend(new);
    }
    object.insert("v".into(), Value::from(BODY_VERSION));
    Value::Object(object).to_string()
}


#[cfg(test)]
mod tests {
    use super::*;

    fn node(connection: &str, database: &str) -> NodeRef {
        NodeRef { connection_id: connection.into(), database: database.into() }
    }

    fn make_body(topology: Topology, nodes: Vec<NodeRef>) -> GroupBody {
        GroupBody { nodes, topology, pairs: Vec::new() }
    }

    #[test]
    fn a_mesh_pairs_every_node_with_every_other_in_both_directions() {
        let body = make_body(Topology::FullMesh, vec![node("a", "db"), node("b", "db"), node("c", "db")]);
        let pairs = body.pairs();
        assert_eq!(pairs.len(), 6);
        assert!(pairs.contains(&Pair { publisher: node("a", "db").id(), subscriber: node("b", "db").id() }));
        assert!(pairs.contains(&Pair { publisher: node("b", "db").id(), subscriber: node("a", "db").id() }));
        assert!(body.problems().is_empty());
    }

    #[test]
    fn two_databases_of_one_connection_are_two_nodes() {
        let body = make_body(Topology::FullMesh, vec![node("a", "db1"), node("a", "db2")]);
        assert_eq!(body.pairs().len(), 2, "each database replicates to the other");
        assert!(body.problems().is_empty());
        let duplicate = make_body(Topology::FullMesh, vec![node("a", "db1"), node("a", "db1")]);
        assert!(duplicate.problems().iter().any(|problem| problem.contains("twice")));
    }

    #[test]
    fn a_ring_cycles_and_a_ring_of_two_is_a_bidirectional_pair() {
        let ring = make_body(Topology::Ring, vec![node("a", "db"), node("b", "db"), node("c", "db")]);
        let pairs = ring.pairs();
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs[2].subscriber, node("a", "db").id(), "the last replicates to the first");
        assert!(ring.problems().is_empty());
        let two = make_body(Topology::Ring, vec![node("a", "db"), node("b", "db")]);
        assert_eq!(two.pairs().len(), 2);
        assert!(two.problems().is_empty());
    }

    #[test]
    fn a_custom_topology_keeps_its_pairs_and_validates_them() {
        let mut custom = make_body(Topology::Custom, vec![node("a", "db"), node("b", "db")]);
        assert!(custom.problems().iter().any(|problem| problem.contains("at least one pair")));
        custom.pairs = vec![Pair { publisher: node("a", "db").id(), subscriber: node("b", "db").id() }];
        assert_eq!(custom.pairs().len(), 1);
        assert!(custom.problems().is_empty());
        custom.pairs.push(Pair { publisher: node("a", "db").id(), subscriber: node("ghost", "db").id() });
        assert!(custom.problems().iter().any(|problem| problem.contains("ghost")));
    }

    #[test]
    fn too_few_nodes_is_a_problem() {
        let one = make_body(Topology::FullMesh, vec![node("a", "db")]);
        assert!(one.problems().iter().any(|problem| problem.contains("at least two")));
        assert!(one.pairs().is_empty());
    }

    #[test]
    fn the_body_json_keeps_the_keys_a_newer_build_wrote() {
        let body = make_body(Topology::FullMesh, vec![node("a", "db"), node("b", "db")]);
        let previous = r#"{"v":1,"nodes":[],"future":{"keep":true}}"#;
        let written = body_json(Some(previous), &body);
        let value: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(value["v"], serde_json::json!(BODY_VERSION));
        assert_eq!(value["future"], serde_json::json!({"keep": true}), "the unknown key stays");
        let read: GroupBody = serde_json::from_str(&written).unwrap();
        assert_eq!(read, body, "the body round-trips");
        let again = body_json(Some(&written), &body);
        assert_eq!(serde_json::from_str::<Value>(&again).unwrap(), value, "writing twice changes nothing");
    }

    #[cfg(feature = "records")]
    #[test]
    fn a_record_of_an_unknown_family_is_left_alone() {        let record = |family: &str, json: &str| GroupRecord {
            id: "g".into(),
            name: "g".into(),
            family: family.into(),
            body_json: json.into(),
            created_at: 1.0,
            updated_at: 1.0,
        };
        assert!(Group::from_record(record("a_future_engine", "{}")).is_none());
        let group = Group::from_record(record("postgresql", r#"{"v":1,"topology":"ring","nodes":[{"connection_id":"a","database":"db"}]}"#)).unwrap();
        assert_eq!(group.kind, ConnectionKind::Postgres);
        assert_eq!((group.record.name.as_str(), group.record.family.as_str()), ("g", "postgresql"), "the record comes through");
        assert_eq!(group.body.topology, Topology::Ring);
        let broken = Group::from_record(record("postgresql", "not json")).unwrap();
        assert_eq!(broken.body, GroupBody::default(), "a body that does not parse reads as the default, never as a failure");
    }
}
