//! One locked Db2 session per kit connection plus a lazily opened second one for catalog calls,
//! error mapping and cancellation.
//!
//! The client (`engine-drda`, our own pure-Rust DRDA client) is blocking: a call runs on the
//! thread of the host call that made it. Cancellation is [`Db2Canceller`]: it asks the server, over
//! a short-lived second connection and the interrupt token of the session, to abort the running
//! statement; the statement fails with SQLSTATE 57014 and the session keeps its state and its
//! unit of work. The canceller takes no lock.

use crate::config::Config;
use engine_drda::{Connection, Error as DrdaError};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::calls::{Calls, CANCEL_GRACE};
use engine_driver_kit::BackendError;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

/// How long a call waits for the connection while another call still holds it.
const GATE_WAIT: Duration = Duration::from_secs(30);
/// How long one wait for the server may last on the catalog session (navigator, describe).
const META_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `disconnect` waits for a statement it just asked to stop.
const DISCONNECT_WAIT: Duration = Duration::from_secs(3);

/// The API area of a request, for the error codes the contract names per area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Area {
    Query,
    Mutation,
    Navigator,
    Describe,
}

impl Area {
    pub(crate) fn failed(self) -> &'static str {
        match self {
            Self::Query => "query.failed",
            Self::Mutation => codes::MUTATION_FAILED,
            Self::Navigator => "navigator.failed",
            Self::Describe => "describe.failed",
        }
    }

    pub(crate) fn cancelled(self) -> &'static str {
        match self {
            Self::Mutation => codes::MUTATION_CANCELLED,
            _ => codes::QUERY_CANCELLED,
        }
    }

    pub(crate) fn not_connected(self) -> &'static str {
        match self {
            Self::Query => "query.not_connected",
            Self::Mutation => "mutation.not_connected",
            Self::Navigator => "navigator.not_connected",
            Self::Describe => "describe.not_connected",
        }
    }

    fn busy(self) -> &'static str {
        match self {
            Self::Query => "query.busy",
            Self::Mutation => "mutation.busy",
            Self::Navigator => "navigator.busy",
            Self::Describe => "describe.busy",
        }
    }
}

/// The connection itself is gone (as opposed to the server refusing a statement): a dead socket
/// or TLS stream, a protocol error, or the server ending the session (forced off, database
/// deactivated).
pub(crate) fn is_connection_lost(error: &DrdaError) -> bool {
    match error {
        DrdaError::Io(_)
        | DrdaError::Tls(_)
        | DrdaError::Timeout
        | DrdaError::Interrupted
        | DrdaError::Closed
        | DrdaError::Protocol(_)
        | DrdaError::Reply(_)
        | DrdaError::Broken(_) => true,
        // 1224 the database manager is not accepting requests (forced off, going down), 1229 system
        // error rolled the unit back, 30081 / 30108 communication failure, 1034 / 1035 database
        // deactivated.
        DrdaError::Sql(sql) => {
            sql.sqlstate.starts_with("08") || matches!(sql.sqlcode, -1224 | -1229 | -30081 | -30108 | -1034 | -1035)
        }
        _ => false,
    }
}

/// The server stopped the statement on an interrupt: SQL0952N (57014) for a plain statement,
/// SQL0431N (38504) when the interrupt reached it inside a compound block or a routine, and
/// SQL0723N (09000) when it reached a trigger (the second token is the code of the error in it).
fn is_interrupt(error: &DrdaError) -> bool {
    match error {
        DrdaError::Cancelled(_) => true,
        DrdaError::Sql(sql) => {
            sql.sqlcode == -431
                || sql.sqlstate == "38504"
                || (sql.sqlcode == -723 && sql.tokens.get(1).is_some_and(|code| matches!(code.trim(), "-431" | "-952")))
        }
        _ => false,
    }
}

fn message(error: &DrdaError) -> String {
    // Raised by `Db2Canceller` only.
    if matches!(error, DrdaError::Interrupted) {
        return "the server did not react to the cancel".to_owned();
    }
    error.to_string().trim().to_owned()
}

/// `error` as the wire error of `area`: a lost connection is `<area>.not_connected`.
pub(crate) fn map_error(area: Area, error: &DrdaError) -> BackendError {
    if is_connection_lost(error) {
        BackendError::with_code(
            area.not_connected(),
            format!("the connection to the server was lost: {}", message(error)),
        )
    } else {
        BackendError::with_code(area.failed(), message(error))
    }
}

