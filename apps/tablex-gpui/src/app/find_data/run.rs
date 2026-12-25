//! Running a search: the tables of a schema read on sessions of their own, off the UI thread.
//!
//! **Dedicated sessions.** Each lane of the search has a session opened from the connection's profile exactly as the structure apply
//! and Schema Compare open theirs (`secondary_session_spec`), never a SQL tab's: a search must not join a transaction of the user's,
//! queue behind what they run, or leave a statement on their session. A lane is a thread with a session; at most two run at a time (one
//! on a Production connection), each taking the next table of the list and sending one SELECT built by `sql::plan`. A lane that cannot
//! open its session leaves the tables to the other; the search fails only when no lane could open one.
//!
//! **Read only, and time-limited, twice.** The session is set read-only where the server has it (PostgreSQL, MySQL, MariaDB) and the
//! server stops a statement of its own after the per-table timeout (`statement_timeout`, `max_execution_time`, `max_statement_time`,
//! ClickHouse's `SETTINGS max_execution_time`). A watchdog per lane (one thread, armed per statement) cancels the statement through the
//! driver when it outlives the timeout anyway (SQL Server, SQLite, DuckDB have no server-side limit; a hung server).
//!
//! **Columns in one read.** Where the catalog can say it in one query (PostgreSQL, MySQL, MariaDB, ClickHouse) the columns of every table
//! are read once, with the same time limit, instead of a `describe` per table; the other engines describe table by table.
//!
//! **Cancelling.** Each lane has an `ApplyControl` (the structure apply's cancel mechanism): Cancel sets its flag, so no further table
//! starts, and calls the registered driver cancel of the statement in flight. Every session is disconnected when its lane ends.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use engine_driver_api::sql::TableColumn;

use super::super::accounts::{CancelOperation, DriverCatalog};
use super::super::data_transfer::Namespace;
use super::super::schema_compare::read::{describe_one, list_objects, supports_schemas};
use super::super::structure_edit::apply::{ApplyControl, SessionSpec};
use super::sql::{self, Hit, Matcher, SearchOptions};
use crate::connections::ConnectionKind;
use crate::sql_account::catalog::{ReadError, TextRows};

/// The longest one table is searched.
pub(in crate::app) const TABLE_TIMEOUT: Duration = Duration::from_secs(sql::TIMEOUT_SECS);
/// Sessions a search uses at most at once.
pub(in crate::app) const LANES: usize = 2;

#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) enum SearchFail {
    Cancelled,
    TimedOut,
    Failed(String),
}

/// The columns of every table of a namespace, by table name.
pub(in crate::app) type SchemaColumns = HashMap<String, Vec<TableColumn>>;

/// What a search asks of a session.
pub(in crate::app) trait FindSession: Send {
    /// The tables (not the views) of the namespace.
    fn tables(&mut self) -> Result<Vec<String>, String>;
    /// The columns of a table; `None`: it is gone since it was listed.
    fn columns(&mut self, table: &str) -> Result<Option<Vec<TableColumn>>, String>;
    /// The columns of every table in one read, for the servers whose catalog can say it; `Ok(None)`: describe table by table.
    fn all_columns(&mut self, _control: &ApplyControl, _timeout: Duration) -> Result<Option<SchemaColumns>, SearchFail> {
        Ok(None)
    }
    /// The server's regular expressions have no `\b` (MySQL 5.7).
    fn legacy_regex(&self) -> bool {
        false
    }
    /// Whether this Spanner session is in the PostgreSQL dialect, as its connect reply said; `None`: not a Spanner session.
    fn spanner_postgres(&self) -> Option<bool> {
        None
    }
    /// Runs the SELECT on `table`, answering its rows as text. Cancelled by `control`, or by itself after `timeout`.
    fn search(&mut self, table: &str, sql: &str, control: &ApplyControl, timeout: Duration) -> Result<Vec<Vec<Option<String>>>, SearchFail>;
}

#[cfg(test)]
pub(in crate::app) type InjectedFind = dyn Fn(&Namespace) -> Result<Box<dyn FindSession>, String> + Send + Sync;

/// How to open one session.
pub(in crate::app) enum FindSource {
    Driver(Box<SessionSpec>),
    #[cfg(test)]
    Injected(Arc<InjectedFind>),
}

