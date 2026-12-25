//! The scheduled health run of a saved replication group: the same constant checks the
//! page's Check now runs, over every node of the group, with the run recorded in the
//! group's history ([`engine_storage::replication::add_run`]).
//!
//! Read-only, like the page: a monitor never writes to a server. A node that cannot be
//! read is a failed run with the reason, not a silent skip; the nodes after it still run
//! so one sick server does not hide the others. The cancel flag is honoured between
//! nodes (each read is one quick round trip; a mid-read cancel is the driver's own).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::checks::{self, NodeHealth};
use super::model::NodeId;
use crate::app::dashboard::replication::Level;
use crate::app::dashboard::{release, with_session, Cancel, SessionSource, Slot};
use engine_storage::replication::{add_run, GroupRun};

/// What one monitored run found, before it is recorded.
#[derive(Debug)]
pub(in crate::app) struct MonitorOutcome {
    /// The health of each node that answered, in group order.
    pub(in crate::app) health: Vec<(NodeId, NodeHealth)>,
    /// What the reads could not tell, across the nodes.
    pub(in crate::app) notes: Vec<String>,
    /// The worst level of any node that answered.
    pub(in crate::app) worst: Level,
    /// The one-line summary the task history keeps.
    pub(in crate::app) message: String,
    /// `ok`, `failed` or `cancelled` — the outcome the run history keeps.
    pub(in crate::app) outcome: &'static str,
}

/// The node's full explanation list: its read notes plus every subscription and slot
/// warning, each prefixed with the object it belongs to, so a recorded run says why a
/// node is orange or red.
fn explain(health: &checks::NodeHealth) -> Vec<String> {
    let mut notes = health.notes.clone();
    for subscription in &health.subscriptions {
        notes.extend(subscription.warnings.iter().map(|warning| format!("subscription {}: {warning}", subscription.name)));
    }
    for slot in &health.slots {
        notes.extend(slot.warnings.iter().map(|warning| format!("slot {}: {warning}", slot.name)));
    }
    notes
}

