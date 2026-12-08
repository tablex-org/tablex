//! What each kind of server gives a dashboard, as data: the charts, the statement (or command) that reads the counters, and how its
//! answer becomes a [`Raw`] reading.
//!
//! PostgreSQL reads `pg_stat_activity`, `pg_stat_database` and `pg_locks` in one statement; MySQL and MariaDB `SHOW GLOBAL STATUS`;
//! ClickHouse `system.metrics` and `system.events`; Redis `INFO`; MongoDB the `serverStatus` command. Every statement is a plain read. **Nothing typed or read from the
//! server is spliced into SQL**: the statements are constants.
//!
//! Not done: SQL Server (`sys.dm_os_performance_counters` keeps its per-second counters as running totals next to base counters, and
//! there is no SQL Server to check a reading against).

use std::sync::Arc;

use super::series::{ChartDef, Expr, Raw, SeriesDef, Unit};
use super::session::DashSession;
use crate::connections::{ConnectionKind, SavedConnection};
use crate::sql_account::catalog::{ReadError, TextRows};
use engine_connect::preset::Quirk;

/// The kinds of server that have a dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Family {
    Postgres,
    /// MySQL and MariaDB.
    Mysql,
    Clickhouse,
    Redis,
    Mongo,
}

impl Family {
    /// The family of a saved connection; `None`: its server has no dashboard (a preset that is not the engine it speaks the
    /// protocol of: CockroachDB, TiDB, FerretDB and the like, do not keep these counters).
    pub(in crate::app) fn of(saved: &SavedConnection) -> Option<Self> {
        if saved.has_quirk(Quirk::NoProcessList) || saved.preset.is_some_and(|preset| matches!(preset.id, "tidb" | "ferretdb")) {
            return None;
        }
        match saved.kind {
            ConnectionKind::Postgres => Some(Self::Postgres),
            ConnectionKind::Mysql | ConnectionKind::Mariadb => Some(Self::Mysql),
            ConnectionKind::Clickhouse => Some(Self::Clickhouse),
            ConnectionKind::Redis => Some(Self::Redis),
            ConnectionKind::Mongodb => Some(Self::Mongo),
            ConnectionKind::Mssql | ConnectionKind::Oracle | ConnectionKind::Db2 | ConnectionKind::Sqlite | ConnectionKind::Duckdb => None,
        }
    }

    pub(super) fn charts(self) -> &'static [ChartDef] {
        match self {
            Self::Postgres => POSTGRES_CHARTS,
            Self::Mysql => MYSQL_CHARTS,
            Self::Clickhouse => CLICKHOUSE_CHARTS,
            Self::Redis => REDIS_CHARTS,
            Self::Mongo => MONGO_CHARTS,
        }
    }
}

const fn gauge(label: &'static str, key: &'static str) -> SeriesDef {
    SeriesDef { label, expr: Expr::Gauge(key) }
}

const fn rate(label: &'static str, keys: &'static [&'static str]) -> SeriesDef {
    SeriesDef { label, expr: Expr::Rate(keys) }
}

const fn delta(label: &'static str, keys: &'static [&'static str]) -> SeriesDef {
    SeriesDef { label, expr: Expr::Delta(keys) }
}

const fn percent(part: &'static [&'static str], total: &'static [&'static str]) -> SeriesDef {
    SeriesDef { label: "", expr: Expr::Percent { part, total } }
}

const fn chart(id: &'static str, unit: Unit, series: &'static [SeriesDef]) -> ChartDef {
    ChartDef { id, unit, series }
}

// ---- PostgreSQL --------------------------------------------------------------------------------------------------------------

/// The columns of [`POSTGRES_SQL`], in order. The counters are totals since the statistics were reset, summed over the databases
/// of the server; the sessions are those of clients other than this one.
const POSTGRES_KEYS: [&str; 15] = [
    "sess_active",
    "sess_idle",
    "sess_idle_tx",
    "longest_query",
    "xact_commit",
    "xact_rollback",
    "tup_returned",
    "tup_fetched",
    "tup_inserted",
    "tup_updated",
    "tup_deleted",
    "blks_hit",
    "blks_read",
    "db_size",
    "locks_waiting",
];

/// The tag the dashboard's own statements carry, so `pg_stat_statements` can leave them out of Top queries.
const TAG: &str = "tablex dashboard";

const POSTGRES_SQL: &str = "/* tablex dashboard */ SELECT a.active, a.idle, a.idle_tx, a.longest, d.commits, d.rollbacks, d.returned, d.fetched, d.inserted, d.updated, d.deleted, d.hit, d.read, s.size, l.waiting \
FROM (SELECT count(*) FILTER (WHERE state = 'active')::float8 AS active, count(*) FILTER (WHERE state = 'idle')::float8 AS idle, \
count(*) FILTER (WHERE state LIKE 'idle in transaction%')::float8 AS idle_tx, \
COALESCE(max(EXTRACT(EPOCH FROM clock_timestamp() - query_start)) FILTER (WHERE state = 'active'), 0)::float8 AS longest \
FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()) a, \
(SELECT COALESCE(sum(xact_commit), 0)::float8 AS commits, COALESCE(sum(xact_rollback), 0)::float8 AS rollbacks, COALESCE(sum(tup_returned), 0)::float8 AS returned, \
COALESCE(sum(tup_fetched), 0)::float8 AS fetched, COALESCE(sum(tup_inserted), 0)::float8 AS inserted, COALESCE(sum(tup_updated), 0)::float8 AS updated, \
COALESCE(sum(tup_deleted), 0)::float8 AS deleted, COALESCE(sum(blks_hit), 0)::float8 AS hit, COALESCE(sum(blks_read), 0)::float8 AS read FROM pg_stat_database) d, \
(SELECT pg_database_size(current_database())::float8 AS size) s, \
(SELECT count(*)::float8 AS waiting FROM pg_locks WHERE NOT granted) l";