/// How a failed call ends, once the cancel request is known.
pub(crate) enum Failure {
    /// The user's cancel stopped it and the session lives on.
    Cancelled,
    /// The session is gone: close the connection.
    Lost(BackendError),
    /// Something other than the user's cancel stopped it (a DBA's `FORCE APPLICATION` is a lost
    /// connection; a workload threshold is this): retryable.
    Interrupted,
    /// The server refused the statement; the session is fine.
    Refused(BackendError),
}

impl Failure {
    pub(crate) fn of(area: Area, cancel_requested: bool, error: &DrdaError) -> Self {
        if is_connection_lost(error) {
            Self::Lost(map_error(area, error))
        } else if is_interrupt(error) {
            if cancel_requested {
                Self::Cancelled
            } else if area == Area::Query {
                Self::Interrupted
            } else {
                Self::Refused(map_error(area, error))
            }
        } else {
            Self::Refused(map_error(area, error))
        }
    }

    pub(crate) fn error(self, area: Area) -> BackendError {
        match self {
            Self::Cancelled => BackendError::with_code(area.cancelled(), "the statement was cancelled"),
            Self::Lost(error) | Self::Refused(error) => error,
            Self::Interrupted => BackendError::with_code(
                codes::QUERY_INTERRUPTED,
                "the statement was interrupted by the server (SQL0952N)",
            )
            .retryable(),
        }
    }
}

/// Opens a Db2 session: connect, login and session setup, all within the connect timeout.
/// `io_timeout` bounds every later wait for the server (`None`: a slow statement is no error).
pub(crate) fn open_connection(config: &Config, io_timeout: Option<Duration>) -> Result<Connection, BackendError> {
    let bad = |error: DrdaError| BackendError::new(format!("Db2 connect failed: {}", message(&error)));
    let mut client = config.drda();
    client.io_timeout = io_timeout;
    // The client bounds the TCP connect, not the login: a server that accepts the socket and never
    // answers would hold the call for ever. Connect on a helper thread and give up on it.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("tablex-db2-connect".into())
        .spawn(move || {
            let _ = sender.send(Connection::connect(&client));
        })
        .map_err(|error| BackendError::new(format!("Db2 connect failed: {error}")))?;
    let mut connection = match receiver.recv_timeout(config.connect_timeout + Duration::from_secs(2)) {
        Err(_) => return Err(BackendError::new("Db2 connect timed out")),
        Ok(Err(error)) => return Err(bad(error)),
        Ok(Ok(connection)) => connection,
    };
    if let Some(schema) = &config.current_schema {
        let mut statement = String::from("SET CURRENT SCHEMA = ");
        crate::sql::push_ident(&mut statement, schema);
        connection.execute(&statement).map_err(bad)?;
        connection.commit().map_err(bad)?;
    }
    Ok(connection)
}

/// Cross-thread cancel handle. It holds no reference to the connection, so cancelling never takes
/// the connection lock.
///
/// This is the one place that knows how a statement is cancelled: swap it when the client's
/// cancel changes.
pub struct Db2Canceller {
    inner: Option<engine_drda::Canceller>,
    calls: Calls,
    /// Ends the session's wait for the server, and the session with it.
    give_up: Arc<AtomicBool>,
}

impl Db2Canceller {
    /// Asks the server to abort the statement now running on the session (blocks for one round
    /// trip on a second connection). Does nothing when none runs.
    pub(crate) fn cancel(&self) -> Result<(), BackendError> {
        let give_up = Arc::clone(&self.give_up);
        self.calls.abort_if_stuck(CANCEL_GRACE, move || give_up.store(true, Ordering::Release));
        match &self.inner {
            Some(canceller) => canceller
                .cancel()
                .map_err(|error| BackendError::new(format!("cancel failed: {}", message(&error)))),
            None => Err(BackendError::new(
                "the server gave no interrupt token for this session: the statement cannot be cancelled",
            )),
        }
    }
}

/// Mutable per-connection state, guarded by [`Db2Connection::state`].
pub(crate) struct ConnState {
    /// `None` once disconnected or after the connection was marked broken.
    pub(crate) conn: Option<Connection>,
    /// The user opened a transaction (`BEGIN TRANSACTION`, `SAVEPOINT`) and has not ended it:
    /// statements are not committed after they run and a mutation joins it.
    pub(crate) user_txn: bool,
    broken: Arc<AtomicBool>,
}

