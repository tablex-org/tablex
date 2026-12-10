//! `server_stats`: one snapshot of the numbers a server shows on its load, per engine, as
//! `name -> value` with a unit. The sources are the ones the app's Server Dashboard reads
//! (PostgreSQL `pg_stat_*`, MySQL and MariaDB `SHOW GLOBAL STATUS`, ClickHouse `system.metrics` and
//! `system.events`, SQL Server `sys.dm_os_performance_counters`, Oracle `v$sysstat`, Db2 `MON_GET_DATABASE`, Firebird the `MON$` tables,
//! Redis `INFO`, MongoDB `serverStatus`). Pure text and parsing; nothing here talks to a server.
//!
//! Names say what they are: `*_total` is a counter that only grows since the server started (a
//! rate needs two samples, `sampled_at` apart), `*_bytes`, `*_seconds` and `*_percent` carry their
//! unit, anything else is a count or a level read now.

use crate::error::AgentError;
use crate::ports::ConnectionKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One number of the snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatItem {
    pub name: String,
    pub value: f64,
    /// `count`, `bytes`, `seconds`, `percent` or `counter` (grows since the server started).
    pub unit: String,
}

fn unit_of(name: &str) -> &'static str {
    if name.ends_with("_total") {
        "counter"
    } else if name.ends_with("_bytes") {
        "bytes"
    } else if name.ends_with("_seconds") {
        "seconds"
    } else if name.ends_with("_percent") {
        "percent"
    } else {
        "count"
    }
}

fn item(name: &str, value: f64) -> StatItem {
    StatItem { name: name.to_owned(), value, unit: unit_of(name).to_owned() }
}

/// Why `kind` has no snapshot, or `None`.
pub(crate) fn not_available(kind: ConnectionKind) -> Option<&'static str> {
    match kind {
        ConnectionKind::Sqlite | ConnectionKind::DuckDb => {
            Some("SQLite and DuckDB run inside the process that opened them: there is no server load to show")
        }
        _ => None,
    }
}