/// Runs the health checks of every node and records the run. Blocking: call it off the
/// UI thread. `Err` is a refusal before anything ran (the group is gone); a node that
/// fails is inside the outcome, with the run recorded as failed.
pub(in crate::app) fn run_health_work(
    db: &Path,
    group_id: &str,
    started_by: &str,
    started_at: f64,
    nodes: Vec<(NodeId, Result<SessionSource, String>)>,
    cancelled: Arc<AtomicBool>,
) -> Result<MonitorOutcome, String> {
    let started = std::time::Instant::now();
    let mut health = Vec::with_capacity(nodes.len());
    let mut notes = Vec::new();
    let mut worst = Level::Normal;
    let mut failed: Option<String> = None;
    let mut cancelled_run = false;
    for (id, source) in nodes {
        if cancelled.load(Ordering::SeqCst) {
            cancelled_run = true;
            break;
        }
        let mut slot = Slot::default();
        let reads = with_session(&slot, source, &Cancel::default(), |live| {
            let (session, _) = live.session();
            checks::node_health_of(session)
        });
        release(&mut slot);
        match reads {
            Ok(node_health) => {
                notes.extend(explain(&node_health));
                worst = worst.max(node_health.level);
                health.push((id, node_health));
            }
            Err(error) => {
                let message = match error {
                    crate::sql_account::catalog::ReadError::Denied(text)
                    | crate::sql_account::catalog::ReadError::Failed(text)
                    | crate::sql_account::catalog::ReadError::Malformed(text) => text,
                };
                notes.push(format!("{}: {message}", id.connection_id));
                failed = Some(format!("{}: {message}", id.connection_id));
            }
        }
    }
    let outcome = if cancelled_run {
        "cancelled"
    } else if failed.is_some() {
        "failed"
    } else {
        "ok"
    };
    let message = match (&failed, cancelled_run) {
        (Some(reason), _) => format!("{reason}"),
        (None, true) => "cancelled".to_string(),
        (None, false) => {
            let level = match worst {
                Level::Normal => "ok",
                Level::Warn => "warning",
                Level::Crit => "critical",
            };
            format!("{} nodes checked, worst: {level}", health.len())
        }
    };
    let result_json = serde_json::Value::Array(
        health
            .iter()
            .map(|(id, health)| {
                serde_json::json!({
                    "connection_id": id.connection_id,
                    "database": id.database,
                    "level": format!("{:?}", health.level),
                    "subscriptions": health.subscriptions.len(),
                    "notes": explain(health),
                    "publications": health
                        .publications
                        .iter()
                        .map(|publication| serde_json::json!({"name": publication.name, "all_tables": publication.all_tables, "tables": publication.tables}))
                        .collect::<Vec<_>>(),
                    "subscription_list": health
                        .subscriptions
                        .iter()
                        .map(|subscription| serde_json::json!({"name": subscription.name, "enabled": subscription.enabled, "ongoing": checks::subscription_ongoing(subscription)}))
                        .collect::<Vec<_>>(),
                    "senders": checks::active_senders(&health.slots),
                    "sequences": health
                        .sequences
                        .iter()
                        .map(|sequence| serde_json::json!({"schema": sequence.schema, "name": sequence.name, "last_value": sequence.last_value, "increment_by": sequence.increment_by}))
                        .collect::<Vec<_>>(),
                    "origins": health
                        .origins
                        .iter()
                        .map(|origin| serde_json::json!({"external_id": origin.external_id, "remote_lsn": origin.remote_lsn, "local_lsn": origin.local_lsn}))
                        .collect::<Vec<_>>(),
                    "tables": health
                        .tables
                        .iter()
                        .map(|table| serde_json::json!({"schema": table.schema, "name": table.name, "rows": table.rows}))
                        .collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
    .to_string();
    let run = GroupRun {
        id: 0,
        group_id: group_id.to_string(),
        kind: "health".to_string(),
        started_at,
        duration_ms: started.elapsed().as_millis() as i64,
        outcome: outcome.to_string(),
        started_by: started_by.to_string(),
        result_json,
        message: message.clone(),
    };
    add_run(db, &run).map_err(|error| error.to_string())?;
    Ok(MonitorOutcome { health, notes, worst, message, outcome })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::dashboard::{DashSession, Injected};
    use crate::sql_account::catalog::{ReadError, TextRows};

    struct Fake {
        answers: Vec<(&'static str, Result<TextRows, ReadError>)>,
    }

    impl DashSession for Fake {
        fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
            for (needle, answer) in &self.answers {
                if sql.contains(needle) {
                    return answer.clone();
                }
            }
            Err(ReadError::Malformed(format!("no answer for: {sql}")))
        }

        fn redis_info(&mut self) -> Result<String, ReadError> {
            Err(ReadError::Malformed("not Redis".into()))
        }

        fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
            Err(ReadError::Malformed("not Mongo".into()))
        }

        /// The scripted health reply: the constant reads through the engine's parser,
        /// serialized as the driver's reply, so the monitor under test goes through
        /// the driver adapter.
        fn driver_replication_health(&mut self) -> Option<Result<serde_json::Value, ReadError>> {
            let rows = checks::CheckRows {
                identity: self.rows(checks::IDENTITY_SQL),
                cluster: self.rows(checks::CLUSTER_SQL),
                subscriptions: self.rows(checks::SUBSCRIPTIONS_SQL),
                workers: self.rows(checks::WORKERS_SQL),
                errors: self.rows(checks::ERRORS_SQL),
                slots: self.rows(checks::SLOTS_SQL),
                origins: self.rows(checks::ORIGINS_SQL),
                sequences: self.rows(checks::SEQUENCES_SQL),
                publications: self.rows(checks::PUBLICATIONS_SQL),
                tables: self.rows(checks::TABLES_SQL),
            };
            let health = checks::node_health(&rows);
            Some(Ok(serde_json::to_value(health).expect("the health serializes")))
        }
    }

    fn row(cells: &[&str]) -> Vec<Option<String>> {
        cells.iter().map(|cell| Some((*cell).to_owned())).collect()
    }

    fn source(answers: Vec<(&'static str, Result<TextRows, ReadError>)>) -> Result<SessionSource, String> {
        Ok(SessionSource::Injected(Arc::new(Injected {
            make: Box::new(move || Box::new(Fake { answers: answers.clone() }) as Box<dyn DashSession>),
            clock: Arc::new(|| 0.0),
        })))
    }

    fn healthy() -> Vec<(&'static str, Result<TextRows, ReadError>)> {
        vec![
            (checks::IDENTITY_SQL, Ok(vec![row(&["shop", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])])),
            (checks::CLUSTER_SQL, Ok(vec![row(&["111"])])),
            (checks::SUBSCRIPTIONS_SQL, Ok(vec![])),
            (checks::WORKERS_SQL, Ok(vec![])),
            (checks::ERRORS_SQL, Ok(vec![])),
            (checks::SLOTS_SQL, Ok(vec![])),
            (checks::ORIGINS_SQL, Ok(vec![])),
            (checks::SEQUENCES_SQL, Ok(vec![])),
            (checks::TABLES_SQL, Ok(vec![])),
        ]
    }

    fn node(connection: &str) -> NodeId {
        NodeId { connection_id: connection.into(), database: "shop".into() }
    }

    fn temp_db() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("tablex-monitor-test-{}", uuid::Uuid::new_v4())).join("app.db")
    }

    #[test]
    fn a_healthy_group_runs_ok_and_records_the_run() {
        let db = temp_db();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let nodes = vec![(node("conn-a"), source(healthy())), (node("conn-b"), source(healthy()))];
        let outcome = run_health_work(&db, "group-1", "schedule", 1000.0, nodes, Arc::new(AtomicBool::new(false))).expect("the run works");
        assert_eq!(outcome.outcome, "ok");
        assert_eq!(outcome.worst, Level::Normal);
        assert_eq!(outcome.health.len(), 2);
        assert!(outcome.message.contains("2 nodes checked"), "{}", outcome.message);
        // The run is in the group's history.
        let runs = engine_storage::replication::runs(&db, "group-1").expect("the history reads");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].kind, "health");
        assert_eq!(runs[0].outcome, "ok");
        assert_eq!(runs[0].started_by, "schedule");
        assert!(runs[0].result_json.contains("conn-a"), "{}", runs[0].result_json);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_node_that_fails_makes_the_run_failed_but_the_others_still_run() {
        let db = temp_db();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let nodes = vec![
            (node("conn-a"), source(healthy())),
            (node("conn-b"), Err("the connection is closed".to_string())),
            (node("conn-c"), source(healthy())),
        ];
        let outcome = run_health_work(&db, "group-1", "manual", 1000.0, nodes, Arc::new(AtomicBool::new(false))).expect("the run works");
        assert_eq!(outcome.outcome, "failed");
        assert_eq!(outcome.health.len(), 2, "conn-c still ran: {:?}", outcome.health);
        assert!(outcome.message.contains("conn-b"), "{}", outcome.message);
        let runs = engine_storage::replication::runs(&db, "group-1").expect("the history reads");
        assert_eq!(runs[0].outcome, "failed");
        assert_eq!(runs[0].started_by, "manual");
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_cancelled_flag_stops_the_run_between_nodes() {
        let db = temp_db();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let cancelled = Arc::new(AtomicBool::new(true));
        let nodes = vec![(node("conn-a"), source(healthy()))];
        let outcome = run_health_work(&db, "group-1", "manual", 1000.0, nodes, cancelled).expect("the run works");
        assert_eq!(outcome.outcome, "cancelled");
        assert!(outcome.health.is_empty(), "no node ran: {:?}", outcome.health);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_warning_level_is_reported_in_the_message() {
        let db = temp_db();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let mut answers = healthy();
        // A disabled subscription warns.
        answers[2] = (checks::SUBSCRIPTIONS_SQL, Ok(vec![row(&["sub", "f", "none", "slot", "f", "pub"])]));
        // Mutation state rides along: a sequence and an origin's replay progress.
        answers[6] = (checks::ORIGINS_SQL, Ok(vec![row(&["origin_1", "0/1000", "0/2000"])]));
        answers[7] = (checks::SEQUENCES_SQL, Ok(vec![row(&["public", "my_seq", "42", "3"])]));
        answers[8] = (checks::TABLES_SQL, Ok(vec![row(&["public", "orders", "5000"])]));
        let nodes = vec![(node("conn-a"), source(answers))];
        let outcome = run_health_work(&db, "group-1", "manual", 1000.0, nodes, Arc::new(AtomicBool::new(false))).expect("the run works");
        assert_eq!(outcome.outcome, "ok");
        assert_eq!(outcome.worst, Level::Warn);
        assert!(outcome.message.contains("warning"), "{}", outcome.message);
        // The warning is explained in the run's notes, prefixed with its object.
        assert!(
            outcome.notes.iter().any(|note| note.contains("subscription sub") && note.contains("disabled")),
            "{:?}",
            outcome.notes
        );
        let runs = engine_storage::replication::runs(&db, "group-1").expect("the history reads");
        assert!(runs[0].result_json.contains("subscription sub"), "{}", runs[0].result_json);
        assert!(runs[0].result_json.contains("disabled"), "{}", runs[0].result_json);
        // The Objects view's data rides along: the subscription list and the senders.
        assert!(runs[0].result_json.contains("subscription_list"), "{}", runs[0].result_json);
        assert!(runs[0].result_json.contains("\"ongoing\":false"), "{}", runs[0].result_json);
        assert!(runs[0].result_json.contains("\"senders\":0"), "{}", runs[0].result_json);
        assert!(runs[0].result_json.contains("my_seq"), "{}", runs[0].result_json);
        assert!(runs[0].result_json.contains("\"increment_by\":3"), "{}", runs[0].result_json);
        assert!(runs[0].result_json.contains("origin_1"), "{}", runs[0].result_json);
        assert!(runs[0].result_json.contains("orders"), "{}", runs[0].result_json);
        assert!(runs[0].result_json.contains("\"rows\":5000"), "{}", runs[0].result_json);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }
}