impl ConnState {
    /// The connection can no longer be trusted: close it. Every later call fails with
    /// `<area>.not_connected`.
    pub(crate) fn mark_broken(&mut self) {
        self.broken.store(true, Ordering::SeqCst);
        self.conn = None;
    }
}

/// A kit connection: one session, locked for the duration of every operation so requests of one
/// connection never interleave on the wire.
pub struct Db2Connection {
    state: Mutex<ConnState>,
    /// The catalog session (navigator, describe): opened lazily, so a catalog call never waits
    /// behind a running user statement.
    meta: Mutex<Option<Connection>>,
    config: Arc<Config>,
    closed: AtomicBool,
    broken: Arc<AtomicBool>,
    canceller: Option<engine_drda::Canceller>,
    pub(crate) calls: Calls,
    give_up: Arc<AtomicBool>,
}

impl Db2Connection {
    pub(crate) fn connect(uri: &str) -> Result<Self, BackendError> {
        let config = Config::parse(uri)?;
        let connection = open_connection(&config, None)?;
        let canceller = connection.canceller();
        let give_up = connection.interrupt_flag();
        let broken = Arc::new(AtomicBool::new(false));
        Ok(Self {
            state: Mutex::new(ConnState {
                conn: Some(connection),
                user_txn: false,
                broken: Arc::clone(&broken),
            }),
            meta: Mutex::new(None),
            config: Arc::new(config),
            closed: AtomicBool::new(false),
            broken,
            canceller,
            calls: Calls::default(),
            give_up,
        })
    }

    pub(crate) fn canceller(&self) -> Db2Canceller {
        Db2Canceller {
            inner: self.canceller.clone(),
            calls: self.calls.clone(),
            give_up: Arc::clone(&self.give_up),
        }
    }

    /// The connection lock. Waits (blocking the calling thread) for at most [`GATE_WAIT`]: a call
    /// that still holds it is stuck on a server that does not answer, and the next call must fail
    /// (`<area>.busy`) instead of waiting with it.
    pub(crate) fn lock(&self, area: Area) -> Result<MutexGuard<'_, ConnState>, BackendError> {
        let deadline = Instant::now() + GATE_WAIT;
        let mut pause = Duration::from_millis(1);
        loop {
            match self.state.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(BackendError::with_code(
                        area.not_connected(),
                        "the connection state is poisoned",
                    ))
                }
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(BackendError::with_code(
                        area.busy(),
                        "the connection is busy with another statement that has not finished; try again",
                    )
                    .retryable())
                }
            }
        }
    }

    /// The connection was closed by the host or as untrustworthy.
    pub(crate) fn is_broken(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.broken.load(Ordering::SeqCst)
    }

    /// Runs a catalog call on the separate metadata session: it never waits behind a running user
    /// statement and is bounded by [`META_TIMEOUT`] per wait. The unit of work is ended after the
    /// call, so the catalog holds no locks. A failed call drops the metadata session; the next call
    /// opens a fresh one.
    pub(crate) fn with_meta<T>(
        &self,
        area: Area,
        work: impl FnOnce(&mut Connection) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        if self.is_broken() {
            return Err(BackendError::with_code(area.not_connected(), "connection closed"));
        }
        let mut meta = self
            .meta
            .lock()
            .map_err(|_| BackendError::new("metadata connection lock poisoned"))?;
        if meta.is_none() {
            let connection = open_connection(&self.config, Some(META_TIMEOUT)).map_err(|error| {
                BackendError::with_code(area.failed(), format!("metadata {}", error.message))
            })?;
            *meta = Some(connection);
        }
        let connection = meta.as_mut().expect("opened above");
        let result = work(connection);
        if result.is_err() || self.is_broken() || connection.commit().is_err() {
            // The statement may have left the session mid-protocol.
            *meta = None;
        }
        result
    }

    /// Closes the session. Waits a bounded time for a statement that was just cancelled to release
    /// the lock; if it does not, the session is closed once the last reference goes away.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut meta) = self.meta.try_lock() {
            *meta = None;
        }
        let deadline = Instant::now() + DISCONNECT_WAIT;
        let mut asked = false;
        let mut state = loop {
            match self.state.try_lock() {
                Ok(state) => break state,
                Err(TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    if !asked {
                        asked = true;
                        let _ = self.canceller().cancel();
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => return,
            }
        };
        if let Some(connection) = state.conn.take() {
            let _ = connection.close();
        }
    }
}