/// The statement that answers `(source name, value)` rows for a SQL engine, and the names it reads
/// mapped to ours.
pub(crate) fn sql(kind: ConnectionKind) -> Option<(&'static str, &'static [(&'static str, &'static str)])> {
    Some(match kind {
        ConnectionKind::PostgreSql => (
            "SELECT 'sessions_active', count(*) FILTER (WHERE state = 'active')::text FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'sessions_idle', count(*) FILTER (WHERE state = 'idle')::text FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'sessions_idle_in_transaction', count(*) FILTER (WHERE state LIKE 'idle in transaction%')::text FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'longest_query_seconds', COALESCE(round(max(EXTRACT(EPOCH FROM (clock_timestamp() - query_start))) FILTER (WHERE state = 'active')::numeric, 3), 0)::text FROM pg_catalog.pg_stat_activity WHERE backend_type = 'client backend' \
             UNION ALL SELECT 'commits_total', COALESCE(sum(xact_commit), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rollbacks_total', COALESCE(sum(xact_rollback), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_returned_total', COALESCE(sum(tup_returned), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_fetched_total', COALESCE(sum(tup_fetched), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_inserted_total', COALESCE(sum(tup_inserted), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_updated_total', COALESCE(sum(tup_updated), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'rows_deleted_total', COALESCE(sum(tup_deleted), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'deadlocks_total', COALESCE(sum(deadlocks), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'cache_hit_percent', COALESCE(round(100.0 * sum(blks_hit) / NULLIF(sum(blks_hit) + sum(blks_read), 0), 2), 0)::text FROM pg_catalog.pg_stat_database \
             UNION ALL SELECT 'database_size_bytes', pg_database_size(current_database())::text \
             UNION ALL SELECT 'locks_waiting', count(*)::text FROM pg_catalog.pg_locks WHERE NOT granted",
            &[],
        ),
        ConnectionKind::MySql | ConnectionKind::MariaDb => (
            "SHOW GLOBAL STATUS WHERE Variable_name IN ('Uptime', 'Threads_connected', 'Threads_running', 'Connections', 'Aborted_connects', 'Questions', 'Slow_queries', \
             'Com_commit', 'Com_rollback', 'Innodb_buffer_pool_read_requests', 'Innodb_buffer_pool_reads', 'Innodb_row_lock_waits', 'Bytes_received', 'Bytes_sent', 'Innodb_deadlocks')",
            &[
                ("Uptime", "uptime_seconds"),
                ("Threads_connected", "sessions_connected"),
                ("Threads_running", "sessions_running"),
                ("Connections", "connections_total"),
                ("Aborted_connects", "aborted_connects_total"),
                ("Questions", "queries_total"),
                ("Slow_queries", "slow_queries_total"),
                ("Com_commit", "commits_total"),
                ("Com_rollback", "rollbacks_total"),
                ("Innodb_buffer_pool_read_requests", "buffer_pool_read_requests_total"),
                ("Innodb_buffer_pool_reads", "buffer_pool_disk_reads_total"),
                ("Innodb_row_lock_waits", "row_lock_waits_total"),
                ("Bytes_received", "received_bytes_total"),
                ("Bytes_sent", "sent_bytes_total"),
                ("Innodb_deadlocks", "deadlocks_total"),
            ],
        ),
        ConnectionKind::ClickHouse => (
            "SELECT concat('m.', metric) AS name, toString(value) AS value FROM system.metrics WHERE metric IN ('Query', 'TCPConnection', 'HTTPConnection', 'MemoryTracking', 'BackgroundMergesAndMutationsPoolTask') \
             UNION ALL SELECT concat('e.', event) AS name, toString(value) AS value FROM system.events WHERE event IN ('Query', 'SelectedRows', 'InsertedRows', 'FailedQuery', 'SelectedBytes')",
            &[
                ("m.Query", "queries_running"),
                ("m.TCPConnection", "tcp_connections"),
                ("m.HTTPConnection", "http_connections"),
                ("m.MemoryTracking", "memory_bytes"),
                ("m.BackgroundMergesAndMutationsPoolTask", "background_tasks"),
                ("e.Query", "queries_total"),
                ("e.SelectedRows", "rows_read_total"),
                ("e.InsertedRows", "rows_inserted_total"),
                ("e.FailedQuery", "failed_queries_total"),
                ("e.SelectedBytes", "read_bytes_total"),
            ],
        ),
        ConnectionKind::Mssql => (
            "SELECT RTRIM(counter_name), CAST(cntr_value AS varchar(40)) FROM sys.dm_os_performance_counters \
             WHERE counter_name IN ('User Connections', 'Batch Requests/sec', 'Transactions/sec', 'Page life expectancy', 'Lock Waits/sec', 'Number of Deadlocks/sec', 'Total Server Memory (KB)', 'SQL Compilations/sec') \
             AND (instance_name = '' OR RTRIM(instance_name) = '_Total') \
             UNION ALL SELECT 'sessions_' + LOWER(status), CAST(COUNT(*) AS varchar(10)) FROM sys.dm_exec_sessions WHERE is_user_process = 1 AND session_id <> @@SPID GROUP BY LOWER(status) \
             UNION ALL SELECT 'requests_blocked', CAST(COUNT(*) AS varchar(10)) FROM sys.dm_exec_requests WHERE blocking_session_id > 0",
            &[
                ("User Connections", "user_connections"),
                ("Batch Requests/sec", "batch_requests_total"),
                ("Transactions/sec", "transactions_total"),
                ("Page life expectancy", "page_life_expectancy_seconds"),
                ("Lock Waits/sec", "lock_waits_total"),
                ("Number of Deadlocks/sec", "deadlocks_total"),
                ("Total Server Memory (KB)", "server_memory_kb"),
                ("SQL Compilations/sec", "compilations_total"),
                ("requests_blocked", "requests_blocked"),
            ],
        ),
        ConnectionKind::Oracle => (
            "SELECT name, TO_CHAR(value) FROM v$sysstat WHERE name IN ('user commits', 'user rollbacks', 'physical reads', 'physical writes', 'redo size', 'parse count (total)', 'execute count', 'session logical reads') \
             UNION ALL SELECT 'sess_' || LOWER(status), TO_CHAR(COUNT(*)) FROM v$session WHERE type = 'USER' AND sid <> SYS_CONTEXT('USERENV', 'SID') GROUP BY status \
             UNION ALL SELECT 'sess_blocked', TO_CHAR(COUNT(*)) FROM v$session WHERE type = 'USER' AND blocking_session IS NOT NULL",
            &[
                ("user commits", "commits_total"),
                ("user rollbacks", "rollbacks_total"),
                ("physical reads", "physical_reads_total"),
                ("physical writes", "physical_writes_total"),
                ("redo size", "redo_bytes_total"),
                ("parse count (total)", "parses_total"),
                ("execute count", "statements_total"),
                ("session logical reads", "logical_reads_total"),
                ("sess_active", "sessions_active"),
                ("sess_inactive", "sessions_inactive"),
                ("sess_blocked", "sessions_blocked"),
            ],
        ),
        // The app's dashboard statement (`MON_GET_DATABASE` and `MON_GET_TRANSACTION_LOG`, all members; the counters
        // are totals since the database was activated), one row, turned into (name, value) rows. It needs EXECUTE on
        // the monitoring functions and one of DATAACCESS, DBADM, SQLADM or WLMADM. `log_available` is NULL when the
        // log is infinite: that number is then left out.
        ConnectionKind::Db2 => (
            "SELECT u.n, VARCHAR(u.v) FROM (SELECT d.conns, d.executing, d.commits, d.rollbacks, d.rows_read, d.rows_returned, d.rows_inserted, d.rows_updated, d.rows_deleted, \
             d.lock_waits, d.deadlocks, d.lock_timeouts, d.sort_overflows, d.logical_reads, d.physical_reads, l.log_used, l.log_available \
             FROM (SELECT SUM(APPLS_CUR_CONS) AS conns, SUM(APPLS_IN_DB2) AS executing, SUM(TOTAL_APP_COMMITS) AS commits, SUM(TOTAL_APP_ROLLBACKS) AS rollbacks, \
             SUM(ROWS_READ) AS rows_read, SUM(ROWS_RETURNED) AS rows_returned, SUM(ROWS_INSERTED) AS rows_inserted, SUM(ROWS_UPDATED) AS rows_updated, \
             SUM(ROWS_DELETED) AS rows_deleted, SUM(LOCK_WAITS) AS lock_waits, SUM(DEADLOCKS) AS deadlocks, SUM(LOCK_TIMEOUTS) AS lock_timeouts, \
             SUM(SORT_OVERFLOWS) AS sort_overflows, SUM(POOL_DATA_L_READS + POOL_INDEX_L_READS) AS logical_reads, \
             SUM(POOL_DATA_P_READS + POOL_INDEX_P_READS) AS physical_reads FROM TABLE(MON_GET_DATABASE(-2))) d, \
             (SELECT SUM(TOTAL_LOG_USED) AS log_used, SUM(CASE WHEN TOTAL_LOG_AVAILABLE >= 0 THEN TOTAL_LOG_AVAILABLE END) AS log_available \
             FROM TABLE(MON_GET_TRANSACTION_LOG(-2))) l) t, \
             LATERAL (VALUES ('sessions_connected', CAST(t.conns AS DECIMAL(31, 0))), ('sessions_running', CAST(t.executing AS DECIMAL(31, 0))), \
             ('commits_total', CAST(t.commits AS DECIMAL(31, 0))), ('rollbacks_total', CAST(t.rollbacks AS DECIMAL(31, 0))), \
             ('rows_read_total', CAST(t.rows_read AS DECIMAL(31, 0))), ('rows_returned_total', CAST(t.rows_returned AS DECIMAL(31, 0))), \
             ('rows_inserted_total', CAST(t.rows_inserted AS DECIMAL(31, 0))), ('rows_updated_total', CAST(t.rows_updated AS DECIMAL(31, 0))), \
             ('rows_deleted_total', CAST(t.rows_deleted AS DECIMAL(31, 0))), ('lock_waits_total', CAST(t.lock_waits AS DECIMAL(31, 0))), \
             ('deadlocks_total', CAST(t.deadlocks AS DECIMAL(31, 0))), ('lock_timeouts_total', CAST(t.lock_timeouts AS DECIMAL(31, 0))), \
             ('sort_overflows_total', CAST(t.sort_overflows AS DECIMAL(31, 0))), \
             ('buffer_pool_logical_reads_total', CAST(t.logical_reads AS DECIMAL(31, 0))), \
             ('buffer_pool_physical_reads_total', CAST(t.physical_reads AS DECIMAL(31, 0))), \
             ('buffer_pool_hit_percent', CAST(ROUND(100.0 * (t.logical_reads - t.physical_reads) / NULLIF(t.logical_reads, 0), 2) AS DECIMAL(31, 2))), \
             ('log_used_bytes', CAST(t.log_used AS DECIMAL(31, 0))), ('log_available_bytes', CAST(t.log_available AS DECIMAL(31, 0)))) AS u(n, v)",
            &[],
        ),
        // The monitoring tables the app's dashboard reads (`MON$DATABASE`, `MON$ATTACHMENTS`, `MON$STATEMENTS`, `MON$TRANSACTIONS`,
        // `MON$IO_STATS`, `MON$RECORD_STATS`, `MON$MEMORY_USAGE`), as (name, value) rows. The counters are totals of the database since its first
        // attachment opened it (group 0 of the statistics); `transactions_total` is the number the next transaction gets, so it counts the
        // transactions started. The sessions are those of clients other than this one. Firebird 3 and later.
        ConnectionKind::Firebird => (
            "SELECT 'sessions_active', CAST(COUNT(*) AS VARCHAR(40)) FROM MON$ATTACHMENTS x WHERE x.MON$SYSTEM_FLAG = 0 AND x.MON$ATTACHMENT_ID <> CURRENT_CONNECTION \
             AND EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) \
             UNION ALL SELECT 'sessions_idle', CAST(COUNT(*) AS VARCHAR(40)) FROM MON$ATTACHMENTS x WHERE x.MON$SYSTEM_FLAG = 0 AND x.MON$ATTACHMENT_ID <> CURRENT_CONNECTION \
             AND NOT EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) \
             AND NOT EXISTS (SELECT 1 FROM MON$TRANSACTIONS t WHERE t.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID) \
             UNION ALL SELECT 'sessions_idle_in_transaction', CAST(COUNT(*) AS VARCHAR(40)) FROM MON$ATTACHMENTS x WHERE x.MON$SYSTEM_FLAG = 0 AND x.MON$ATTACHMENT_ID <> CURRENT_CONNECTION \
             AND NOT EXISTS (SELECT 1 FROM MON$STATEMENTS s WHERE s.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID AND s.MON$STATE = 1) \
             AND EXISTS (SELECT 1 FROM MON$TRANSACTIONS t WHERE t.MON$ATTACHMENT_ID = x.MON$ATTACHMENT_ID) \
             UNION ALL SELECT 'longest_query_seconds', CAST(COALESCE(MAX(DATEDIFF(SECOND, MON$TIMESTAMP, CURRENT_TIMESTAMP)), 0) AS VARCHAR(40)) FROM MON$STATEMENTS \
             WHERE MON$STATE = 1 AND MON$ATTACHMENT_ID <> CURRENT_CONNECTION \
             UNION ALL SELECT 'transactions_total', CAST(MON$NEXT_TRANSACTION AS VARCHAR(40)) FROM MON$DATABASE \
             UNION ALL SELECT 'oldest_active_transaction_gap', CAST(MON$NEXT_TRANSACTION - MON$OLDEST_ACTIVE AS VARCHAR(40)) FROM MON$DATABASE \
             UNION ALL SELECT 'database_size_bytes', CAST(CAST(MON$PAGES AS BIGINT) * MON$PAGE_SIZE AS VARCHAR(40)) FROM MON$DATABASE \
             UNION ALL SELECT 'page_reads_total', CAST(COALESCE(SUM(MON$PAGE_READS), 0) AS VARCHAR(40)) FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'page_writes_total', CAST(COALESCE(SUM(MON$PAGE_WRITES), 0) AS VARCHAR(40)) FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'page_fetches_total', CAST(COALESCE(SUM(MON$PAGE_FETCHES), 0) AS VARCHAR(40)) FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'cache_hit_percent', CAST(COALESCE(ROUND(100.0 * (SUM(MON$PAGE_FETCHES) - SUM(MON$PAGE_READS)) / NULLIF(SUM(MON$PAGE_FETCHES), 0), 2), 0) AS VARCHAR(40)) \
             FROM MON$IO_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_read_sequential_total', CAST(COALESCE(SUM(MON$RECORD_SEQ_READS), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_read_indexed_total', CAST(COALESCE(SUM(MON$RECORD_IDX_READS), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_inserted_total', CAST(COALESCE(SUM(MON$RECORD_INSERTS), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_updated_total', CAST(COALESCE(SUM(MON$RECORD_UPDATES), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'rows_deleted_total', CAST(COALESCE(SUM(MON$RECORD_DELETES), 0) AS VARCHAR(40)) FROM MON$RECORD_STATS WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'memory_bytes', CAST(COALESCE(SUM(MON$MEMORY_USED), 0) AS VARCHAR(40)) FROM MON$MEMORY_USAGE WHERE MON$STAT_GROUP = 0 \
             UNION ALL SELECT 'memory_peak_bytes', CAST(COALESCE(SUM(MON$MAX_MEMORY_USED), 0) AS VARCHAR(40)) FROM MON$MEMORY_USAGE WHERE MON$STAT_GROUP = 0",
            &[],
        ),
        _ => return None,
    })
}

