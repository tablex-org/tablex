//! The read-only health checks of a replication group's nodes: constant SQL on
//! PostgreSQL system views and pure parsers over the rows they return.
//!
//! Every statement is a constant `SELECT` on system views: nothing here writes.
//! Each check is read on its own. Optional capability denials are notes; an essential
//! read failure marks the node `unknown`, never healthy. The wire types live in
//! `engine_driver_api::replication::checks`; this module is the SQL and the parsers.

use engine_driver_api::replication::checks::{Identity, NodeHealth, PublicationHealth, SlotHealth, SubscriptionHealth, WorkerHealth};
use engine_driver_api::replication::{retained_level, Level};
use engine_driver_api::{ReadError, TextRows};
#[cfg(test)]
use engine_driver_api::replication::checks::{active_senders, subscription_ongoing};
/// The identity of the node the checks ran on, including the health display user.
pub const IDENTITY_SQL: &str =
    "SELECT current_database(), current_user, version(), inet_server_addr()::text, inet_server_port()";
/// The cluster id; only a superuser can call `pg_control_system()`, so this check is
/// allowed to fail and say so.
pub const CLUSTER_SQL: &str = "SELECT system_identifier::text FROM pg_control_system()";
/// The subscriptions of the current database. The catalog row travels as JSON so
/// columns added in PostgreSQL 15/16 do not make the read fail on older servers, minus
/// `subconninfo`: the connection string carries the replication password and is read
/// separately by the privileged discovery scan, never by this health read.
/// Before 16 subscriptions behaved as `origin = any`; before 15 they had no
/// disable-on-error option, which are the defaults used by [`subscription_row`].
pub const SUBSCRIPTIONS_SQL: &str = "SELECT (to_jsonb(s) - 'subconninfo')::text FROM pg_subscription s WHERE s.subdbid = (SELECT d.oid FROM pg_database d WHERE d.datname = current_database()) ORDER BY s.subname";
/// The workers of the current database's subscriptions. A stats row can have a
/// NULL PID while its worker is down; the parser accepts only the main apply row
/// (`relid IS NULL`) with a real PID, never a table-synchronization worker.
pub const WORKERS_SQL: &str =
    "SELECT st.subname, st.pid, st.received_lsn::text, st.latest_end_lsn::text, st.relid FROM pg_stat_subscription st JOIN pg_subscription s ON s.oid = st.subid WHERE s.subdbid = (SELECT d.oid FROM pg_database d WHERE d.datname = current_database()) ORDER BY st.subname";