impl Drop for Db2Connection {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.conn = None;
        if let Ok(meta) = self.meta.get_mut() {
            *meta = None;
        }
    }
}

/// A catalog row: its cells as text (`None` for NULL).
pub(crate) type Row = Vec<Option<String>>;

/// Rows of a catalog query as text cells. `sql` is built from constants, [`lit`] literals and
/// quoted identifiers only (the client has no bound parameters yet: when it has, bind the names
/// here instead of splicing them).
pub(crate) fn rows(connection: &mut Connection, area: Area, sql: &str) -> Result<Vec<Row>, BackendError> {
    let fail = |error: DrdaError| map_error(area, &error);
    let mut cursor = connection.query(sql).map_err(fail)?;
    let mut found = Vec::new();
    cursor
        .for_each(|row| {
            found.push(
                row.iter()
                    .map(|value| (!value.is_null()).then(|| value.to_string()))
                    .collect(),
            );
        })
        .map_err(fail)?;
    Ok(found)
}

/// `value` as a string literal (`'` doubled).
pub(crate) fn lit(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
    out
}

/// A cell as text (`None` for NULL).
pub(crate) fn opt_text(row: &Row, index: usize) -> Option<String> {
    row.get(index).cloned().flatten()
}

/// A cell as text (`""` for NULL).
pub(crate) fn text(row: &Row, index: usize) -> String {
    opt_text(row, index).unwrap_or_default()
}

/// A numeric cell.
pub(crate) fn int(row: &Row, index: usize) -> i64 {
    opt_text(row, index).and_then(|text| text.trim().parse().ok()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas_name_their_codes() {
        assert_eq!(Area::Query.cancelled(), "query.cancelled");
        assert_eq!(Area::Mutation.cancelled(), "mutation.cancelled");
        assert_eq!(Area::Navigator.not_connected(), "navigator.not_connected");
        assert_eq!(Area::Describe.failed(), "describe.failed");
    }

    #[test]
    fn literals_double_their_quote() {
        assert_eq!(lit("O'Brien"), "'O''Brien'");
        assert_eq!(lit(""), "''");
    }

    #[test]
    fn a_dead_connection_is_lost_and_a_refused_statement_is_not() {
        assert!(is_connection_lost(&DrdaError::Closed));
        let refused = DrdaError::Sql(Box::new(engine_drda::SqlError {
            sqlcode: -204,
            sqlstate: "42704".into(),
            ..Default::default()
        }));
        assert!(!is_connection_lost(&refused));
        let forced = DrdaError::Sql(Box::new(engine_drda::SqlError {
            sqlcode: -1224,
            sqlstate: "55032".into(),
            ..Default::default()
        }));
        assert!(is_connection_lost(&forced));
        let in_block = DrdaError::Sql(Box::new(engine_drda::SqlError {
            sqlcode: -431,
            sqlstate: "38504".into(),
            ..Default::default()
        }));
        assert!(matches!(Failure::of(Area::Query, true, &in_block), Failure::Cancelled));
        let in_trigger = DrdaError::Sql(Box::new(engine_drda::SqlError {
            sqlcode: -723,
            sqlstate: "09000".into(),
            tokens: vec!["S.T".into(), "-431".into(), "38504".into()],
            ..Default::default()
        }));
        assert!(matches!(Failure::of(Area::Mutation, true, &in_trigger), Failure::Cancelled));
        let other_in_trigger = DrdaError::Sql(Box::new(engine_drda::SqlError {
            sqlcode: -723,
            sqlstate: "09000".into(),
            tokens: vec!["S.T".into(), "-803".into(), "23505".into()],
            ..Default::default()
        }));
        assert!(matches!(Failure::of(Area::Mutation, true, &other_in_trigger), Failure::Refused(_)));
        assert!(matches!(Failure::of(Area::Query, true, &DrdaError::Cancelled(Default::default())), Failure::Cancelled));
        assert!(matches!(Failure::of(Area::Query, false, &DrdaError::Cancelled(Default::default())), Failure::Interrupted));
    }
}
