//! The read-only health checks of a replication group's nodes: constant SQL on
//! PostgreSQL system views and pure parsers over the rows they return.
//!
//! Every statement is a constant `SELECT` on system views: nothing here writes.
//! Each check is read on its own, so a read the account may not make is a note in
//! the health, never a failed check. The wire types live in
//! `engine_driver_api::replication::checks`; this module is the SQL and the parsers.

use engine_driver_api::replication::checks::{
    Identity, NodeHealth, OriginHealth, PublicationHealth, SequenceHealth, SlotHealth, SubscriptionHealth, TableHealth, WorkerHealth,
};
use engine_driver_api::replication::{retained_level, Level};
use engine_driver_api::{ReadError, TextRows};
#[cfg(test)]
use engine_driver_api::replication::checks::{active_senders, subscription_ongoing};
/// The identity of the node the checks ran on.
pub const IDENTITY_SQL: &str =
    "SELECT current_database(), current_user, version(), inet_server_addr()::text, inet_server_port()";
/// The cluster id; only a superuser can call `pg_control_system()`, so this check is
/// allowed to fail and say so.
pub const CLUSTER_SQL: &str = "SELECT system_identifier::text FROM pg_control_system()";
/// The subscriptions of the node, with the origin filter that decides loop behaviour.
pub const SUBSCRIPTIONS_SQL: &str = "SELECT subname, subenabled, suborigin, subslotname, subdisableonerr, (SELECT string_agg(p, ',') FROM unnest(subpublications) AS p) FROM pg_subscription ORDER BY subname";
/// The apply workers: one row per running worker of a subscription.
pub const WORKERS_SQL: &str =
    "SELECT subname, pid, received_lsn::text, latest_end_lsn::text FROM pg_stat_subscription ORDER BY subname";
/// The cumulative error counters (15+), as one JSON object per subscription.
/// The whole row travels as JSON so the read survives column changes across
/// server versions: PG19 split sync_error_count into sync_seq_error_count and
/// sync_table_error_count and added the confl_* conflict counters, and naming a
/// column directly would fail the whole read on the other version. The parse
/// ([`error_counts`]) reads the fields by name and bridges the split.
/// Conflicts surface here on PG19+.
pub const ERRORS_SQL: &str =
    "SELECT subname, to_jsonb(s)::text FROM pg_stat_subscription_stats s ORDER BY subname";
/// The conflict counters PG19 added to pg_stat_subscription_stats, as
/// (json key, human label) pairs; older servers answer none of them.
const CONFLICT_COUNTERS: &[(&str, &str)] = &[
    ("confl_insert_exists", "insert exists"),
    ("confl_update_origin_differs", "update origin differs"),
    ("confl_update_exists", "update exists"),
    ("confl_update_deleted", "update deleted"),
    ("confl_update_missing", "update missing"),
    ("confl_delete_origin_differs", "delete origin differs"),
    ("confl_delete_missing", "delete missing"),
    ("confl_multiple_unique_conflicts", "multiple unique conflicts"),
];