/// The cumulative error counters (15+), as one JSON object per subscription.
/// The whole row travels as JSON so the read survives column changes across
/// server versions: PG19 split sync_error_count into sync_seq_error_count and
/// sync_table_error_count and added the confl_* conflict counters, and naming a
/// column directly would fail the whole read on the other version. The parse
/// ([`error_counts`]) reads the fields by name and bridges the split.
/// Conflicts surface here on PG19+.
pub const ERRORS_SQL: &str =
    "SELECT st.subname, to_jsonb(st)::text FROM pg_stat_subscription_stats st JOIN pg_subscription s ON s.oid = st.subid WHERE s.subdbid = (SELECT d.oid FROM pg_database d WHERE d.datname = current_database()) ORDER BY st.subname";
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
fn error_counts(json: Option<&str>) -> Result<(Option<u64>, Option<u64>, Vec<(&'static str, u64)>), String> {
    let text = json.ok_or_else(|| "the counter row is NULL".to_string())?;
    let stats = serde_json::from_str::<serde_json::Value>(text).map_err(|error| error.to_string())?;
    let object = stats.as_object().ok_or_else(|| "the counter row is not an object".to_string())?;
    let count = |key: &str| -> Result<Option<u64>, String> {
        match object.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("{key} is not an unsigned integer")),
        }
    };
    let apply = count("apply_error_count")?;
    let sync = match count("sync_error_count")? {
        Some(sync) => Some(sync),
        None => match (count("sync_seq_error_count")?, count("sync_table_error_count")?) {
            (None, None) => None,
            (seq, table) => Some(seq.unwrap_or(0) + table.unwrap_or(0)),
        },
    };
    if apply.is_none() || sync.is_none() {
        return Err("the apply/sync error counters are missing".to_string());
    }
    let mut conflicts = Vec::new();
    for (key, label) in CONFLICT_COUNTERS {
        if let Some(value) = count(key)? {
            if value > 0 {
                conflicts.push((*label, value));
            }
        }
    }
    Ok((apply, sync, conflicts))
}
/// The logical slots of the node as publisher, with the WAL each holds back in bytes.
pub const SLOTS_SQL: &str = "SELECT slot_name, active, wal_status, (pg_current_wal_lsn() - restart_lsn)::text, (pg_current_wal_lsn() - confirmed_flush_lsn)::text FROM pg_replication_slots WHERE slot_type = 'logical' AND database = current_database() ORDER BY slot_name";
/// The publications of the node as publisher, with their table count. PostgreSQL does
/// not record which publication a remote subscriber reads, so no per-publication
/// subscriber status exists: the server's active senders answer that (see
/// [`active_senders`]).
pub const PUBLICATIONS_SQL: &str =
    "SELECT p.pubname, p.puballtables, (SELECT count(*) FROM pg_publication_tables t WHERE t.pubname = p.pubname)::text FROM pg_publication p ORDER BY p.pubname";
/// The rows of every check on one node, each read on its own.
#[derive(Debug)]
pub struct CheckRows {
    pub identity: Result<TextRows, ReadError>,
    pub cluster: Result<TextRows, ReadError>,
    pub subscriptions: Result<TextRows, ReadError>,
    pub workers: Result<TextRows, ReadError>,
    pub errors: Result<TextRows, ReadError>,
    pub slots: Result<TextRows, ReadError>,
    pub publications: Result<TextRows, ReadError>,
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

/// The stable fields read from a `pg_subscription` row rendered as JSON.
pub(crate) struct SubscriptionRow {
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) origin: String,
    /// Whether the row actually carries `suborigin` (PostgreSQL 16+); the implicit
    /// pre-16 `any` default is not warning evidence.
    pub(crate) origin_reported: bool,
    pub(crate) slot: Option<String>,
    pub(crate) disable_on_error: bool,
    pub(crate) publications: Vec<String>,
}

/// Parses the version-tolerant subscription row. PostgreSQL 16 added `suborigin`;
/// earlier versions applied changes regardless of origin, which is `any`. PostgreSQL
/// 15 added `subdisableonerr`; earlier versions did not disable on error.
pub(crate) fn subscription_row(row: &[Option<String>]) -> Result<SubscriptionRow, String> {
    let json = cell(row, 0).ok_or_else(|| "the subscription row is NULL".to_string())?;
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|error| format!("the subscription row is not JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "the subscription row is not a JSON object".to_string())?;
    let name = object
        .get("subname")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "the subscription row has no subname".to_string())?;
    let enabled = object
        .get("subenabled")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| format!("subscription {name} has no subenabled"))?;
    let origin_value = object.get("suborigin").and_then(serde_json::Value::as_str);
    let origin_reported = origin_value.is_some();
    let origin = origin_value.unwrap_or("any").to_string();
    let slot = object
        .get("subslotname")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let disable_on_error = object
        .get("subdisableonerr")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let publications = object
        .get("subpublications")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect();
    Ok(SubscriptionRow {
        name: name.to_string(),
        enabled,
        origin,
        origin_reported,
        slot,
        disable_on_error,
        publications,
    })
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