impl FindSource {
    fn open(self, namespace: &Namespace, kind: ConnectionKind) -> Result<Box<dyn FindSession>, String> {
        self.open_limited(namespace, kind, sql::TIMEOUT_SECS)
    }

    /// [`Self::open`] with the server's own limit set to `secs` seconds a statement (Column Profile reads whole tables).
    pub(in crate::app) fn open_limited(self, namespace: &Namespace, kind: ConnectionKind, secs: u64) -> Result<Box<dyn FindSession>, String> {
        match self {
            Self::Driver(spec) => Ok(Box::new(DriverFinder::open(*spec, namespace.clone(), kind, secs)?)),
            #[cfg(test)]
            Self::Injected(make) => make(namespace),
        }
    }
}

/// The tables of a namespace, on a session opened for the read and let go of after it. Blocking.
pub(in crate::app) fn list_tables(source: FindSource, namespace: &Namespace, kind: ConnectionKind) -> Result<Vec<String>, String> {
    let mut tables = source.open(namespace, kind)?.tables()?;
    tables.sort_by_cached_key(|name| name.to_lowercase());
    Ok(tables)
}

// ---- the watchdog ----------------------------------------------------------------------------------------

struct Watch {
    armed: Option<(Instant, CancelOperation)>,
    fired: bool,
    stop: bool,
}

/// One thread per lane that cancels the statement in flight when its deadline passes. Armed before a statement, disarmed after it.
struct Watchdog(Arc<(Mutex<Watch>, Condvar)>);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Watchdog {
    fn new() -> Self {
        let shared = Arc::new((Mutex::new(Watch { armed: None, fired: false, stop: false }), Condvar::new()));
        let thread = Arc::clone(&shared);
        std::thread::spawn(move || {
            let (mutex, condvar) = &*thread;
            let mut watch = lock(mutex);
            loop {
                if watch.stop {
                    return;
                }
                match watch.armed.as_ref().map(|(deadline, _)| *deadline) {
                    None => watch = condvar.wait(watch).unwrap_or_else(|poisoned| poisoned.into_inner()),
                    Some(deadline) => {
                        let now = Instant::now();
                        if now >= deadline {
                            if let Some((_, cancel)) = watch.armed.take() {
                                watch.fired = true;
                                drop(watch);
                                cancel();
                                watch = lock(mutex);
                            }
                        } else {
                            watch = condvar.wait_timeout(watch, deadline - now).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
                        }
                    }
                }
            }
        });
        Self(shared)
    }

    fn arm(&self, after: Duration, cancel: CancelOperation) {
        let mut watch = lock(&self.0 .0);
        watch.armed = Some((Instant::now() + after, cancel));
        watch.fired = false;
        self.0 .1.notify_all();
    }

    /// Stands down; `true` when it had cancelled the statement.
    fn disarm(&self) -> bool {
        let mut watch = lock(&self.0 .0);
        watch.armed = None;
        watch.fired
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        lock(&self.0 .0).stop = true;
        self.0 .1.notify_all();
    }
}

// ---- the statements of a session -------------------------------------------------------------------------

/// What a session runs statements on (the driver's, or a test's).
pub(in crate::app) trait SqlRows {
    /// Runs one read and answers its rows as text; `started` is handed the function that cancels it before it is sent, and may refuse.
    fn rows_with(&mut self, sql: &str, started: Option<&dyn Fn(CancelOperation) -> Result<(), ReadError>>) -> Result<TextRows, ReadError>;
    /// Runs one statement and drops what it answers.
    fn run_statement(&mut self, sql: &str) -> Result<(), ReadError>;
}

impl SqlRows for DriverCatalog {
    fn rows_with(&mut self, sql: &str, started: Option<&dyn Fn(CancelOperation) -> Result<(), ReadError>>) -> Result<TextRows, ReadError> {
        DriverCatalog::rows_with(self, sql, started)
    }

    fn run_statement(&mut self, sql: &str) -> Result<(), ReadError> {
        self.run(sql)
    }
}

