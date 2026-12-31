//! App compatibility re-exports for the engine's PostgreSQL health checks, and the
//! one place that reads a node's health: through the driver's `replication.health`
//! export. A session whose driver does not serve the capability is an error; there
//! is no linked read behind it.

pub(in crate::app) use engine_replication::checks::*;
/// Test builds only: the scripted-session mocks run their row fixtures through the
/// driver's own dialect module — the same parsers `replication.health` serves — so the
/// re-export widens to it. Production builds see only the wire types above; any
/// production use of the dialect would fail the non-test build.
#[cfg(test)]
pub(in crate::app) use dbengine_postgres::replication::checks::*;

use crate::app::dashboard::DashSession;
use crate::sql_account::catalog::ReadError;

/// The node health of one explicitly requested database, through the driver's
/// `replication.health` export. Blocking: call off the UI thread.
pub(in crate::app) fn node_health_of(session: &mut dyn DashSession, database: &str) -> Result<NodeHealth, ReadError> {
    let reply = session
        .driver_replication_health(database)
        .ok_or_else(|| ReadError::Malformed("the session's driver does not serve replication.health".into()))?;
    reply.and_then(node_health_from_driver)
}

/// Parses the driver's `replication.health` reply value into the node health.
pub(in crate::app) fn node_health_from_driver(value: serde_json::Value) -> Result<NodeHealth, ReadError> {
    serde_json::from_value(value).map_err(|error| ReadError::Malformed(format!("the driver's health reply did not parse: {error}")))
}

/// The server's words of a failed read, without the wrapper.
pub(in crate::app) fn read_error_text(error: ReadError) -> String {
    match error {
        ReadError::Denied(message) | ReadError::Failed(message) | ReadError::Malformed(message) => message,
    }
}

/// A `pg_subscription` row in the version-tolerant JSON form the driver reads.
/// App fixtures use this instead of the removed positional column layout.
#[cfg(test)]
pub(in crate::app) fn subscription_fixture(
    name: &str,
    enabled: bool,
    origin: Option<&str>,
    slot: &str,
    disable_on_error: Option<bool>,
    publications: &[&str],
) -> Vec<Option<String>> {
    let mut value = serde_json::json!({
        "subname": name,
        "subenabled": enabled,
        "subslotname": slot,
        "subpublications": publications,
    });
    let object = value.as_object_mut().expect("the fixture is an object");
    if let Some(origin) = origin {
        object.insert("suborigin".into(), serde_json::json!(origin));
    }
    if let Some(disable_on_error) = disable_on_error {
        object.insert("subdisableonerr".into(), serde_json::json!(disable_on_error));
    }
    vec![Some(value.to_string())]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_driver_health_reply_parses() {
        let health = NodeHealth::default();
        let value = serde_json::to_value(&health).expect("the health serializes");
        assert_eq!(node_health_from_driver(value).expect("the reply parses"), health);
        // Unknown keys are ignored (the wire form is lenient), a non-object is not.
        assert!(node_health_from_driver(serde_json::json!({"future": true})).is_ok());
        assert!(node_health_from_driver(serde_json::json!("not an object")).is_err());
    }
}