fn postgres_major(version: &str) -> Option<u64> {
    let rest = version.strip_prefix("PostgreSQL ")?;
    let digits: String = rest.chars().take_while(|character| character.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Whether this server has `pg_stat_subscription_stats` (PostgreSQL 15+). An
/// unknown version takes the conservative path and attempts the read.
#[doc(hidden)]
pub fn error_counters_supported(identity: &Result<TextRows, ReadError>) -> bool {
    identity
        .as_ref()
        .ok()
        .and_then(|rows| rows.first())
        .and_then(|row| cell(row, 2))
        .and_then(postgres_major)
        .map_or(true, |major| major >= 15)
}

/// Rejects a session/database mismatch instead of labeling one database's rows
/// with another requested NodeId. Identity read errors stay with the normal
/// essential-read parser; an empty or unnamed identity is always malformed when
/// the caller named a database.
#[doc(hidden)]
pub fn validate_requested_database(identity: &Result<TextRows, ReadError>, requested: &str) -> Result<(), String> {
    if requested.trim().is_empty() {
        return Ok(());
    }
    let Ok(rows) = identity else {
        return Ok(());
    };
    let Some(row) = rows.first() else {
        return Err("the identity read returned no current database".to_string());
    };
    let actual = cell(row, 0).unwrap_or_default();
    if actual.is_empty() {
        return Err("the identity read returned no current database".to_string());
    }
    if actual != requested {
        return Err(format!(
            "the replication read requested database '{requested}' but the session is on '{actual}'"
        ));
    }
    Ok(())
}

/// The health of one node from its check rows. Essential read failures make the node
/// unknown rather than healthy; optional capability denials remain notes. The level is
/// otherwise the worst of the subscriptions and the slots.
pub fn node_health(rows: &CheckRows) -> NodeHealth {
    let mut health = NodeHealth::default();
    health.identity = parse_identity(&rows.identity, &rows.cluster, &mut health.notes);
    let workers_essential = rows.subscriptions.as_ref().is_ok_and(|rows| !rows.is_empty());
    let (subscriptions, parse_failed) = parse_subscriptions(rows, &mut health.notes);
    health.subscriptions = subscriptions;
    health.slots = parse_slots(&rows.slots, &mut health.notes);
    let (publications, publications_parse_failed) = parse_publications(&rows.publications, &mut health.notes);
    health.publications = publications;
    // Production skips the error-counter view on PG14. If a caller nevertheless
    // supplies a failed counter read for a subscription, it is not healthy.
    let errors_essential = !health.subscriptions.is_empty();
    health.read_failed = rows.identity.is_err()
        || rows.subscriptions.is_err()
        || rows.slots.is_err()
        || rows.publications.is_err()
        || (workers_essential && rows.workers.is_err())
        || (errors_essential && rows.errors.is_err())
        || parse_failed
        || publications_parse_failed;
    health.level = health
        .subscriptions
        .iter()
        .map(|subscription| subscription.level)
        .chain(health.slots.iter().map(|slot| slot.level))
        .max()
        .unwrap_or_default();
    if health.read_failed {
        health.level = health.level.max(Level::Unknown);
    }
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

fn parse_subscriptions(rows: &CheckRows, notes: &mut Vec<String>) -> (Vec<SubscriptionHealth>, bool) {
    let Some(subscriptions) = ok(&rows.subscriptions, "subscriptions", notes) else {
        return (Vec::new(), false);
    };
    let workers = ok(&rows.workers, "apply workers", notes);
    let errors = ok(&rows.errors, "error counters (15+)", notes);
    let mut parsed = Vec::new();
    let mut parse_failed = false;
    for row in subscriptions {
        let subscription = match subscription_row(row) {
            Ok(subscription) => subscription,
            Err(error) => {
                notes.push(format!("subscriptions could not be parsed: {error}"));
                parse_failed = true;
                continue;
            }
        };
        let name = subscription.name;
        let worker = workers.and_then(|rows| {
            rows.iter()
                .filter(|candidate| text(candidate, 0) == name)
                .find_map(|row| {
                    // PostgreSQL uses NULL relid for the main apply worker and a
                    // relation OID for table synchronization. Missing column 4 is
                    // accepted only for legacy four-column fixtures/wire rows.
                    if matches!(row.get(4), Some(Some(_))) {
                        return None;
                    }
                    let pid = num_at(row, 1)?;
                    Some(WorkerHealth {
                        pid: Some(pid),
                        received_lsn: cell(row, 2).map(str::to_owned),
                        latest_end_lsn: cell(row, 3).map(str::to_owned),
                    })
                })
        });
        let (apply_errors, sync_errors, conflicts) = match errors
            .and_then(|rows| rows.iter().find(|candidate| text(candidate, 0) == name))
        {
            Some(row) => match error_counts(cell(row, 1)) {
                Ok(counts) => counts,
                Err(error) => {
                    notes.push(format!("error counters for {name} could not be parsed: {error}"));
                    parse_failed = true;
                    (None, None, Vec::new())
                }
            },
            None => (None, None, Vec::new()),
        };
        let mut warnings = Vec::new();
        let mut level = Level::Normal;
        if !subscription.enabled {
            level = Level::Warn;
            warnings.push("the subscription is disabled".to_string());
        }
        // Only a server that actually reports `suborigin` (16+) warns about it: before
        // 16 the implicit `any` is the only behavior and the option does not exist.
        if subscription.origin_reported && subscription.origin != "none" {
            level = level.max(Level::Warn);
            warnings.push(format!(
                "origin is '{}': in a mutual setup changes ping-pong until it is 'none'",
                subscription.origin
            ));
        }
        if subscription.enabled && worker.is_none() {
            if rows.workers.is_err() {
                level = level.max(Level::Unknown);
            } else {
                // An enabled subscription with no main apply worker is not
                // replicating; a live table-sync worker must not make it green.
                level = level.max(Level::Crit);
                warnings.push("no apply worker is running".to_string());
            }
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
        parsed.push(SubscriptionHealth {
            name,
            enabled: subscription.enabled,
            origin: subscription.origin,
            origin_reported: subscription.origin_reported,
            slot: subscription.slot,
            disable_on_error: subscription.disable_on_error,
            publications: subscription.publications,
            worker,
            apply_errors,
            sync_errors,
            level,
            warnings,
        });
    }
    (parsed, parse_failed)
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

pub(crate) fn parse_publications(result: &Result<TextRows, ReadError>, notes: &mut Vec<String>) -> (Vec<PublicationHealth>, bool) {
    let Some(rows) = ok(result, "publications", notes) else {
        return (Vec::new(), false);
    };
    let mut publications = Vec::new();
    let mut parse_failed = false;
    for row in rows {
        let name = cell(row, 0).filter(|name| !name.is_empty());
        let all_tables = match cell(row, 1) {
            Some("t" | "true") => Some(true),
            Some("f" | "false") => Some(false),
            _ => None,
        };
        let tables = num_at(row, 2);
        match (name, all_tables, tables) {
            (Some(name), Some(all_tables), Some(tables)) => publications.push(PublicationHealth {
                name: name.to_string(),
                all_tables,
                tables: Some(tables),
            }),
            _ => {
                notes.push("publications could not be parsed: expected a name, boolean, and table count".to_string());
                parse_failed = true;
            }
        }
    }
    (publications, parse_failed)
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

    fn subscription(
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

    fn empty() -> CheckRows {
        CheckRows {
            identity: Ok(Vec::new()),
            cluster: Ok(Vec::new()),
            subscriptions: Ok(Vec::new()),
            workers: Ok(Vec::new()),
            errors: Ok(Vec::new()),
            slots: Ok(Vec::new()),
            publications: Ok(Vec::new()),
        }
    }

    #[test]
    fn every_check_is_one_constant_read() {
        for sql in [IDENTITY_SQL, CLUSTER_SQL, SUBSCRIPTIONS_SQL, WORKERS_SQL, ERRORS_SQL, SLOTS_SQL, PUBLICATIONS_SQL] {
            assert!(sql.starts_with("SELECT"), "{sql}");
            assert!(!sql.contains(';'), "one statement, no stacking: {sql}");
        }
        for sql in [SUBSCRIPTIONS_SQL, WORKERS_SQL, ERRORS_SQL, SLOTS_SQL] {
            assert!(sql.contains("current_database()"), "the cluster-wide catalog read is scoped: {sql}");
        }
        // The health read never pulls the replication password: subconninfo is read
        // separately by the privileged discovery scan, not by these constant checks.
        for sql in [WORKERS_SQL, ERRORS_SQL, SLOTS_SQL, PUBLICATIONS_SQL, IDENTITY_SQL, CLUSTER_SQL] {
            assert!(!sql.contains("subconninfo"), "the health read keeps the secret out: {sql}");
        }
        assert!(
            SUBSCRIPTIONS_SQL.contains("- 'subconninfo'"),
            "the JSON row drops the secret explicitly: {SUBSCRIPTIONS_SQL}"
        );
    }

    #[test]
    fn publications_parse_and_the_status_helpers_say_ongoing_or_unused() {
        let mut rows = empty();
        rows.publications = Ok(opt_rows(&[
            [Some("shop_pub"), Some("f"), Some("2")],
            [Some("all_pub"), Some("t"), Some("0")],
        ]));
        rows.subscriptions = Ok(vec![
            subscription("sub_a", true, Some("none"), "slot_a", Some(false), &["shop_pub"]),
            subscription("sub_b", false, Some("none"), "slot_b", Some(false), &["shop_pub"]),
            subscription("sub_c", true, Some("none"), "slot_c", Some(false), &["shop_pub"]),
        ]);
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
        rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("none"), "slot_b", Some(false), &["pub_a", "pub_c"])]);
        rows.workers = Ok(text_rows(&[["sub_b", "4242", "0/1000", "0/2000"]]));
        rows.errors = Ok(text_rows(&[["sub_b", "{\"apply_error_count\":0,\"sync_error_count\":0}"]]));
        rows.slots = Ok(text_rows(&[["slot_a", "t", "reserved", "1024", "512"]]));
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
        assert_eq!(health.level, Level::Normal);
        assert!(health.notes.is_empty(), "{:?}", health.notes);
    }

    #[test]
    fn conflicts_and_loop_risk_raise_the_level() {
        let mut rows = empty();
        rows.subscriptions = Ok(vec![subscription("sub_b", false, Some("any"), "slot_b", Some(true), &["pub_a"])]);
        rows.errors = Ok(text_rows(&[["sub_b", "{\"apply_error_count\":3,\"sync_error_count\":1}"]]));
        rows.slots = Ok(opt_rows(&[[Some("slot_a"), Some("f"), Some("unreserved"), Some("21474836480"), None]]));
        let health = node_health(&rows);
        let sub = &health.subscriptions[0];
        assert_eq!(sub.level, Level::Crit, "errors outrank the disabled warning");
        assert!(sub.warnings.iter().any(|warning| warning.contains("disabled")));
        assert!(sub.warnings.iter().any(|warning| warning.contains("ping-pong")));
        assert!(sub.warnings.iter().any(|warning| warning.contains("apply errors: 3")));
        assert!(sub.disable_on_error, "disable_on_error parses from the JSON catalog row");
        assert_eq!(health.slots[0].level, Level::Crit, "unreserved WAL outranks the inactive warning");
        assert_eq!(health.slots[0].retained_bytes, Some(21474836480.0));
        assert_eq!(health.slots[0].unconfirmed_bytes, None, "NULL stays None");
        assert!(health.slots[0].warnings.iter().any(|warning| warning.contains("inactive")));
        assert_eq!(health.level, Level::Crit);
    }

    #[test]
    fn an_enabled_subscription_without_a_worker_is_critical() {
        let mut rows = empty();
        rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("none"), "slot_b", Some(false), &["pub_a"])]);
        let health = node_health(&rows);
        assert_eq!(health.subscriptions[0].level, Level::Crit);
        assert!(health.subscriptions[0].warnings.iter().any(|warning| warning.contains("no apply worker")));
    }

    #[test]
    fn a_null_worker_pid_is_down_and_does_not_hide_a_running_worker() {
        let mut rows = empty();
        rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("none"), "slot_b", Some(false), &["pub_a"])]);
        rows.workers = Ok(opt_rows(&[[Some("sub_b"), None, None, None]]));
        let health = node_health(&rows);
        let subscription = &health.subscriptions[0];
        assert!(subscription.worker.is_none(), "a NULL PID is not a running worker: {subscription:?}");
        assert!(!subscription_ongoing(subscription));
        assert_eq!(subscription.level, Level::Crit);
        assert!(subscription.warnings.iter().any(|warning| warning.contains("no apply worker")));
        let mut legacy = subscription.clone();
        legacy.worker = Some(WorkerHealth {
            pid: None,
            received_lsn: None,
            latest_end_lsn: None,
        });
        assert!(!subscription_ongoing(&legacy), "an old wire row with a NULL PID is also down");

        rows.workers = Ok(opt_rows(&[
            [Some("sub_b"), None, None, None],
            [Some("sub_b"), Some("4242"), Some("0/1000"), Some("0/2000")],
        ]));
        let health = node_health(&rows);
        let subscription = &health.subscriptions[0];
        assert_eq!(subscription.worker.as_ref().map(|worker| worker.pid), Some(Some(4242)));
        assert!(subscription_ongoing(subscription));
        assert_eq!(subscription.level, Level::Normal);
    }

    #[test]
    fn a_table_sync_worker_does_not_count_as_the_apply_worker() {
        let mut rows = empty();
        rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("none"), "slot_b", Some(false), &["pub_a"])]);
        rows.workers = Ok(opt_rows(&[
            [Some("sub_b"), None, None, None, None],
            [Some("sub_b"), Some("4243"), Some("0/1000"), Some("0/2000"), Some("12345")],
        ]));
        let health = node_health(&rows);
        let subscription = &health.subscriptions[0];
        assert!(subscription.worker.is_none(), "the live row is table sync, not apply: {subscription:?}");
        assert_eq!(subscription.level, Level::Crit);
        assert!(subscription.warnings.iter().any(|warning| warning.contains("no apply worker")));

        rows.workers = Ok(opt_rows(&[
            [Some("sub_b"), Some("4242"), Some("0/1000"), Some("0/2000"), None],
            [Some("sub_b"), Some("4243"), Some("0/1000"), Some("0/2000"), Some("12345")],
        ]));
        let health = node_health(&rows);
        let subscription = &health.subscriptions[0];
        assert_eq!(subscription.worker.as_ref().map(|worker| worker.pid), Some(Some(4242)));
        assert_eq!(subscription.level, Level::Normal);
    }

    #[test]
    fn a_requested_database_must_match_the_identity_read() {
        let identity = Ok(text_rows(&[["shop", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"]]));
        assert!(validate_requested_database(&identity, "shop").is_ok());
        assert!(validate_requested_database(&identity, "").is_ok());
        let mismatch = validate_requested_database(&identity, "other").unwrap_err();
        assert!(mismatch.contains("shop") && mismatch.contains("other"), "{mismatch}");
        assert!(validate_requested_database(&Ok(Vec::new()), "shop").is_err());
        let failed: Result<TextRows, ReadError> = Err(ReadError::Failed("identity failed".to_string()));
        assert!(validate_requested_database(&failed, "shop").is_ok(), "the essential-read parser reports the original failure");
    }

    #[test]
    fn error_counter_reads_are_gated_by_the_server_version() {
        for (version, supported) in [("PostgreSQL 14.12", false), ("PostgreSQL 15.0", true), ("PostgreSQL 16.4", true)] {
            let identity = Ok(text_rows(&[["shop", "db_owner", version, "10.0.0.1", "5432"]]));
            assert_eq!(error_counters_supported(&identity), supported, "{version}");
        }
        assert!(error_counters_supported(&Ok(Vec::new())), "an unknown version attempts the read conservatively");
    }

    #[test]
    fn pre_16_catalog_rows_use_their_historical_defaults() {
        let mut rows = empty();
        // PostgreSQL 15 has subdisableonerr but no suborigin; PostgreSQL 14 has
        // neither. The same JSON parser covers both without failing the whole read.
        rows.subscriptions = Ok(vec![subscription("sub_b", true, None, "slot_b", None, &["pub_a"])]);
        rows.workers = Ok(text_rows(&[["sub_b", "4242", "0/1000", "0/2000"]]));
        let health = node_health(&rows);
        let subscription = &health.subscriptions[0];
        assert_eq!(subscription.origin, "any", "before 16 all origins were applied");
        assert!(!subscription.origin_reported, "before 16 the server reports no suborigin");
        assert!(!subscription.disable_on_error, "before 15 there was no disable-on-error option");
        assert_eq!(subscription.publications, ["pub_a"]);
        assert!(!health.read_failed);
        assert_eq!(subscription.level, Level::Normal, "the implicit pre-16 any origin is not warning evidence");
    }

    #[test]
    fn a_reported_origin_still_warns_and_roundtrips_on_the_wire() {
        // PostgreSQL 16+ reports suborigin; an explicit `any` keeps the loop warning.
        let mut rows = empty();
        rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("any"), "slot_b", Some(false), &["pub_a"])]);
        rows.workers = Ok(text_rows(&[["sub_b", "4242", "0/1000", "0/2000"]]));
        let health = node_health(&rows);
        let subscription = &health.subscriptions[0];
        assert!(subscription.origin_reported);
        assert_eq!(subscription.level, Level::Warn);
        assert!(subscription.warnings.iter().any(|warning| warning.contains("ping-pong")));
        // The wire carries the flag so the app applies the same rule after a reload.
        let wire = serde_json::to_value(subscription).unwrap();
        assert_eq!(wire["origin_reported"], serde_json::json!(true));
        let parsed: super::SubscriptionHealth = serde_json::from_value(wire).unwrap();
        assert!(parsed.origin_reported);
        // Older replies without the flag count as not reported, never as a warning.
        let mut legacy = serde_json::to_value(subscription).unwrap();
        legacy.as_object_mut().unwrap().remove("origin_reported");
        let parsed: super::SubscriptionHealth = serde_json::from_value(legacy).unwrap();
        assert!(!parsed.origin_reported);
    }

    #[test]
    fn error_counts_bridge_the_column_renames_and_reject_missing_or_junk_counters() {
        let (apply, sync, conflicts) = error_counts(Some("{\"apply_error_count\":1,\"sync_error_count\":2}")).unwrap();
        assert_eq!((apply, sync), (Some(1), Some(2)));
        assert!(conflicts.is_empty(), "{conflicts:?}");
        let (apply, sync, conflicts) = error_counts(Some(
            "{\"apply_error_count\":1,\"sync_seq_error_count\":2,\"sync_table_error_count\":3,\"confl_delete_missing\":4}",
        ))
        .unwrap();
        assert_eq!((apply, sync), (Some(1), Some(5)), "the split sync counters sum back");
        assert_eq!(conflicts, [("delete missing", 4)]);
        assert!(error_counts(Some("{\"stats_reset\":\"2026-01-01\"}")).is_err());
        assert!(error_counts(None).is_err());
        assert!(error_counts(Some("not json")).is_err());
        assert!(error_counts(Some("{\"apply_error_count\":\"zero\",\"sync_error_count\":0}")).is_err());
    }

    #[test]
    fn pg19_conflict_counters_raise_a_critical_warning() {
        let mut rows = empty();
        rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("none"), "slot_b", Some(false), &["pub_a"])]);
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
    fn an_optional_cluster_read_failure_is_a_note_not_a_failed_check() {
        let denied = Err(ReadError::Denied("permission denied for function pg_control_system".to_string()));
        let mut rows = empty();
        rows.cluster = denied;
        let health = node_health(&rows);
        assert_eq!(health.level, Level::Normal);
        assert!(!health.read_failed);
        assert_eq!(health.notes.len(), 1);
        assert!(health.notes.iter().any(|note| note.contains("cluster id") && note.contains("permission denied")));
        assert!(health.subscriptions.is_empty() && health.slots.is_empty());
    }

    #[test]
    fn error_counter_failures_are_unknown_when_a_subscription_needs_them() {
        for version in ["PostgreSQL 16.4", "PostgreSQL 14.12"] {
            let mut rows = empty();
            rows.identity = Ok(text_rows(&[["shop", "db_owner", version, "10.0.0.1", "5432"]]));
            rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("none"), "slot_b", Some(false), &["pub_a"])]);
            rows.workers = Ok(text_rows(&[["sub_b", "4242", "0/1000", "0/2000"]]));
            rows.errors = Err(ReadError::Failed("error counters are unavailable".to_string()));
            let health = node_health(&rows);
            assert!(health.read_failed, "{version}: {health:?}");
            assert_eq!(health.level, Level::Unknown, "{version}");
        }

        let mut rows = empty();
        rows.identity = Ok(text_rows(&[["shop", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"]]));
        rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("none"), "slot_b", Some(false), &["pub_a"])]);
        rows.workers = Ok(text_rows(&[["sub_b", "4242", "0/1000", "0/2000"]]));
        rows.errors = Ok(text_rows(&[["sub_b", "not json"]]));
        let health = node_health(&rows);
        assert!(health.read_failed, "a malformed counter row is not zero errors");
        assert_eq!(health.level, Level::Unknown);
        assert!(health.notes.iter().any(|note| note.contains("could not be parsed")));
    }

    #[test]
    fn an_essential_read_failure_is_explicitly_unknown() {
        let mut rows = empty();
        rows.subscriptions = Err(ReadError::Failed("permission denied for table pg_subscription".to_string()));
        let health = node_health(&rows);
        assert!(health.read_failed);
        assert_eq!(health.level, Level::Unknown, "an unreadable catalog is not a healthy empty catalog");
        assert!(health.subscriptions.is_empty());
        assert!(health.notes.iter().any(|note| note.contains("subscriptions") && note.contains("permission denied")));

        let mut rows = empty();
        rows.subscriptions = Ok(vec![subscription("sub_b", true, Some("none"), "slot_b", Some(false), &["pub_a"])]);
        rows.workers = Err(ReadError::Failed("permission denied for view pg_stat_subscription".to_string()));
        let health = node_health(&rows);
        assert!(health.read_failed);
        assert_eq!(health.level, Level::Unknown, "an unreadable worker view is not proof that the worker is down");
        assert!(!health.subscriptions[0].warnings.iter().any(|warning| warning.contains("no apply worker")));
    }

    #[test]
    fn publication_read_and_parse_failures_are_unknown() {
        let mut rows = empty();
        rows.publications = Err(ReadError::Failed("permission denied for table pg_publication".to_string()));
        let health = node_health(&rows);
        assert!(health.read_failed);
        assert_eq!(health.level, Level::Unknown);

        let mut rows = empty();
        rows.publications = Ok(vec![vec![Some("pub_a".into()), Some("not-a-boolean".into()), Some("0".into())]]);
        let health = node_health(&rows);
        assert!(health.read_failed, "a malformed publication is not an empty publication list");
        assert_eq!(health.level, Level::Unknown);
        assert!(health.notes.iter().any(|note| note.contains("publications could not be parsed")));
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