/// What a session is set up with: `(statement, required)`. A statement that is not required is tried and given up on (a server without
/// it); one that is required fails the open.
fn setup_statements(kind: ConnectionKind, secs: u64) -> Vec<(String, bool)> {
    match kind {
        // The literals are written for `standard_conforming_strings = on`.
        ConnectionKind::Postgres => vec![
            ("SET standard_conforming_strings = on".to_owned(), true),
            (format!("SET statement_timeout = '{secs}s'"), false),
            ("SET default_transaction_read_only = on".to_owned(), false),
        ],
        ConnectionKind::Mysql => vec![(format!("SET SESSION max_execution_time = {}", secs * 1000), false), ("SET SESSION TRANSACTION READ ONLY".to_owned(), false)],
        ConnectionKind::Mariadb => vec![(format!("SET SESSION max_statement_time = {secs}"), false), ("SET SESSION TRANSACTION READ ONLY".to_owned(), false)],
        _ => Vec::new(),
    }
}

/// The server stops a statement of its own after the timeout.
fn has_server_limit(kind: ConnectionKind) -> bool {
    matches!(kind, ConnectionKind::Postgres | ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse)
}

/// MySQL before 8 has no `\b` in its regular expressions.
fn is_legacy_regex(kind: ConnectionKind, version: &str) -> bool {
    kind == ConnectionKind::Mysql && version.split(|c: char| !c.is_ascii_digit()).next().and_then(|major| major.parse::<u32>().ok()).is_some_and(|major| major < 8)
}

/// A session's statements, with the setup done and the watchdog that bounds each one.
struct Runner<Q: SqlRows> {
    rows: Q,
    watchdog: Watchdog,
    kind: ConnectionKind,
    legacy_regex: bool,
}

impl<Q: SqlRows> Runner<Q> {
    /// Sets the session up for `kind`: the literals read as written, read only, time-limited.
    #[cfg(test)]
    fn prepare(rows: Q, kind: ConnectionKind) -> Result<Self, String> {
        Self::prepare_limited(rows, kind, sql::TIMEOUT_SECS)
    }

    fn prepare_limited(mut rows: Q, kind: ConnectionKind, secs: u64) -> Result<Self, String> {
        let first = |rows: &mut Q, sql: &str| -> Result<String, String> {
            let answer = rows.rows_with(sql, None).map_err(|error| error.to_string())?;
            Ok(answer.into_iter().next().and_then(|row| row.into_iter().next()).flatten().unwrap_or_default())
        };
        let mut legacy_regex = false;
        if matches!(kind, ConnectionKind::Mysql | ConnectionKind::Mariadb) {
            // A session with NO_BACKSLASH_ESCAPES or ANSI_QUOTES would read the literals differently.
            let mode = first(&mut rows, "SELECT @@sql_mode")?;
            let kept: Vec<&str> = mode.split(',').filter(|part| !part.is_empty() && !matches!(*part, "NO_BACKSLASH_ESCAPES" | "ANSI_QUOTES")).collect();
            if kept.len() != mode.split(',').filter(|part| !part.is_empty()).count() {
                rows.run_statement(&format!("SET SESSION sql_mode = '{}'", kept.join(","))).map_err(|error| error.to_string())?;
            }
            legacy_regex = is_legacy_regex(kind, &first(&mut rows, "SELECT VERSION()")?);
        }
        for (statement, required) in setup_statements(kind, secs) {
            if let Err(error) = rows.run_statement(&statement) {
                if required {
                    return Err(error.to_string());
                }
            }
        }
        Ok(Self { rows, watchdog: Watchdog::new(), kind, legacy_regex })
    }

    /// Runs one read, cancelled by `control` and bounded by `timeout`.
    fn query(&mut self, sql: &str, control: &ApplyControl, timeout: Duration) -> Result<TextRows, SearchFail> {
        // The server's own limit goes first: the watchdog waits a little longer for it.
        let after = if has_server_limit(self.kind) { timeout + Duration::from_secs(1) } else { timeout };
        let watchdog = &self.watchdog;
        let started = |cancel: CancelOperation| -> Result<(), ReadError> {
            control.register(Arc::clone(&cancel)).map_err(|_| ReadError::Failed("cancelled".to_owned()))?;
            watchdog.arm(after, cancel);
            Ok(())
        };
        let result = self.rows.rows_with(sql, Some(&started));
        let fired = self.watchdog.disarm();
        control.clear_running();
        result.map_err(|error| {
            let message = error.to_string();
            if fired || sql::is_timeout_message(&message) {
                SearchFail::TimedOut
            } else if control.is_cancelled() {
                SearchFail::Cancelled
            } else {
                SearchFail::Failed(message)
            }
        })
    }
}

// ---- the driver ------------------------------------------------------------------------------------------