/// Whether the server has the `pg_stat_statements` extension created, and its version (the columns' names changed in 13).
const POSTGRES_TOP_PROBE: &str =
    "/* tablex dashboard */ SELECT current_setting('server_version_num'), (SELECT count(*) FROM pg_extension WHERE extname = 'pg_stat_statements')::text";

fn postgres_top_sql(version_num: u32) -> String {
    let (total, mean) = if version_num >= 130_000 { ("total_exec_time", "mean_exec_time") } else { ("total_time", "mean_time") };
    format!(
        "/* {TAG} */ SELECT left(regexp_replace(query, '\\s+', ' ', 'g'), 300), calls::float8, {total}::float8, {mean}::float8, rows::float8 \
FROM pg_stat_statements WHERE query NOT LIKE '%{TAG}%' ORDER BY {total} DESC LIMIT {TOP_ROWS}"
    )
}

const POSTGRES_CHARTS: &[ChartDef] = &[
    chart("sessions", Unit::Count, &[gauge("Active", "sess_active"), gauge("Idle", "sess_idle"), gauge("Idle in transaction", "sess_idle_tx")]),
    chart("tps", Unit::PerSec, &[rate("", &["xact_commit", "xact_rollback"])]),
    chart("rows_read", Unit::PerSec, &[rate("Returned", &["tup_returned"]), rate("Fetched", &["tup_fetched"])]),
    chart("rows_written", Unit::PerSec, &[rate("Inserted", &["tup_inserted"]), rate("Updated", &["tup_updated"]), rate("Deleted", &["tup_deleted"])]),
    chart("cache_hit", Unit::Percent, &[percent(&["blks_hit"], &["blks_hit", "blks_read"])]),
    chart("blocks_read", Unit::PerSec, &[rate("", &["blks_read"])]),
    chart("locks_waiting", Unit::Count, &[gauge("", "locks_waiting")]),
    chart("longest_query", Unit::Seconds, &[gauge("", "longest_query")]),
    chart("db_size", Unit::Bytes, &[gauge("", "db_size")]),
];

// ---- MySQL, MariaDB ----------------------------------------------------------------------------------------------------------

const MYSQL_STATUS: [&str; 13] = [
    "Threads_connected",
    "Threads_running",
    "Questions",
    "Innodb_buffer_pool_read_requests",
    "Innodb_buffer_pool_reads",
    "Innodb_rows_read",
    "Innodb_rows_inserted",
    "Innodb_rows_updated",
    "Innodb_rows_deleted",
    "Slow_queries",
    "Innodb_row_lock_waits",
    "Bytes_received",
    "Bytes_sent",
];

const MYSQL_SQL: &str = "SHOW GLOBAL STATUS WHERE Variable_name IN ('Threads_connected', 'Threads_running', 'Questions', 'Innodb_buffer_pool_read_requests', \
'Innodb_buffer_pool_reads', 'Innodb_rows_read', 'Innodb_rows_inserted', 'Innodb_rows_updated', 'Innodb_rows_deleted', 'Slow_queries', \
'Innodb_row_lock_waits', 'Bytes_received', 'Bytes_sent')";

const MYSQL_CHARTS: &[ChartDef] = &[
    chart("threads", Unit::Count, &[gauge("Connected", "Threads_connected"), gauge("Running", "Threads_running")]),
    chart("qps", Unit::PerSec, &[rate("", &["Questions"])]),
    chart("bp_hit", Unit::Percent, &[percent(&["bp_hit"], &["Innodb_buffer_pool_read_requests"])]),
    chart("rows_read", Unit::PerSec, &[rate("", &["Innodb_rows_read"])]),
    chart(
        "rows_written",
        Unit::PerSec,
        &[rate("Inserted", &["Innodb_rows_inserted"]), rate("Updated", &["Innodb_rows_updated"]), rate("Deleted", &["Innodb_rows_deleted"])],
    ),
    chart("slow_queries", Unit::Count, &[delta("", &["Slow_queries"])]),
    chart("lock_waits", Unit::Count, &[delta("", &["Innodb_row_lock_waits"])]),
    chart("traffic", Unit::BytesPerSec, &[rate("In", &["Bytes_received"]), rate("Out", &["Bytes_sent"])]),
];

// ---- ClickHouse --------------------------------------------------------------------------------------------------------------

const CLICKHOUSE_KEYS: [&str; 9] = ["m.Query", "m.TCPConnection", "m.HTTPConnection", "m.MemoryTracking", "e.Query", "e.SelectedRows", "e.InsertedRows", "e.FailedQuery", "e.Unused"];

const CLICKHOUSE_SQL: &str = "SELECT concat('m.', metric) AS name, toString(value) AS value FROM system.metrics WHERE metric IN ('Query', 'TCPConnection', 'HTTPConnection', 'MemoryTracking') \
UNION ALL SELECT concat('e.', event) AS name, toString(value) AS value FROM system.events WHERE event IN ('Query', 'SelectedRows', 'InsertedRows', 'FailedQuery')";

