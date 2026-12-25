//! App compatibility re-exports for the engine's PostgreSQL discovery logic, and the
//! one place that reads a node's discovery snapshot: through the driver's
//! `replication.discovery` export. A session whose driver does not serve the
//! capability is an error; there is no linked read behind it.

pub(in crate::app) use engine_replication::discover::*;

use super::model::NodeId;
use crate::app::dashboard::DashSession;
use crate::sql_account::catalog::ReadError;

/// The discovery snapshot of one node through one session, through the driver's
/// `replication.discovery` export. Blocking: call off the UI thread. Failed reads are
/// notes, never a failed scan.
pub(in crate::app) fn snapshot_of(
    session: &mut dyn DashSession,
    node: NodeId,
    configured_host: Option<String>,
    configured_port: Option<u16>,
    notes: &mut Vec<String>,
) -> Result<NodeSnapshot, ReadError> {
    let request = DiscoverRequest { node: node.clone(), configured_host: configured_host.clone(), configured_port };
    let request = serde_json::to_value(&request)
        .map_err(|error| ReadError::Malformed(format!("the discovery request did not serialize: {error}")))?;
    let reply = session
        .driver_replication_discover(&request)
        .ok_or_else(|| ReadError::Malformed("the session's driver does not serve replication.discovery".into()))?;
    reply.and_then(|value| snapshot_from_driver(value, notes))
}

/// Parses the driver's `replication.discovery` reply value into the node snapshot,
/// extending `notes` with the reply's own notes.
pub(in crate::app) fn snapshot_from_driver(value: serde_json::Value, notes: &mut Vec<String>) -> Result<NodeSnapshot, ReadError> {
    let reply: DiscoverReply = serde_json::from_value(value)
        .map_err(|error| ReadError::Malformed(format!("the driver's discovery reply did not parse: {error}")))?;
    notes.extend(reply.notes);
    Ok(reply.snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_driver_discovery_reply_parses() {
        let snapshot = NodeSnapshot {
            node: NodeId { connection_id: "a".into(), database: "shop".into() },
            configured_host: Some("pg1".into()),
            configured_port: Some(5432),
            ..Default::default()
        };
        let reply = DiscoverReply { snapshot: snapshot.clone(), notes: vec!["a note".into()] };
        let value = serde_json::to_value(&reply).expect("the reply serializes");
        let mut notes = Vec::new();
        assert_eq!(snapshot_from_driver(value, &mut notes).expect("the reply parses"), snapshot);
        assert_eq!(notes, vec!["a note".to_string()], "the reply's notes travel");
        // Unknown keys are ignored (the wire form is lenient), a non-object is not.
        let mut notes = Vec::new();
        assert!(snapshot_from_driver(serde_json::json!({"snapshot": {}, "future": true}), &mut notes).is_ok());
        assert!(snapshot_from_driver(serde_json::json!("not an object"), &mut notes).is_err());
    }
}