pub(in crate::app) struct DriverFinder {
    runner: Runner<DriverCatalog>,
    namespace: Namespace,
    supports_schemas: bool,
}

impl DriverFinder {
    fn open(spec: SessionSpec, namespace: Namespace, kind: ConnectionKind, secs: u64) -> Result<Self, String> {
        // Where the engine has databases besides schemas, the statements go to the namespace's database.
        let in_database = crate::sql_ddl::dialect_for(kind).is_some_and(|dialect| !dialect.schema_is_database()).then(|| namespace.database.clone()).filter(|database| !database.is_empty());
        let catalog = DriverCatalog::open_in(spec, in_database).map_err(|error| error.to_string())?;
        Self::from_catalog_limited(catalog, namespace, kind, secs)
    }

    /// A finder over a session that is open already (set up the same way).
    #[cfg(test)]
    pub(in crate::app) fn from_catalog(catalog: DriverCatalog, namespace: Namespace, kind: ConnectionKind) -> Result<Self, String> {
        Self::from_catalog_limited(catalog, namespace, kind, sql::TIMEOUT_SECS)
    }

    /// [`Self::from_catalog`] with the server's own limit set to `secs` seconds a statement.
    pub(in crate::app) fn from_catalog_limited(mut catalog: DriverCatalog, namespace: Namespace, kind: ConnectionKind, secs: u64) -> Result<Self, String> {
        let supports_schemas = supports_schemas(catalog.driver_session(), kind);
        Ok(Self { runner: Runner::prepare_limited(catalog, kind, secs)?, namespace, supports_schemas })
    }
}

impl FindSession for DriverFinder {
    fn tables(&mut self) -> Result<Vec<String>, String> {
        let listed = list_objects(self.runner.rows.driver_session(), &self.namespace, self.supports_schemas)?;
        Ok(listed.into_iter().filter(|(_, view)| !view).map(|(name, _)| name).collect())
    }

    fn columns(&mut self, table: &str) -> Result<Option<Vec<TableColumn>>, String> {
        Ok(describe_one(self.runner.rows.driver_session(), &self.namespace, self.supports_schemas, table)?.map(|properties| properties.columns))
    }

    fn all_columns(&mut self, control: &ApplyControl, timeout: Duration) -> Result<Option<SchemaColumns>, SearchFail> {
        let Some(query) = sql::columns_query(self.runner.kind, &self.namespace.database, &self.namespace.schema) else { return Ok(None) };
        let rows = self.runner.query(&query, control, timeout)?;
        Ok(Some(sql::parse_columns(&rows)))
    }

    fn legacy_regex(&self) -> bool {
        self.runner.legacy_regex
    }

    fn spanner_postgres(&self) -> Option<bool> {
        (self.runner.kind == ConnectionKind::Spanner).then(|| self.runner.rows.quotes_with_double_quotes())
    }

    fn search(&mut self, _table: &str, sql: &str, control: &ApplyControl, timeout: Duration) -> Result<Vec<Vec<Option<String>>>, SearchFail> {
        self.runner.query(sql, control, timeout)
    }
}

// ---- the search -------------------------------------------------------------------------------------------

/// One table searched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct TableDone {
    pub(in crate::app) table: String,
    /// The SELECT that was sent; `None` when there was none (nothing to search in the table, or it failed before).
    pub(in crate::app) sql: Option<String>,
    /// The primary key (name and declared type).
    pub(in crate::app) key: Vec<(String, String)>,
    pub(in crate::app) hits: Vec<Hit>,
    pub(in crate::app) error: Option<String>,
    /// The table has more rows than were read.
    pub(in crate::app) limited: bool,
}

/// What a running search tells the tab.
#[derive(Debug)]
pub(in crate::app) enum Event {
    Table(TableDone),
    /// No session could be opened: the search could not run.
    Fatal(String),
    /// Every lane is done (it ran out of tables, was cancelled or stopped).
    Finished,
}

/// What a search needs.
pub(in crate::app) struct Job {
    pub(in crate::app) namespace: Namespace,
    pub(in crate::app) kind: ConnectionKind,
    pub(in crate::app) qualifier: Option<String>,
    pub(in crate::app) tables: Vec<String>,
    pub(in crate::app) options: SearchOptions,
    /// A session and its cancel for each lane.
    pub(in crate::app) lanes: Vec<(FindSource, Arc<ApplyControl>)>,
    pub(in crate::app) timeout: Duration,
}