const CLICKHOUSE_CHARTS: &[ChartDef] = &[
    chart("running_queries", Unit::Count, &[gauge("", "m.Query")]),
    chart("connections", Unit::Count, &[gauge("TCP", "m.TCPConnection"), gauge("HTTP", "m.HTTPConnection")]),
    chart("memory", Unit::Bytes, &[gauge("", "m.MemoryTracking")]),
    chart("qps", Unit::PerSec, &[rate("", &["e.Query"])]),
    chart("rows_read", Unit::PerSec, &[rate("", &["e.SelectedRows"])]),
    chart("rows_inserted", Unit::PerSec, &[rate("", &["e.InsertedRows"])]),
    chart("failed_queries", Unit::Count, &[delta("", &["e.FailedQuery"])]),
];

// ---- Redis -------------------------------------------------------------------------------------------------------------------

const REDIS_KEYS: [&str; 5] = ["connected_clients", "total_commands_processed", "used_memory", "keyspace_hits", "keyspace_misses"];

const REDIS_CHARTS: &[ChartDef] = &[
    chart("clients", Unit::Count, &[gauge("", "connected_clients")]),
    chart("ops", Unit::PerSec, &[rate("", &["total_commands_processed"])]),
    chart("memory", Unit::Bytes, &[gauge("", "used_memory")]),
    chart("hit_ratio", Unit::Percent, &[percent(&["keyspace_hits"], &["keyspace_hits", "keyspace_misses"])]),
    chart("keys", Unit::Count, &[gauge("", "keys")]),
];

// ---- MongoDB -----------------------------------------------------------------------------------------------------------------

const MIB: f64 = 1_048_576.0;

/// What the charts read of the `serverStatus` document: the key, where it is in the document, and the factor that gives it its unit.
/// A section the server does not have (a mongos has no `wiredTiger`, a 4.4 counts no `metrics.document`) gives no key, so its charts
/// have no data.
const MONGO_FIELDS: [(&str, &[&str], f64); 19] = [
    ("op_insert", &["opcounters", "insert"], 1.0),
    ("op_query", &["opcounters", "query"], 1.0),
    ("op_update", &["opcounters", "update"], 1.0),
    ("op_delete", &["opcounters", "delete"], 1.0),
    ("op_getmore", &["opcounters", "getmore"], 1.0),
    ("op_command", &["opcounters", "command"], 1.0),
    ("conn_current", &["connections", "current"], 1.0),
    ("conn_available", &["connections", "available"], 1.0),
    ("net_in", &["network", "bytesIn"], 1.0),
    ("net_out", &["network", "bytesOut"], 1.0),
    ("mem_resident", &["mem", "resident"], MIB),
    ("wt_cache_used", &["wiredTiger", "cache", "bytes currently in the cache"], 1.0),
    ("wt_cache_max", &["wiredTiger", "cache", "maximum bytes configured"], 1.0),
    ("clients_readers", &["globalLock", "activeClients", "readers"], 1.0),
    ("clients_writers", &["globalLock", "activeClients", "writers"], 1.0),
    ("doc_returned", &["metrics", "document", "returned"], 1.0),
    ("doc_inserted", &["metrics", "document", "inserted"], 1.0),
    ("doc_updated", &["metrics", "document", "updated"], 1.0),
    ("doc_deleted", &["metrics", "document", "deleted"], 1.0),
];

const MONGO_CHARTS: &[ChartDef] = &[
    chart("connections", Unit::Count, &[gauge("Connected", "conn_current"), gauge("Available", "conn_available")]),
    chart("ops_read", Unit::PerSec, &[rate("Query", &["op_query"]), rate("Getmore", &["op_getmore"])]),
    chart("ops_write", Unit::PerSec, &[rate("Inserted", &["op_insert"]), rate("Updated", &["op_update"]), rate("Deleted", &["op_delete"])]),
    chart("ops", Unit::PerSec, &[rate("", &["op_command"])]),
    chart("docs_read", Unit::PerSec, &[rate("", &["doc_returned"])]),
    chart("docs_written", Unit::PerSec, &[rate("Inserted", &["doc_inserted"]), rate("Updated", &["doc_updated"]), rate("Deleted", &["doc_deleted"])]),
    chart("traffic", Unit::BytesPerSec, &[rate("In", &["net_in"]), rate("Out", &["net_out"])]),
    chart("memory", Unit::Bytes, &[gauge("", "mem_resident")]),
    chart("wt_cache", Unit::Bytes, &[gauge("Used", "wt_cache_used"), gauge("Maximum", "wt_cache_max")]),
    chart("active_clients", Unit::Count, &[gauge("Readers", "clients_readers"), gauge("Writers", "clients_writers")]),
];

// ---- parsing -----------------------------------------------------------------------------------------------------------------

/// A finite number out of a cell; `None` for NULL and for what is not a number.
fn number(cell: Option<&String>) -> Option<f64> {
    cell?.trim().parse::<f64>().ok().filter(|value| value.is_finite())
}

/// The cells of the one row [`POSTGRES_SQL`] answers, by [`POSTGRES_KEYS`].
pub(super) fn parse_postgres(rows: &TextRows) -> Result<Vec<(&'static str, f64)>, ReadError> {
    let row = rows.first().ok_or_else(|| ReadError::Malformed("the server did not answer its statistics".into()))?;
    Ok(POSTGRES_KEYS.iter().enumerate().filter_map(|(at, key)| Some((*key, number(row.get(at)?.as_ref())?))).collect())
}

/// A row of two cells (a name and a number) as such.
fn name_value(row: &[Option<String>]) -> Option<(&str, f64)> {
    Some((row.first()?.as_deref()?, number(row.get(1)?.as_ref())?))
}