/// The error counters of one subscription from its JSON row: apply errors,
/// sync errors, and the non-zero conflict counters with their labels. PG19
/// split sync_error_count into per-sequence and per-table counters, summed
/// back here; a server with neither form answers None.
fn error_counts(json: Option<&str>) -> (Option<u64>, Option<u64>, Vec<(&'static str, u64)>) {
    let stats = json.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
    let count = |key: &str| stats.as_ref().and_then(|stats| stats.get(key)).and_then(|value| value.as_u64());
    let apply = count("apply_error_count");
    let sync = match count("sync_error_count") {
        Some(sync) => Some(sync),
        None => match (count("sync_seq_error_count"), count("sync_table_error_count")) {
            (None, None) => None,
            (seq, table) => Some(seq.unwrap_or(0) + table.unwrap_or(0)),
        },
    };
    let conflicts = CONFLICT_COUNTERS
        .iter()
        .filter_map(|(key, label)| count(key).map(|value| (*label, value)))
        .filter(|(_, value)| *value > 0)
        .collect();
    (apply, sync, conflicts)
}
/// The logical slots of the node as publisher, with the WAL each holds back in bytes.
pub const SLOTS_SQL: &str = "SELECT slot_name, active, wal_status, (pg_current_wal_lsn() - restart_lsn)::text, (pg_current_wal_lsn() - confirmed_flush_lsn)::text FROM pg_replication_slots WHERE slot_type = 'logical' ORDER BY slot_name";
/// The publications of the node as publisher, with their table count. PostgreSQL does
/// not record which publication a remote subscriber reads, so no per-publication
/// subscriber status exists: the server's active senders answer that (see
/// [`active_senders`]).
pub const PUBLICATIONS_SQL: &str =
    "SELECT p.pubname, p.puballtables, (SELECT count(*) FROM pg_publication_tables t WHERE t.pubname = p.pubname)::text FROM pg_publication p ORDER BY p.pubname";
/// The replay progress of each upstream origin.
pub const ORIGINS_SQL: &str =
    "SELECT external_id, remote_lsn::text, local_lsn::text FROM pg_replication_origin_status ORDER BY external_id";
/// The sequences, for the cross-node collision check (sequences are not replicated).
pub const SEQUENCES_SQL: &str = "SELECT schemaname, sequencename, last_value, increment_by FROM pg_sequences WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1, 2";
/// The user tables with their estimated row counts, for the cross-node divergence
/// check. Estimates from the statistics (n_live_tup): free to read, approximate.
pub const TABLES_SQL: &str = "SELECT schemaname, relname, n_live_tup FROM pg_stat_user_tables ORDER BY 1, 2";

/// The rows of every check on one node, each read on its own.
#[derive(Debug)]
pub struct CheckRows {
    pub identity: Result<TextRows, ReadError>,
    pub cluster: Result<TextRows, ReadError>,
    pub subscriptions: Result<TextRows, ReadError>,
    pub workers: Result<TextRows, ReadError>,
    pub errors: Result<TextRows, ReadError>,
    pub slots: Result<TextRows, ReadError>,
    pub origins: Result<TextRows, ReadError>,
    pub sequences: Result<TextRows, ReadError>,
    pub publications: Result<TextRows, ReadError>,
    pub tables: Result<TextRows, ReadError>,
}


/// One cell of a text row, `None` for NULL or a missing column.
pub fn cell<'a>(row: &'a [Option<String>], index: usize) -> Option<&'a str> {
    row.get(index).and_then(|cell| cell.as_deref())
}

pub fn text(row: &[Option<String>], index: usize) -> String {
    cell(row, index).unwrap_or_default().to_string()
}

/// PostgreSQL renders booleans as `t`/`f` in text.
pub fn bool_at(row: &[Option<String>], index: usize) -> bool {
    matches!(cell(row, index), Some("t") | Some("true"))
}

pub fn num_at<T: std::str::FromStr>(row: &[Option<String>], index: usize) -> Option<T> {
    cell(row, index).and_then(|text| text.parse().ok())
}

/// The rows of a check, or a note and `None` when the read failed.
pub fn ok<'a>(result: &'a Result<TextRows, ReadError>, check: &str, notes: &mut Vec<String>) -> Option<&'a TextRows> {
    match result {
        Ok(rows) => Some(rows),
        Err(error) => {
            notes.push(format!("{check} could not be read: {error}"));
            None
        }
    }
}

/// The health of one node from its check rows. Failed reads become notes; the level is
/// the worst of the subscriptions and the slots.
pub fn node_health(rows: &CheckRows) -> NodeHealth {
    let mut health = NodeHealth::default();
    health.identity = parse_identity(&rows.identity, &rows.cluster, &mut health.notes);
    health.subscriptions = parse_subscriptions(rows, &mut health.notes);
    health.slots = parse_slots(&rows.slots, &mut health.notes);
    health.origins = parse_origins(&rows.origins, &mut health.notes);
    health.sequences = parse_sequences(&rows.sequences, &mut health.notes);
    health.publications = parse_publications(&rows.publications, &mut health.notes);
    health.tables = parse_tables(&rows.tables, &mut health.notes);
    health.level = health
        .subscriptions
        .iter()
        .map(|subscription| subscription.level)
        .chain(health.slots.iter().map(|slot| slot.level))
        .max()
        .unwrap_or_default();
    health
}

fn parse_identity(identity: &Result<TextRows, ReadError>, cluster: &Result<TextRows, ReadError>, notes: &mut Vec<String>) -> Identity {
    let mut id = Identity::default();
    if let Some(rows) = ok(identity, "identity", notes) {
        if let Some(row) = rows.first() {
            id.database = text(row, 0);
            id.user = text(row, 1);
            id.version = text(row, 2);
            id.addr = cell(row, 3).map(str::to_owned);
            id.port = num_at(row, 4);
        }
    }
    if let Some(rows) = ok(cluster, "cluster id (superuser only)", notes) {
        id.cluster = rows.first().and_then(|row| cell(row, 0).map(str::to_owned));
    }
    id
}