fn search_table(session: &mut dyn FindSession, job: &Job, options: &SearchOptions, columns: Option<&SchemaColumns>, matcher: &Matcher, control: &ApplyControl, table: &str) -> Result<Option<TableDone>, SearchFail> {
    let mut done = TableDone { table: table.to_owned(), sql: None, key: Vec::new(), hits: Vec::new(), error: None, limited: false };
    let fail = |mut done: TableDone, message: String| {
        done.error = Some(message);
        Ok(Some(done))
    };
    let columns = match columns.and_then(|columns| columns.get(table)) {
        Some(columns) => columns.clone(),
        None => match session.columns(table) {
            Ok(Some(columns)) => columns,
            // Dropped since it was listed: nothing to search.
            Ok(None) => return Ok(None),
            Err(message) => return fail(done, message),
        },
    };
    let plan = match sql::plan(job.kind, job.qualifier.as_deref(), table, &columns, options) {
        Ok(Some(plan)) => plan,
        Ok(None) => return Ok(Some(done)),
        Err(message) => return fail(done, message),
    };
    done.sql = Some(plan.sql.clone());
    done.key = plan.key.clone();
    match session.search(table, &plan.sql, control, job.timeout) {
        Ok(rows) => {
            done.limited = rows.len() >= sql::ROW_LIMIT;
            done.hits = rows.iter().map(|row| sql::hit(&plan, matcher, row)).collect();
            Ok(Some(done))
        }
        Err(SearchFail::Cancelled) => Err(SearchFail::Cancelled),
        Err(SearchFail::TimedOut) => fail(done, format!("Timed out after {} s.", job.timeout.as_secs())),
        Err(SearchFail::Failed(message)) => fail(done, message),
    }
}

/// Runs `job`, blocking until every lane is done: call it off the UI thread. `send` hears each table as it is done.
pub(in crate::app) fn run(job: Job, send: &(dyn Fn(Event) + Sync)) {
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let opened = AtomicUsize::new(0);
    let first_failure: Mutex<Option<String>> = Mutex::new(None);
    // The columns of the schema, read once by the first lane that gets to it (`None` inside: describe table by table).
    let schema_columns: Mutex<Option<Option<Arc<SchemaColumns>>>> = Mutex::new(None);
    let matcher = Matcher::new(&job.options);
    let mut lanes = Vec::new();
    let mut shared = job;
    std::mem::swap(&mut lanes, &mut shared.lanes);
    let job = &shared;
    std::thread::scope(|scope| {
        for (source, control) in lanes {
            let (next, stop, opened, first_failure, schema_columns, matcher) = (&next, &stop, &opened, &first_failure, &schema_columns, &matcher);
            scope.spawn(move || {
                let check = || stop.load(Ordering::Acquire) || control.is_cancelled();
                if check() {
                    return;
                }
                let mut session = match source.open(&job.namespace, job.kind) {
                    Ok(session) => session,
                    Err(message) => {
                        // The other lane takes this one's tables.
                        lock(first_failure).get_or_insert(message);
                        return;
                    }
                };
                opened.fetch_add(1, Ordering::AcqRel);
                let columns = {
                    let mut known = lock(schema_columns);
                    if known.is_none() {
                        *known = Some(match session.all_columns(&control, job.timeout) {
                            Ok(Some(columns)) => Some(Arc::new(columns)),
                            Err(SearchFail::Cancelled) => {
                                stop.store(true, Ordering::Release);
                                None
                            }
                            // Not in one read (or it did not work): table by table.
                            _ => None,
                        });
                    }
                    known.clone().flatten()
                };
                // The dialect the searching session reported, not the one known when the search was asked for.
                let spanner_postgres = session.spanner_postgres().unwrap_or(job.options.spanner_postgres);
                let options = SearchOptions { legacy_regex: session.legacy_regex(), spanner_postgres, ..job.options.clone() };
                while !check() {
                    let at = next.fetch_add(1, Ordering::AcqRel);
                    let Some(table) = job.tables.get(at) else { break };
                    match search_table(&mut *session, job, &options, columns.as_deref(), matcher, &control, table) {
                        Ok(done) => send(Event::Table(done.unwrap_or_else(|| TableDone { table: table.clone(), sql: None, key: Vec::new(), hits: Vec::new(), error: None, limited: false }))),
                        Err(_) => break,
                    }
                }
                // The session is let go of here (a driver session disconnects when dropped).
            });
        }
    });
    if opened.load(Ordering::Acquire) == 0 && !stop.load(Ordering::Acquire) {
        if let Some(message) = lock(&first_failure).take() {
            send(Event::Fatal(message));
        }
    }
    send(Event::Finished);
}