/// The `(name, value)` rows of [`sql`], with the PostgreSQL ones (which already carry our names) and
/// the mapped others. SQL Server's `Total Server Memory (KB)` is turned into bytes.
pub(crate) fn from_rows(kind: ConnectionKind, map: &[(&str, &str)], rows: &[Vec<String>]) -> Vec<StatItem> {
    rows.iter()
        .filter(|row| row.len() >= 2)
        .filter_map(|row| {
            let source = row[0].trim();
            let value = row[1].trim().parse::<f64>().ok().filter(|value| value.is_finite())?;
            let name = if map.is_empty() { source } else { map.iter().find(|(from, _)| *from == source)?.1 };
            Some(match (kind, name) {
                (ConnectionKind::Mssql, "server_memory_kb") => item("server_memory_bytes", value * 1024.0),
                _ => item(name, value),
            })
        })
        .collect()
}

/// The numbers of a Redis `INFO` text that say how the server is doing.
pub(crate) fn redis_items(text: &str) -> Vec<StatItem> {
    const KEYS: [(&str, &str); 12] = [
        ("connected_clients", "clients_connected"),
        ("blocked_clients", "clients_blocked"),
        ("used_memory", "memory_bytes"),
        ("total_commands_processed", "commands_total"),
        ("total_connections_received", "connections_total"),
        ("keyspace_hits", "keyspace_hits_total"),
        ("keyspace_misses", "keyspace_misses_total"),
        ("evicted_keys", "evicted_keys_total"),
        ("expired_keys", "expired_keys_total"),
        ("instantaneous_ops_per_sec", "ops_per_second_count"),
        ("uptime_in_seconds", "uptime_seconds"),
        ("rejected_connections", "rejected_connections_total"),
    ];
    let mut out: Vec<StatItem> = text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let name = KEYS.iter().find(|(from, _)| *from == key.trim())?.1;
            Some(item(name, value.trim().parse::<f64>().ok().filter(|v| v.is_finite())?))
        })
        .collect();
    // `db0:keys=3,expires=0` lines: the keys of all databases.
    let keys: f64 = text
        .lines()
        .filter(|line| line.starts_with("db") && line.contains(":keys="))
        .filter_map(|line| line.split("keys=").nth(1)?.split(',').next()?.trim().parse::<f64>().ok())
        .sum();
    out.push(item("keys", keys));
    out
}