fn parse_subscriptions(rows: &CheckRows, notes: &mut Vec<String>) -> Vec<SubscriptionHealth> {
    let Some(subscriptions) = ok(&rows.subscriptions, "subscriptions", notes) else {
        return Vec::new();
    };
    let workers = ok(&rows.workers, "apply workers", notes);
    let errors = ok(&rows.errors, "error counters (15+)", notes);
    subscriptions
        .iter()
        .map(|row| {
            let name = text(row, 0);
            let enabled = bool_at(row, 1);
            let origin = text(row, 2);
            let worker = workers
                .and_then(|rows| rows.iter().find(|candidate| text(candidate, 0) == name))
                .map(|row| WorkerHealth { pid: num_at(row, 1), received_lsn: cell(row, 2).map(str::to_owned), latest_end_lsn: cell(row, 3).map(str::to_owned) });
            let (apply_errors, sync_errors, conflicts) = errors
                .and_then(|rows| rows.iter().find(|candidate| text(candidate, 0) == name))
                .map(|row| error_counts(cell(row, 1)))
                .unwrap_or((None, None, Vec::new()));
            let mut warnings = Vec::new();
            let mut level = Level::Normal;
            if !enabled {
                level = Level::Warn;
                warnings.push("the subscription is disabled".to_string());
            }
            if origin != "none" {
                warnings.push(format!("origin is '{origin}': in a mutual setup changes ping-pong until it is 'none'"));
            }
            if enabled && worker.is_none() {
                level = level.max(Level::Warn);
                warnings.push("no apply worker is running".to_string());
            }
            if apply_errors.unwrap_or(0) > 0 || sync_errors.unwrap_or(0) > 0 {
                level = Level::Crit;
                warnings.push(format!(
                    "apply errors: {}, sync errors: {}",
                    apply_errors.unwrap_or(0),
                    sync_errors.unwrap_or(0)
                ));
            }
            if !conflicts.is_empty() {
                level = Level::Crit;
                let detail = conflicts
                    .iter()
                    .map(|(label, value)| format!("{label} {value}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                warnings.push(format!("replication conflicts: {detail}"));
            }
            SubscriptionHealth {
                name,
                enabled,
                origin,
                slot: cell(row, 3).map(str::to_owned),
                disable_on_error: bool_at(row, 4),
                publications: cell(row, 5).map(|agg| agg.split(',').map(str::to_owned).collect()).unwrap_or_default(),
                worker,
                apply_errors,
                sync_errors,
                level,
                warnings,
            }
        })
        .collect()
}

fn parse_slots(result: &Result<TextRows, ReadError>, notes: &mut Vec<String>) -> Vec<SlotHealth> {
    let Some(rows) = ok(result, "replication slots", notes) else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| {
            let active = bool_at(row, 1);
            let wal_status = text(row, 2);
            let retained_bytes: Option<f64> = num_at(row, 3);
            let mut level = retained_bytes.map(retained_level).unwrap_or_default();
            let mut warnings = Vec::new();
            if !active {
                level = level.max(Level::Warn);
                warnings.push("the slot is inactive: its subscriber is down or stuck".to_string());
            }
            match wal_status.as_str() {
                "extended" => {
                    level = level.max(Level::Warn);
                    warnings.push("wal_status is 'extended': the slot holds WAL beyond max_wal_size".to_string());
                }
                "unreserved" => {
                    level = Level::Crit;
                    warnings.push("wal_status is 'unreserved': required WAL files are being removed".to_string());
                }
                _ => {}
            }
            SlotHealth {
                name: text(row, 0),
                active,
                wal_status,
                retained_bytes,
                unconfirmed_bytes: num_at(row, 4),
                level,
                warnings,
            }
        })
        .collect()
}

pub(crate) fn parse_publications(result: &Result<TextRows, ReadError>, notes: &mut Vec<String>) -> Vec<PublicationHealth> {
    let Some(rows) = ok(result, "publications", notes) else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| PublicationHealth {
            name: text(row, 0),
            all_tables: bool_at(row, 1),
            tables: num_at(row, 2),
        })
        .collect()
}