#[cfg(test)]
mod tests {
    use super::*;

    type Answer = Box<dyn FnMut(&str, Option<&dyn Fn(CancelOperation) -> Result<(), ReadError>>) -> Result<TextRows, ReadError> + Send>;

    /// A session's statements that are recorded, and answered by a script.
    struct Fake {
        log: Arc<Mutex<Vec<String>>>,
        answer: Answer,
        refuse: Vec<&'static str>,
    }

    impl SqlRows for Fake {
        fn rows_with(&mut self, sql: &str, started: Option<&dyn Fn(CancelOperation) -> Result<(), ReadError>>) -> Result<TextRows, ReadError> {
            let answer = (self.answer)(sql, started);
            // A statement that a refused `started` never sent is not logged.
            if answer.as_ref().err() != Some(&ReadError::Failed("cancelled".to_owned())) {
                self.log.lock().unwrap().push(sql.to_owned());
            }
            answer
        }

        fn run_statement(&mut self, sql: &str) -> Result<(), ReadError> {
            self.log.lock().unwrap().push(sql.to_owned());
            if self.refuse.iter().any(|prefix| sql.starts_with(prefix)) {
                return Err(ReadError::Failed(format!("unknown system variable in `{sql}`")));
            }
            Ok(())
        }
    }

    fn fake(refuse: Vec<&'static str>, answer: impl FnMut(&str, Option<&dyn Fn(CancelOperation) -> Result<(), ReadError>>) -> Result<TextRows, ReadError> + Send + 'static) -> (Fake, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        (Fake { log: Arc::clone(&log), answer: Box::new(answer), refuse }, log)
    }

    fn text(value: &str) -> TextRows {
        vec![vec![Some(value.to_owned())]]
    }

    #[test]
    fn a_mysql_session_loses_the_modes_that_change_how_a_literal_reads_and_learns_if_it_has_word_boundaries() {
        let (rows, log) = fake(Vec::new(), |sql, _| Ok(if sql.contains("sql_mode") { text("ANSI_QUOTES,NO_BACKSLASH_ESCAPES,STRICT_TRANS_TABLES") } else { text("5.7.44") }));
        let runner = Runner::prepare(rows, ConnectionKind::Mysql).unwrap();
        assert!(runner.legacy_regex, "5.7 has no \\b");
        let log = log.lock().unwrap().clone();
        assert_eq!(
            log,
            [
                "SELECT @@sql_mode",
                "SET SESSION sql_mode = 'STRICT_TRANS_TABLES'",
                "SELECT VERSION()",
                "SET SESSION max_execution_time = 5000",
                "SET SESSION TRANSACTION READ ONLY"
            ]
        );
        // Modes that do not matter are left as they are (no SET), 8 has word boundaries, MariaDB has its own limit.
        let (rows, log) = fake(Vec::new(), |sql, _| Ok(if sql.contains("sql_mode") { text("STRICT_TRANS_TABLES") } else { text("10.11.6-MariaDB") }));
        let runner = Runner::prepare(rows, ConnectionKind::Mariadb).unwrap();
        assert!(!runner.legacy_regex);
        assert!(!log.lock().unwrap().iter().any(|sql| sql.starts_with("SET SESSION sql_mode")));
        assert!(log.lock().unwrap().contains(&"SET SESSION max_statement_time = 5".to_owned()));
        assert!(!is_legacy_regex(ConnectionKind::Mysql, "8.0.36") && is_legacy_regex(ConnectionKind::Mysql, "5.7.44-log") && !is_legacy_regex(ConnectionKind::Mariadb, "5.5.5-10.6"));
    }