/// The numbers of the `INFO` of several servers as the cluster's: each is added up, but the uptime, which is the shortest of them.
pub(crate) fn redis_items_summed<'a>(texts: impl IntoIterator<Item = &'a str>) -> Vec<StatItem> {
    let mut total: Vec<StatItem> = Vec::new();
    for text in texts {
        for item in redis_items(text) {
            match total.iter_mut().find(|known| known.name == item.name) {
                Some(known) if item.name == "uptime_seconds" => known.value = known.value.min(item.value),
                Some(known) => known.value += item.value,
                None => total.push(item),
            }
        }
    }
    total
}

fn ejson_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Object(object) if object.len() == 1 => {
            let (key, inner) = object.iter().next()?;
            matches!(key.as_str(), "$numberInt" | "$numberLong" | "$numberDouble").then(|| inner.as_str()?.parse().ok()).flatten()
        }
        _ => None,
    }
}

/// The counters of a `serverStatus` reply. `ok: 0` is an error with the server's words; a section
/// the server leaves out is a missing number, never an error.
pub(crate) fn mongo_items(reply: &Value) -> Result<Vec<StatItem>, AgentError> {
    if ejson_number(&reply["ok"]).is_some_and(|ok| ok == 0.0) {
        return Err(AgentError::Unsupported(format!(
            "the server refused serverStatus: {}",
            reply["errmsg"].as_str().unwrap_or("no reason given (it may need the clusterMonitor role)")
        )));
    }
    const FIELDS: [(&str, &[&str], f64); 14] = [
        ("connections_current", &["connections", "current"], 1.0),
        ("connections_available", &["connections", "available"], 1.0),
        ("connections_total", &["connections", "totalCreated"], 1.0),
        ("inserts_total", &["opcounters", "insert"], 1.0),
        ("queries_total", &["opcounters", "query"], 1.0),
        ("updates_total", &["opcounters", "update"], 1.0),
        ("deletes_total", &["opcounters", "delete"], 1.0),
        ("commands_total", &["opcounters", "command"], 1.0),
        ("resident_memory_bytes", &["mem", "resident"], 1_048_576.0),
        ("virtual_memory_bytes", &["mem", "virtual"], 1_048_576.0),
        ("received_bytes_total", &["network", "bytesIn"], 1.0),
        ("sent_bytes_total", &["network", "bytesOut"], 1.0),
        ("queued_operations", &["globalLock", "currentQueue", "total"], 1.0),
        ("uptime_seconds", &["uptime"], 1.0),
    ];
    Ok(FIELDS
        .iter()
        .filter_map(|(name, path, factor)| {
            let value = path.iter().try_fold(reply, |at, key| at.get(*key))?;
            Some(item(name, ejson_number(value)? * factor))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_follow_the_names_and_every_server_engine_has_a_statement() {
        assert_eq!(unit_of("commits_total"), "counter");
        assert_eq!(unit_of("memory_bytes"), "bytes");
        assert_eq!(unit_of("uptime_seconds"), "seconds");
        assert_eq!(unit_of("cache_hit_percent"), "percent");
        assert_eq!(unit_of("sessions_active"), "count");
        for kind in ConnectionKind::ALL {
            let has = sql(kind).is_some();
            let other = matches!(kind, ConnectionKind::MongoDb | ConnectionKind::Redis) || not_available(kind).is_some();
            assert!(has ^ other, "{kind:?}");
        }
    }

    #[test]
    fn rows_are_mapped_and_unknown_names_dropped() {
        let (_, map) = sql(ConnectionKind::MySql).unwrap();
        let rows = vec![
            vec!["Threads_connected".to_owned(), "12".to_owned()],
            vec!["Questions".to_owned(), "9000".to_owned()],
            vec!["Surprise".to_owned(), "1".to_owned()],
            vec!["Uptime".to_owned(), "not a number".to_owned()],
        ];
        let items = from_rows(ConnectionKind::MySql, map, &rows);
        assert_eq!(items, vec![item("sessions_connected", 12.0), item("queries_total", 9000.0)]);
        let (_, map) = sql(ConnectionKind::Mssql).unwrap();
        let rows = vec![vec!["Total Server Memory (KB)".to_owned(), "2048".to_owned()]];
        assert_eq!(from_rows(ConnectionKind::Mssql, map, &rows), vec![item("server_memory_bytes", 2_097_152.0)]);
        let rows = vec![vec!["sessions_active".to_owned(), "3".to_owned()]];
        assert_eq!(from_rows(ConnectionKind::PostgreSql, &[], &rows), vec![item("sessions_active", 3.0)]);
    }

    #[test]
    fn redis_info_and_mongo_server_status_become_numbers() {
        let info = "# Clients\r\nconnected_clients:4\r\nused_memory:1048576\r\ntotal_commands_processed:77\r\nrole:master\r\n# Keyspace\r\ndb0:keys=3,expires=0,avg_ttl=0\r\ndb1:keys=2,expires=1,avg_ttl=0\r\n";
        let items = redis_items(info);
        let get = |name: &str| items.iter().find(|i| i.name == name).map(|i| i.value);
        assert_eq!((get("clients_connected"), get("memory_bytes"), get("commands_total"), get("keys")), (Some(4.0), Some(1_048_576.0), Some(77.0), Some(5.0)));
        let reply = serde_json::json!({"ok": {"$numberDouble": "1.0"}, "uptime": {"$numberDouble": "100.0"},
            "connections": {"current": {"$numberInt": "7"}, "available": 800}, "mem": {"resident": 512}, "opcounters": {"insert": {"$numberLong": "10"}}});
        let items = mongo_items(&reply).unwrap();
        let get = |name: &str| items.iter().find(|i| i.name == name).map(|i| (i.value, i.unit.clone()));
        assert_eq!(get("connections_current"), Some((7.0, "count".into())));
        assert_eq!(get("resident_memory_bytes"), Some((512.0 * 1_048_576.0, "bytes".into())));
        assert_eq!(get("inserts_total"), Some((10.0, "counter".into())));
        assert_eq!(get("deletes_total"), None);
        let denied = serde_json::json!({"ok": 0, "errmsg": "not authorized"});
        assert!(mongo_items(&denied).unwrap_err().to_string().contains("not authorized"));
    }
}