fn parse_origins(result: &Result<TextRows, ReadError>, notes: &mut Vec<String>) -> Vec<OriginHealth> {
    let Some(rows) = ok(result, "replication origins", notes) else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| OriginHealth {
            external_id: text(row, 0),
            remote_lsn: cell(row, 1).map(str::to_owned),
            local_lsn: cell(row, 2).map(str::to_owned),
        })
        .collect()
}

fn parse_sequences(result: &Result<TextRows, ReadError>, notes: &mut Vec<String>) -> Vec<SequenceHealth> {
    let Some(rows) = ok(result, "sequences", notes) else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| SequenceHealth {
            schema: text(row, 0),
            name: text(row, 1),
            last_value: num_at(row, 2),
            increment_by: num_at(row, 3),
        })
        .collect()
}

fn parse_tables(result: &Result<TextRows, ReadError>, notes: &mut Vec<String>) -> Vec<TableHealth> {
    let Some(rows) = ok(result, "tables", notes) else {
        return Vec::new();
    };
    rows.iter()
        .map(|row| TableHealth {
            schema: text(row, 0),
            name: text(row, 1),
            rows: num_at(row, 2),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_rows<const N: usize>(rows: &[ [&str; N] ]) -> TextRows {
        rows.iter().map(|row| row.iter().map(|cell| Some((*cell).to_string())).collect()).collect()
    }

    fn opt_rows<const N: usize>(rows: &[ [Option<&str>; N] ]) -> TextRows {
        rows.iter().map(|row| row.iter().map(|cell| cell.map(str::to_string)).collect()).collect()
    }

    fn empty() -> CheckRows {
        CheckRows {
            identity: Ok(Vec::new()),
            cluster: Ok(Vec::new()),
            subscriptions: Ok(Vec::new()),
            workers: Ok(Vec::new()),
            errors: Ok(Vec::new()),
            slots: Ok(Vec::new()),
            origins: Ok(Vec::new()),
            sequences: Ok(Vec::new()),
            publications: Ok(Vec::new()),
            tables: Ok(Vec::new()),
        }
    }

    #[test]
    fn every_check_is_one_constant_read() {
        for sql in [IDENTITY_SQL, CLUSTER_SQL, SUBSCRIPTIONS_SQL, WORKERS_SQL, ERRORS_SQL, SLOTS_SQL, ORIGINS_SQL, SEQUENCES_SQL, PUBLICATIONS_SQL, TABLES_SQL] {
            assert!(sql.starts_with("SELECT"), "{sql}");
            assert!(!sql.contains(';'), "one statement, no stacking: {sql}");
        }
    }

    #[test]
    fn publications_parse_and_the_status_helpers_say_ongoing_or_unused() {
        let mut rows = empty();
        rows.publications = Ok(opt_rows(&[
            [Some("shop_pub"), Some("f"), Some("2")],
            [Some("all_pub"), Some("t"), Some("0")],
        ]));
        rows.subscriptions = Ok(opt_rows(&[
            [Some("sub_a"), Some("t"), Some("none"), Some("slot_a"), Some("f"), Some("shop_pub")],
            [Some("sub_b"), Some("f"), Some("none"), Some("slot_b"), Some("f"), Some("shop_pub")],
            [Some("sub_c"), Some("t"), Some("none"), Some("slot_c"), Some("f"), Some("shop_pub")],
        ]));
        rows.workers = Ok(opt_rows(&[[Some("sub_a"), Some("4132"), Some("0/17A2B50"), Some("0/17A2B50")]]));
        rows.slots = Ok(opt_rows(&[
            [Some("slot_a"), Some("t"), Some("normal"), Some("0"), Some("0")],
            [Some("slot_b"), Some("f"), Some("normal"), Some("0"), Some("0")],
        ]));
        let health = node_health(&rows);
        assert_eq!(health.publications.len(), 2, "{health:?}");
        assert_eq!(health.publications[0].name, "shop_pub");
        assert_eq!(health.publications[0].tables, Some(2));
        assert!(!health.publications[0].all_tables);
        assert!(health.publications[1].all_tables);
        // Ongoing: enabled with a running worker. Unused: disabled, or enabled with no worker.
        assert!(subscription_ongoing(&health.subscriptions[0]), "enabled with a worker: {:?}", health.subscriptions[0]);
        assert!(!subscription_ongoing(&health.subscriptions[1]), "disabled: {:?}", health.subscriptions[1]);
        assert!(!subscription_ongoing(&health.subscriptions[2]), "enabled but no worker: {:?}", health.subscriptions[2]);
        assert_eq!(active_senders(&health.slots), 1, "{health:?}");
    }

    #[test]
    fn a_healthy_node_parses_without_notes() {
        let mut rows = empty();
        rows.identity = Ok(text_rows(&[["shop", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"]]));
        rows.cluster = Ok(text_rows(&[["7123456789"]]));
        rows.subscriptions = Ok(text_rows(&[["sub_b", "t", "none", "slot_b", "f", "pub_a,pub_c"]]));
        rows.workers = Ok(text_rows(&[["sub_b", "4242", "0/1000", "0/2000"]]));
        rows.errors = Ok(text_rows(&[["sub_b", "{\"apply_error_count\":0,\"sync_error_count\":0}"]]));
        rows.slots = Ok(text_rows(&[["slot_a", "t", "reserved", "1024", "512"]]));
        rows.origins = Ok(text_rows(&[["slot_b", "0/3000", "0/1000"]]));
        rows.sequences = Ok(text_rows(&[["public", "order_id_seq", "42", "3"]]));
        let health = node_health(&rows);
        assert_eq!(health.identity.database, "shop");
        assert_eq!(health.identity.cluster.as_deref(), Some("7123456789"));
        assert_eq!(health.identity.port, Some(5432));
        assert_eq!(health.subscriptions.len(), 1);
        let sub = &health.subscriptions[0];
        assert_eq!((sub.name.as_str(), sub.enabled, sub.origin.as_str()), ("sub_b", true, "none"));
        assert_eq!(sub.publications, ["pub_a", "pub_c"]);
        assert_eq!(sub.worker.as_ref().map(|worker| worker.pid), Some(Some(4242)));
        assert_eq!(sub.level, Level::Normal);
        assert_eq!(health.slots[0].retained_bytes, Some(1024.0));
        assert_eq!(health.slots[0].level, Level::Normal);
        assert_eq!(health.origins[0].remote_lsn.as_deref(), Some("0/3000"));
        assert_eq!(health.sequences[0].last_value, Some(42));
        assert_eq!(health.level, Level::Normal);
        assert!(health.notes.is_empty(), "{:?}", health.notes);
    }

    #[test]
    fn conflicts_and_loop_risk_raise_the_level() {
        let mut rows = empty();
        rows.subscriptions = Ok(text_rows(&[["sub_b", "f", "any", "slot_b", "t", "pub_a"]]));
        rows.errors = Ok(text_rows(&[["sub_b", "{\"apply_error_count\":3,\"sync_error_count\":1}"]]));
        rows.slots = Ok(opt_rows(&[[Some("slot_a"), Some("f"), Some("unreserved"), Some("21474836480"), None]]));
        let health = node_health(&rows);
        let sub = &health.subscriptions[0];
        assert_eq!(sub.level, Level::Crit, "errors outrank the disabled warning");
        assert!(sub.warnings.iter().any(|warning| warning.contains("disabled")));
        assert!(sub.warnings.iter().any(|warning| warning.contains("ping-pong")));
        assert!(sub.warnings.iter().any(|warning| warning.contains("apply errors: 3")));
        assert!(sub.disable_on_error, "disable_on_error parses from 't'");
        assert_eq!(health.slots[0].level, Level::Crit, "unreserved WAL outranks the inactive warning");
        assert_eq!(health.slots[0].retained_bytes, Some(21474836480.0));
        assert_eq!(health.slots[0].unconfirmed_bytes, None, "NULL stays None");
        assert!(health.slots[0].warnings.iter().any(|warning| warning.contains("inactive")));
        assert_eq!(health.level, Level::Crit);
    }

    #[test]
    fn an_enabled_subscription_without_a_worker_warns() {
        let mut rows = empty();
        rows.subscriptions = Ok(text_rows(&[["sub_b", "t", "none", "slot_b", "f", "pub_a"]]));
        let health = node_health(&rows);
        assert_eq!(health.subscriptions[0].level, Level::Warn);
        assert!(health.subscriptions[0].warnings.iter().any(|warning| warning.contains("no apply worker")));
    }

    #[test]
    fn error_counts_bridge_the_column_renames() {
        // The old form (<=18), the PG19 form, a row with neither, and junk.
        let (apply, sync, conflicts) = error_counts(Some("{\"apply_error_count\":1,\"sync_error_count\":2}"));
        assert_eq!((apply, sync), (Some(1), Some(2)));
        assert!(conflicts.is_empty(), "{conflicts:?}");
        let (apply, sync, conflicts) = error_counts(Some(
            "{\"apply_error_count\":1,\"sync_seq_error_count\":2,\"sync_table_error_count\":3,\"confl_delete_missing\":4}",
        ));
        assert_eq!((apply, sync), (Some(1), Some(5)), "the split sync counters sum back");
        assert_eq!(conflicts, [("delete missing", 4)]);
        let (apply, sync, conflicts) = error_counts(Some("{\"stats_reset\":\"2026-01-01\"}"));
        assert_eq!((apply, sync), (None, None));
        assert!(conflicts.is_empty(), "{conflicts:?}");
        assert_eq!(error_counts(None).0, None);
        assert_eq!(error_counts(Some("not json")).0, None);
    }

    #[test]
    fn pg19_conflict_counters_raise_a_critical_warning() {
        let mut rows = empty();
        rows.subscriptions = Ok(text_rows(&[["sub_b", "t", "none", "slot_b", "f", "pub_a"]]));
        rows.workers = Ok(text_rows(&[["sub_b", "4242", "0/1000", "0/2000"]]));
        rows.errors = Ok(text_rows(&[[
            "sub_b",
            "{\"apply_error_count\":0,\"sync_seq_error_count\":0,\"sync_table_error_count\":0,\"confl_update_missing\":5,\"confl_insert_exists\":0}",
        ]]));
        let health = node_health(&rows);
        let sub = &health.subscriptions[0];
        assert_eq!(sub.apply_errors, Some(0));
        assert_eq!(sub.sync_errors, Some(0));
        assert_eq!(sub.level, Level::Crit, "a conflict means a change was not applied");
        assert!(
            sub.warnings.iter().any(|warning| warning.contains("replication conflicts: update missing 5")),
            "{:?}",
            sub.warnings
        );
        assert!(!sub.warnings.iter().any(|warning| warning.contains("insert exists")), "zero counters stay silent: {:?}", sub.warnings);
        assert_eq!(health.level, Level::Crit);
    }

    #[test]
    fn failed_reads_are_notes_never_a_failed_check() {
        let denied = Err(ReadError::Denied("permission denied for function pg_control_system".to_string()));
        let mut rows = empty();
        rows.cluster = denied;
        rows.errors = Err(ReadError::Failed("relation pg_stat_subscription_stats does not exist".to_string()));
        let health = node_health(&rows);
        assert_eq!(health.level, Level::Normal);
        assert_eq!(health.notes.len(), 2);
        assert!(health.notes.iter().any(|note| note.contains("cluster id") && note.contains("permission denied")));
        assert!(health.notes.iter().any(|note| note.contains("error counters") && note.contains("does not exist")));
        assert!(health.subscriptions.is_empty() && health.slots.is_empty());
    }

    #[test]
    fn retained_wal_uses_the_dashboard_thresholds() {
        let mut rows = empty();
        rows.slots = Ok(text_rows(&[["slot_a", "t", "reserved", "5368709120", "0"]]));
        let health = node_health(&rows);
        assert_eq!(health.slots[0].level, Level::Warn, "5 GiB is above the 1 GiB warning");
        rows.slots = Ok(text_rows(&[["slot_a", "t", "reserved", "21474836480", "0"]]));
        let health = node_health(&rows);
        assert_eq!(health.slots[0].level, Level::Crit, "20 GiB is above the 10 GiB critical");
    }

    #[test]
    fn the_health_wire_form_round_trips() {
        let mut rows = empty();
        rows.identity = Ok(text_rows(&[["shop", "db_owner", "PostgreSQL 16.4", "", "5432"]]));
        rows.cluster = Err(ReadError::Denied("permission denied".to_string()));
        let health = node_health(&rows);
        assert_eq!(health.identity.database, "shop");
        assert_eq!(health.notes.len(), 1, "the denied cluster read is a note: {:?}", health.notes);
        let json = serde_json::to_string(&health).expect("the health serializes");
        assert_eq!(serde_json::from_str::<NodeHealth>(&json).expect("the health parses"), health);
        assert!(json.contains("\"level\":\"normal\""), "the level is snake_case: {json}");
    }
}