    #[test]
    fn a_postgres_session_reads_literals_as_written_is_read_only_and_time_limited_and_a_missing_optional_setting_is_given_up_on() {
        let (rows, log) = fake(vec!["SET default_transaction_read_only"], |_, _| Ok(Vec::new()));
        Runner::prepare(rows, ConnectionKind::Postgres).unwrap();
        assert_eq!(log.lock().unwrap().clone(), ["SET standard_conforming_strings = on", "SET statement_timeout = '5s'", "SET default_transaction_read_only = on"]);
        // The setting the literals depend on is not optional.
        let (rows, _) = fake(vec!["SET standard_conforming_strings"], |_, _| Ok(Vec::new()));
        assert!(Runner::prepare(rows, ConnectionKind::Postgres).err().is_some_and(|error| error.contains("standard_conforming_strings")));
        // SQLite, SQL Server, DuckDB and ClickHouse (it limits the query itself) have nothing to set.
        for kind in [ConnectionKind::Sqlite, ConnectionKind::Mssql, ConnectionKind::Duckdb, ConnectionKind::Clickhouse] {
            let (rows, log) = fake(Vec::new(), |_, _| Ok(Vec::new()));
            Runner::prepare(rows, kind).unwrap();
            assert!(log.lock().unwrap().is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn a_statement_that_outlives_the_timeout_is_cancelled_by_the_watchdog_and_reported_as_a_timeout() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&cancelled);
        let (rows, log) = fake(Vec::new(), move |_, started| {
            let flag = Arc::clone(&seen);
            let cancel: CancelOperation = {
                let flag = Arc::clone(&flag);
                Arc::new(move || flag.store(true, Ordering::SeqCst))
            };
            started.expect("a search registers its cancel")(cancel)?;
            // The "server": runs until it is cancelled.
            let begun = Instant::now();
            while !flag.load(Ordering::SeqCst) && begun.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(ReadError::Failed("canceling statement".to_owned()))
        });
        let mut runner = Runner::prepare(rows, ConnectionKind::Sqlite).unwrap();
        let control = ApplyControl::default();
        let begun = Instant::now();
        assert_eq!(runner.query("SELECT 1", &control, Duration::from_millis(60)), Err(SearchFail::TimedOut));
        assert!(begun.elapsed() < Duration::from_secs(3), "the watchdog cut it short");
        assert!(cancelled.load(Ordering::SeqCst));
        assert_eq!(log.lock().unwrap().clone(), ["SELECT 1"]);
    }

    #[test]
    fn a_statement_that_finishes_in_time_is_left_alone_and_the_same_watchdog_serves_the_next_one() {
        let cancels = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&cancels);
        let (rows, _) = fake(Vec::new(), move |_, started| {
            let counted = Arc::clone(&counted);
            started.unwrap()(Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            }))?;
            Ok(text("ok"))
        });
        let mut runner = Runner::prepare(rows, ConnectionKind::Sqlite).unwrap();
        let control = ApplyControl::default();
        for _ in 0..3 {
            assert_eq!(runner.query("SELECT 1", &control, Duration::from_millis(40)), Ok(text("ok")));
        }
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(cancels.load(Ordering::SeqCst), 0, "a disarmed watchdog never cancels");
    }

    #[test]
    fn a_cancel_that_came_first_stops_the_statement_from_being_sent_and_the_servers_own_limit_is_a_timeout_too() {
        let (rows, log) = fake(Vec::new(), |_, started| {
            started.unwrap()(Arc::new(|| {}))?;
            Ok(text("never"))
        });
        let mut runner = Runner::prepare(rows, ConnectionKind::Sqlite).unwrap();
        let control = ApplyControl::default();
        // Cancelled before: the registration is refused, nothing is sent.
        let held = ApplyControl::default();
        held.cancel();
        assert_eq!(runner.query("SELECT 1", &held, Duration::from_secs(1)), Err(SearchFail::Cancelled));
        assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());
        // A failure of the statement is its own message.
        let (rows, _) = fake(Vec::new(), |_, _| Err(ReadError::Denied("permission denied for table orders".to_owned())));
        let mut runner = Runner::prepare(rows, ConnectionKind::Sqlite).unwrap();
        assert_eq!(runner.query("SELECT 1", &control, Duration::from_secs(1)), Err(SearchFail::Failed("permission denied for table orders".to_owned())));
        // The server stopped it first (PostgreSQL's statement_timeout).
        let (rows, _) = fake(Vec::new(), |_, _| Err(ReadError::Failed("canceling statement due to statement timeout".to_owned())));
        let mut runner = Runner::prepare(rows, ConnectionKind::Sqlite).unwrap();
        assert_eq!(runner.query("SELECT 1", &control, Duration::from_secs(1)), Err(SearchFail::TimedOut));
    }
}