/// The rows (name, value) of `SHOW GLOBAL STATUS`, and the hits the buffer pool served (requests that were not reads from disk).
pub(super) fn parse_mysql(rows: &TextRows) -> Vec<(&'static str, f64)> {
    let mut values: Vec<(&'static str, f64)> = rows
        .iter()
        .filter_map(|row| {
            let (name, value) = name_value(row)?;
            Some((*MYSQL_STATUS.iter().find(|key| key.eq_ignore_ascii_case(name))?, value))
        })
        .collect();
    let find = |values: &[(&'static str, f64)], key: &str| values.iter().find(|(name, _)| *name == key).map(|(_, value)| *value);
    if let (Some(requests), Some(reads)) = (find(&values, "Innodb_buffer_pool_read_requests"), find(&values, "Innodb_buffer_pool_reads")) {
        values.push(("bp_hit", requests - reads));
    }
    values
}

/// The rows (name, value) of the ClickHouse statement, by [`CLICKHOUSE_KEYS`].
pub(super) fn parse_clickhouse(rows: &TextRows) -> Vec<(&'static str, f64)> {
    rows.iter()
        .filter_map(|row| {
            let (name, value) = name_value(row)?;
            Some((*CLICKHOUSE_KEYS.iter().find(|key| **key == name)?, value))
        })
        .collect()
}

/// The numbers of an `INFO` text: the counters of [`REDIS_KEYS`], and `keys`, the keys of all databases (`db0:keys=3,expires=0`).
pub(super) fn parse_redis_info(info: &str) -> Vec<(&'static str, f64)> {
    let mut values = Vec::new();
    let mut keys = None::<f64>;
    for line in info.lines() {
        let Some((name, value)) = line.split_once(':') else { continue };
        if let Some(key) = REDIS_KEYS.iter().find(|key| **key == name) {
            if let Ok(number) = value.trim().parse::<f64>() {
                values.push((*key, number));
            }
        } else if name.strip_prefix("db").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())) {
            let count = value.split(',').find_map(|part| part.strip_prefix("keys=")).and_then(|count| count.trim().parse::<f64>().ok());
            keys = keys.map(|sum| sum + count.unwrap_or(0.0)).or(count);
        }
    }
    // A server with no database keys has no Keyspace lines: that is zero keys, not an unknown.
    values.push(("keys", keys.unwrap_or(0.0)));
    values
}

/// A finite number of a reply in canonical Extended JSON: plain, or `{"$numberInt" | "$numberLong" | "$numberDouble": "text"}`.
fn ejson_number(value: &serde_json::Value) -> Option<f64> {
    let number = match value {
        serde_json::Value::Number(number) => number.as_f64()?,
        serde_json::Value::Object(object) => object.iter().find(|(key, _)| matches!(key.as_str(), "$numberInt" | "$numberLong" | "$numberDouble"))?.1.as_str()?.parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

/// The counters of a `serverStatus` reply, by [`MONGO_FIELDS`]. A server that answers `ok: 0` (no `clusterMonitor` role, a shared
/// tier that has no `serverStatus`) is an error with its own words; a section it leaves out is a missing key, never an error.
pub(super) fn parse_mongo_server_status(reply: &serde_json::Value) -> Result<Vec<(&'static str, f64)>, ReadError> {
    match ejson_number(&reply["ok"]) {
        Some(ok) if ok != 0.0 => {}
        Some(_) => return Err(ReadError::from_server(reply["errmsg"].as_str().unwrap_or("the server refused serverStatus").to_owned())),
        None => return Err(ReadError::Malformed("serverStatus did not answer".into())),
    }
    Ok(MONGO_FIELDS
        .iter()
        .filter_map(|(key, path, factor)| {
            let node = path.iter().fold(reply, |node, step| &node[*step]);
            Some((*key, ejson_number(node)? * factor))
        })
        .collect())
}

// ---- reading -----------------------------------------------------------------------------------------------------------------

/// How many statements Top queries shows.
pub(super) const TOP_ROWS: usize = 10;
/// Top queries is read at most this often (seconds): the view is heavier than a counter read.
const TOP_EVERY: f64 = 5.0;

/// One row of Top queries (PostgreSQL's `pg_stat_statements`).
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct TopQuery {
    pub(in crate::app) query: String,
    pub(in crate::app) calls: f64,
    pub(in crate::app) total_ms: f64,
    pub(in crate::app) mean_ms: f64,
    pub(in crate::app) rows: f64,
}

/// What a reading says about Top queries.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) enum Top {
    /// The server has no such view (or says nothing of it): the card is hidden.
    Hidden,
    /// Not read this time: the card keeps what it had.
    Keep,
    Rows(Vec<TopQuery>),
}

/// One reading of a server.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Sample {
    pub(in crate::app) raw: Raw,
    pub(in crate::app) top: Top,
}

/// What a session has learned about its server, kept with the session (a new session learns it again).
#[derive(Debug, Default)]
pub(in crate::app) struct Probe {
    top: TopState,
    top_read_at: Option<f64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum TopState {
    #[default]
    Unknown,
    Absent,
    /// The extension is there; the server's version number picks the columns.
    Present(u32),
}

pub(in crate::app) type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

impl Family {
    /// Reads the server once: the counters and, on PostgreSQL with the extension, Top queries. `clock` stamps the reading.
    pub(in crate::app) fn sample(self, session: &mut dyn DashSession, probe: &mut Probe, clock: &Clock) -> Result<Sample, ReadError> {
        let (values, top) = match self {
            Self::Postgres => {
                let values = parse_postgres(&session.rows(POSTGRES_SQL)?)?;
                (values, self.read_top(session, probe, clock))
            }
            Self::Mysql => (parse_mysql(&session.rows(MYSQL_SQL)?), Top::Hidden),
            Self::Clickhouse => (parse_clickhouse(&session.rows(CLICKHOUSE_SQL)?), Top::Hidden),
            Self::Redis => (parse_redis_info(&session.redis_info()?), Top::Hidden),
            Self::Mongo => (parse_mongo_server_status(&session.server_status()?)?, Top::Hidden),
        };
        Ok(Sample { raw: Raw { at: clock(), values }, top })
    }

    /// Top queries of a PostgreSQL server. Whatever goes wrong here (no extension, not preloaded, no privilege) hides the card: it is
    /// an extra, never a reason for a failed reading.
    fn read_top(self, session: &mut dyn DashSession, probe: &mut Probe, clock: &Clock) -> Top {
        if probe.top == TopState::Unknown {
            probe.top = match session.rows(POSTGRES_TOP_PROBE) {
                Ok(rows) => {
                    let version = rows.first().and_then(|row| row.first()?.as_deref()?.trim().parse::<u32>().ok()).unwrap_or(0);
                    let present = rows.first().and_then(|row| row.get(1)?.as_deref()?.trim().parse::<u32>().ok()).unwrap_or(0) > 0;
                    if present { TopState::Present(version) } else { TopState::Absent }
                }
                Err(_) => TopState::Absent,
            };
        }
        let TopState::Present(version) = probe.top else { return Top::Hidden };
        let now = clock();
        if probe.top_read_at.is_some_and(|at| now - at < TOP_EVERY) {
            return Top::Keep;
        }
        match session.rows(&postgres_top_sql(version)) {
            Ok(rows) => {
                probe.top_read_at = Some(now);
                Top::Rows(parse_top(&rows))
            }
            Err(_) => {
                probe.top = TopState::Absent;
                Top::Hidden
            }
        }
    }
}

fn parse_top(rows: &TextRows) -> Vec<TopQuery> {
    rows.iter()
        .filter_map(|row| {
            Some(TopQuery {
                query: row.first()?.clone()?,
                calls: number(row.get(1)?.as_ref())?,
                total_ms: number(row.get(2)?.as_ref())?,
                mean_ms: number(row.get(3)?.as_ref())?,
                rows: number(row.get(4)?.as_ref())?,
            })
        })
        .take(TOP_ROWS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_rows(rows: &[&[&str]]) -> TextRows {
        rows.iter().map(|row| row.iter().map(|cell| Some((*cell).to_owned())).collect()).collect()
    }

    fn get(values: &[(&'static str, f64)], key: &str) -> Option<f64> {
        values.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
    }

    /// The presets that speak the catalog of their kind (Neon, Supabase, ElastiCache, ...) have the dashboard of the kind; the ones
    /// without a session list (Amazon Redshift, PlanetScale) have none.
    #[test]
    fn a_service_preset_has_the_dashboard_of_its_kind_unless_its_server_lacks_the_counters() {
        let saved = |kind, preset| SavedConnection {
            id: uuid::Uuid::nil(),
            name: String::new(),
            uri: String::new(),
            kind,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: engine_connect::preset::by_id(preset),
        };
        assert_eq!(Family::of(&saved(ConnectionKind::Postgres, "neon")), Some(Family::Postgres));
        assert_eq!(Family::of(&saved(ConnectionKind::Postgres, "supabase")), Some(Family::Postgres));
        assert_eq!(Family::of(&saved(ConnectionKind::Redis, "elasticache")), Some(Family::Redis));
        assert_eq!(Family::of(&saved(ConnectionKind::Redis, "memorydb")), Some(Family::Redis));
        assert_eq!(Family::of(&saved(ConnectionKind::Mysql, "singlestore")), Some(Family::Mysql));
        assert_eq!(Family::of(&saved(ConnectionKind::Postgres, "redshift")), None);
        assert_eq!(Family::of(&saved(ConnectionKind::Mysql, "planetscale")), None);
        for id in ["materialize", "questdb", "starrocks", "doris"] {
            let kind = engine_connect::preset::by_id(id).unwrap().kind;
            assert_eq!(Family::of(&saved(kind, id)), None, "{id} keeps none of the counters of its kind");
        }
        assert_eq!(Family::of(&saved(ConnectionKind::Mssql, "azuresql")), None, "SQL Server has no dashboard");
        assert_eq!(Family::of(&saved(ConnectionKind::Mongodb, "mongodb")), Some(Family::Mongo));
        assert_eq!(Family::of(&saved(ConnectionKind::Mongodb, "ferretdb")), None, "FerretDB is not MongoDB: it keeps few of the counters of serverStatus");
    }

    #[test]
    fn every_chart_reads_keys_its_engine_provides() {
        let provided: [(Family, Vec<&str>); 5] = [
            (Family::Postgres, POSTGRES_KEYS.to_vec()),
            (Family::Mysql, MYSQL_STATUS.iter().copied().chain(["bp_hit"]).collect()),
            (Family::Clickhouse, CLICKHOUSE_KEYS.to_vec()),
            (Family::Redis, REDIS_KEYS.iter().copied().chain(["keys"]).collect()),
            (Family::Mongo, MONGO_FIELDS.iter().map(|(key, _, _)| *key).collect()),
        ];
        for (family, keys) in provided {
            for chart in family.charts() {
                assert!(!chart.series.is_empty() && chart.series.len() <= 3, "{family:?} {}", chart.id);
                for series in chart.series {
                    let used: Vec<&str> = match series.expr {
                        Expr::Gauge(key) => vec![key],
                        Expr::Rate(keys) | Expr::Delta(keys) => keys.to_vec(),
                        Expr::Percent { part, total } => part.iter().chain(total).copied().collect(),
                    };
                    for key in used {
                        assert!(keys.contains(&key), "{family:?} chart {} reads {key}, which no reading provides", chart.id);
                    }
                }
            }
        }
    }

    #[test]
    fn postgres_statement_has_a_column_for_each_key_and_reads_no_one_else_s_text() {
        // The select list names the keys' columns in order.
        let list = POSTGRES_SQL.split(" FROM ").next().unwrap();
        assert_eq!(list.split(',').count(), POSTGRES_KEYS.len(), "{list}");
        assert!(POSTGRES_SQL.contains("pid <> pg_backend_pid()"), "the dashboard's own session is not counted");
        assert!(POSTGRES_SQL.starts_with("/* tablex dashboard */") && postgres_top_sql(150_000).contains("NOT LIKE '%tablex dashboard%'"));
    }

    #[test]
    fn a_postgres_row_becomes_its_keys() {
        let row: Vec<String> = (1..=15).map(|n| n.to_string()).collect();
        let rows = vec![row.into_iter().map(Some).collect::<Vec<_>>()];
        let values = parse_postgres(&rows).unwrap();
        assert_eq!(values.len(), 15);
        assert_eq!(get(&values, "sess_active"), Some(1.0));
        assert_eq!(get(&values, "locks_waiting"), Some(15.0));
        assert!(parse_postgres(&Vec::new()).is_err());
        // A NULL or a word is a missing key, not a zero.
        let mut odd = rows[0].clone();
        odd[3] = None;
        odd[4] = Some("n/a".into());
        let values = parse_postgres(&vec![odd]).unwrap();
        assert_eq!((get(&values, "longest_query"), get(&values, "xact_commit"), values.len()), (None, None, 13));
    }

    #[test]
    fn mysql_status_keeps_its_counters_and_derives_the_buffer_pool_hits() {
        let rows = text_rows(&[&["Threads_connected", "7"], &["Questions", "12345"], &["Innodb_buffer_pool_read_requests", "1000"], &["Innodb_buffer_pool_reads", "10"], &["Uptime", "5"]]);
        let values = parse_mysql(&rows);
        assert_eq!(get(&values, "Threads_connected"), Some(7.0));
        assert_eq!(get(&values, "bp_hit"), Some(990.0));
        assert_eq!(get(&values, "Uptime"), None, "only what the charts read");
        // Status names are case-insensitive on some servers.
        assert_eq!(get(&parse_mysql(&text_rows(&[&["questions", "3"]])), "Questions"), Some(3.0));
        assert_eq!(get(&parse_mysql(&text_rows(&[&["Questions", "3"]])), "bp_hit"), None, "no pool, no derived key");
    }

    #[test]
    fn clickhouse_metrics_and_events_are_told_apart_by_their_prefix() {
        let values = parse_clickhouse(&text_rows(&[&["m.Query", "2"], &["e.Query", "900"], &["e.SelectedRows", "1e3"], &["x.Other", "1"]]));
        assert_eq!((get(&values, "m.Query"), get(&values, "e.Query"), get(&values, "e.SelectedRows")), (Some(2.0), Some(900.0), Some(1000.0)));
        assert_eq!(values.len(), 3);
    }

    #[test]
    fn redis_info_gives_the_counters_and_the_keys_of_every_database() {
        let info = "# Clients\r\nconnected_clients:4\r\n\r\n# Memory\r\nused_memory:1048576\r\nused_memory_human:1.00M\r\n# Stats\r\ntotal_commands_processed:100\r\nkeyspace_hits:90\r\nkeyspace_misses:10\r\n# Keyspace\r\ndb0:keys=3,expires=0,avg_ttl=0\r\ndb5:keys=4,expires=1,avg_ttl=7\r\n";
        let values = parse_redis_info(info);
        assert_eq!(get(&values, "connected_clients"), Some(4.0));
        assert_eq!(get(&values, "used_memory"), Some(1_048_576.0));
        assert_eq!(get(&values, "keys"), Some(7.0));
        assert_eq!(get(&values, "used_memory_human"), None);
        assert_eq!(get(&parse_redis_info("# Keyspace\r\n"), "keys"), Some(0.0), "an empty server has no keys");
    }

    struct Script {
        statements: Vec<String>,
        answers: Vec<(&'static str, Result<TextRows, ReadError>)>,
    }

    impl DashSession for Script {
        fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
            self.statements.push(sql.to_owned());
            let at = self.answers.iter().position(|(needle, _)| sql.contains(needle)).unwrap_or_else(|| panic!("an unexpected statement: {sql}"));
            self.answers[at].1.clone()
        }

        fn redis_info(&mut self) -> Result<String, ReadError> {
            Ok(String::new())
        }

        fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
            Err(ReadError::Malformed("no MongoDB here".into()))
        }
    }

    /// A MongoDB server that answers `serverStatus` with `reply`.
    struct MongoScript(Result<serde_json::Value, ReadError>);

    impl DashSession for MongoScript {
        fn rows(&mut self, _: &str) -> Result<TextRows, ReadError> {
            Err(ReadError::Malformed("no SQL here".into()))
        }

        fn redis_info(&mut self) -> Result<String, ReadError> {
            Err(ReadError::Malformed("no Redis here".into()))
        }

        fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
            self.0.clone()
        }
    }

    /// A 7.0 replica-set member as the driver gives it: canonical Extended JSON (`$numberLong`, `$numberDouble`), every section the
    /// charts read, and sections they do not.
    fn status_7_0() -> serde_json::Value {
        let long = |n: i64| serde_json::json!({ "$numberLong": n.to_string() });
        serde_json::json!({
            "host": "rs-a:27017", "version": "7.0.14", "process": "mongod", "pid": long(1), "uptime": { "$numberDouble": "86400.0" },
            "asserts": { "regular": 0, "warning": 0, "msg": 0, "user": 12, "tripwire": 0, "rollovers": 0 },
            "connections": { "current": 41, "available": 51159, "totalCreated": 900, "active": 3 },
            "globalLock": { "totalTime": long(86_400_000_000), "currentQueue": { "total": 0, "readers": 0, "writers": 0 }, "activeClients": { "total": 12, "readers": 2, "writers": 1 } },
            "mem": { "bits": 64, "resident": 2048, "virtual": 5120, "supported": true },
            "metrics": { "document": { "deleted": long(10), "inserted": long(2000), "returned": long(500_000), "updated": long(300) }, "commands": { "find": { "total": long(7) } } },
            "network": { "bytesIn": long(5_000_000_000), "bytesOut": long(9_000_000_000), "numRequests": long(100) },
            "opcounters": { "insert": long(2000), "query": long(7000), "update": long(300), "delete": long(10), "getmore": long(50), "command": long(120_000) },
            "repl": { "setName": "rs", "ismaster": true },
            "wiredTiger": { "cache": { "bytes currently in the cache": long(1_500_000_000), "maximum bytes configured": long(3_221_225_472), "tracked dirty bytes in the cache": long(1) } },
            "ok": { "$numberDouble": "1.0" }
        })
    }

    /// A 4.4 standalone: no `wiredTiger` (an in-memory engine), no `metrics.document`, plain numbers.
    fn status_4_4() -> serde_json::Value {
        serde_json::json!({
            "version": "4.4.29", "uptime": 5000.0,
            "connections": { "current": 3, "available": 819_197 },
            "globalLock": { "activeClients": { "total": 0, "readers": 0, "writers": 0 } },
            "mem": { "resident": 120, "virtual": 1500 },
            "metrics": { "commands": {} },
            "network": { "bytesIn": 1000, "bytesOut": 2000 },
            "opcounters": { "insert": 1, "query": 2, "update": 3, "delete": 4, "getmore": 5, "command": 6 },
            "ok": 1.0
        })
    }

    #[test]
    fn a_mongodb_server_status_gives_its_counters_in_the_unit_of_their_chart() {
        let values = parse_mongo_server_status(&status_7_0()).unwrap();
        assert_eq!(values.len(), MONGO_FIELDS.len());
        assert_eq!((get(&values, "op_query"), get(&values, "op_command")), (Some(7000.0), Some(120_000.0)));
        assert_eq!((get(&values, "conn_current"), get(&values, "conn_available")), (Some(41.0), Some(51_159.0)));
        assert_eq!((get(&values, "net_in"), get(&values, "net_out")), (Some(5.0e9), Some(9.0e9)));
        assert_eq!(get(&values, "mem_resident"), Some(2048.0 * 1_048_576.0), "megabytes become bytes");
        assert_eq!((get(&values, "wt_cache_used"), get(&values, "wt_cache_max")), (Some(1.5e9), Some(3_221_225_472.0)));
        assert_eq!((get(&values, "clients_readers"), get(&values, "clients_writers")), (Some(2.0), Some(1.0)));
        assert_eq!((get(&values, "doc_returned"), get(&values, "doc_deleted")), (Some(500_000.0), Some(10.0)));
    }

    #[test]
    fn a_server_without_a_section_leaves_its_keys_out_and_is_not_an_error() {
        let values = parse_mongo_server_status(&status_4_4()).unwrap();
        for missing in ["wt_cache_used", "wt_cache_max", "doc_returned", "doc_inserted", "doc_updated", "doc_deleted"] {
            assert_eq!(get(&values, missing), None, "{missing}");
        }
        assert_eq!((get(&values, "op_getmore"), get(&values, "net_out"), get(&values, "mem_resident")), (Some(5.0), Some(2000.0), Some(120.0 * 1_048_576.0)));
        assert_eq!(values.len(), 13);
        // A word, a NaN and a missing document are not numbers.
        let odd = serde_json::json!({ "ok": 1, "opcounters": { "insert": "many", "query": { "$numberDouble": "NaN" } }, "mem": 7 });
        assert_eq!(parse_mongo_server_status(&odd).unwrap(), []);
    }

    #[test]
    fn a_server_that_refuses_server_status_is_one_error_in_its_own_words() {
        let denied = serde_json::json!({ "ok": { "$numberDouble": "0.0" }, "errmsg": "not authorized on admin to execute command { serverStatus: 1 }", "code": 13, "codeName": "Unauthorized" });
        let error = parse_mongo_server_status(&denied).unwrap_err();
        assert_eq!(error.to_string(), "not authorized on admin to execute command { serverStatus: 1 }");
        assert!(parse_mongo_server_status(&serde_json::json!({ "ok": 0 })).is_err());
        assert!(parse_mongo_server_status(&serde_json::Value::Null).is_err(), "not a reply at all");
        let mut session = MongoScript(Ok(denied));
        assert!(Family::Mongo.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0])).is_err());
    }

    #[test]
    fn mongodb_counters_become_per_second_rates_and_a_reset_is_a_gap() {
        use super::super::series::eval_chart;
        let mut session = MongoScript(Ok(status_7_0()));
        let mut probe = Probe::default();
        let clock = clock_at(vec![100.0, 110.0, 120.0]);
        let first = Family::Mongo.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!((first.raw.at, &first.top), (100.0, &Top::Hidden));
        // Ten seconds later: 100 queries, 20 inserts, 5 updates, nothing deleted, 10 000 bytes in.
        let mut next = status_7_0();
        for (section, key, grown) in [("opcounters", "query", 7100), ("opcounters", "insert", 2020), ("opcounters", "update", 305), ("opcounters", "delete", 10), ("network", "bytesIn", 5_000_010_000i64)] {
            next[section][key] = serde_json::json!({ "$numberLong": grown.to_string() });
        }
        session.0 = Ok(next);
        let second = Family::Mongo.sample(&mut session, &mut probe, &clock).unwrap();
        let chart = |id: &str| MONGO_CHARTS.iter().find(|chart| chart.id == id).unwrap();
        assert_eq!(eval_chart(chart("ops_read"), &second.raw, Some(&first.raw)), [Some(10.0), Some(0.0)]);
        assert_eq!(eval_chart(chart("ops_write"), &second.raw, Some(&first.raw)), [Some(2.0), Some(0.5), Some(0.0)]);
        assert_eq!(eval_chart(chart("traffic"), &second.raw, Some(&first.raw)), [Some(1000.0), Some(0.0)]);
        assert_eq!(eval_chart(chart("connections"), &second.raw, None), [Some(41.0), Some(51_159.0)], "gauges need no second reading");
        // The server restarted: its counters start again from a small number, which is a gap, not a negative rate.
        session.0 = Ok(status_4_4());
        let restarted = Family::Mongo.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!(eval_chart(chart("ops_read"), &restarted.raw, Some(&second.raw)), [None, None]);
        assert_eq!(eval_chart(chart("docs_read"), &restarted.raw, Some(&second.raw)), [None], "a missing section is no data");
    }

    fn pg_row() -> TextRows {
        vec![(1..=15).map(|n| Some(n.to_string())).collect()]
    }

    fn top_row() -> TextRows {
        text_rows(&[&["SELECT 1", "10", "250.5", "25.05", "10"]])
    }

    fn clock_at(times: Vec<f64>) -> Clock {
        let next = std::sync::Mutex::new(times.into_iter());
        Arc::new(move || next.lock().unwrap().next().unwrap_or(f64::MAX))
    }

    #[test]
    fn top_queries_are_probed_once_read_at_most_every_few_seconds_and_hidden_when_absent() {
        let mut session = Script {
            statements: Vec::new(),
            answers: vec![("/* tablex dashboard */ SELECT a.active", Ok(pg_row())), ("server_version_num", Ok(text_rows(&[&["150004", "1"]]))), ("FROM pg_stat_statements", Ok(top_row()))],
        };
        let mut probe = Probe::default();
        // Each sample asks the clock twice: for the top gate, then for its stamp (a gate that finds the extension absent asks once).
        let clock = clock_at(vec![100.0, 100.0, 101.0, 101.0, 106.0, 106.0]);
        let first = Family::Postgres.sample(&mut session, &mut probe, &clock).unwrap();
        assert!(matches!(&first.top, Top::Rows(rows) if rows.len() == 1 && rows[0].calls == 10.0 && rows[0].mean_ms == 25.05), "{first:?}");
        assert_eq!(first.raw.at, 100.0);
        let second = Family::Postgres.sample(&mut session, &mut probe, &clock).unwrap();
        assert_eq!(second.top, Top::Keep, "read again only after a few seconds");
        let third = Family::Postgres.sample(&mut session, &mut probe, &clock).unwrap();
        assert!(matches!(third.top, Top::Rows(_)));
        let probes = session.statements.iter().filter(|sql| sql.contains("server_version_num")).count();
        assert_eq!(probes, 1, "the extension is probed once per session");
        assert!(session.statements.iter().any(|sql| sql.contains("total_exec_time")), "PostgreSQL 15 names its columns total_exec_time");

        // No extension: hidden, and nothing else is asked.
        let mut session = Script { statements: Vec::new(), answers: vec![("/* tablex dashboard */ SELECT a.active", Ok(pg_row())), ("server_version_num", Ok(text_rows(&[&["120000", "0"]])))] };
        let sample = Family::Postgres.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0, 1.0, 1.0])).unwrap();
        assert_eq!(sample.top, Top::Hidden);
        // A view that errors (not preloaded) hides the card instead of failing the reading, and PostgreSQL 12 names its columns total_time.
        let mut session = Script {
            statements: Vec::new(),
            answers: vec![
                ("/* tablex dashboard */ SELECT a.active", Ok(pg_row())),
                ("server_version_num", Ok(text_rows(&[&["120000", "1"]]))),
                ("FROM pg_stat_statements", Err(ReadError::from_server("pg_stat_statements must be loaded via shared_preload_libraries".into()))),
            ],
        };
        let sample = Family::Postgres.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0, 1.0, 1.0])).unwrap();
        assert_eq!(sample.top, Top::Hidden);
        assert!(session.statements.last().unwrap().contains("total_time") && !session.statements.last().unwrap().contains("exec_time"));
    }

    #[test]
    fn a_failed_statement_fails_the_reading() {
        let mut session = Script { statements: Vec::new(), answers: vec![("SHOW GLOBAL STATUS", Err(ReadError::from_server("denied".into())))] };
        assert!(Family::Mysql.sample(&mut session, &mut Probe::default(), &clock_at(vec![1.0])).is_err());
    }
}
