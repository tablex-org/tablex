//! One locked Oracle session per kit connection plus a lazily opened second one for catalog
//! calls, error mapping and cancellation.
//!
//! The client (`oracledb`, Oracle's own pure-Rust TNS client) is blocking: a call runs on the
//! thread of the host call that made it. Cancellation is an interrupt of that call: the
//! canceller sets the connection's interrupt flag (vendored `oracledb`, see
//! `vendor/oracledb/PATCHES.md`), the waiting read wakes within 100 ms, the client sends the
//! interrupt marker and resets the session, and the call fails; the session keeps its state and
//! its transaction. The canceller takes no lock.

use crate::config::{Config, Role};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::BackendError;
use oracledb::{Connection, Error as OraError, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError, TryLockError};
use std::time::{Duration, Instant};

/// What every client library of Oracle sets: one text form of dates, timestamps and numbers
/// that does not depend on the server's or the OS's language, and binary sorting.
const SESSION_SETUP: &str = "ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY-MM-DD HH24:MI:SS' \
    NLS_TIMESTAMP_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF6' \
    NLS_TIMESTAMP_TZ_FORMAT = 'YYYY-MM-DD HH24:MI:SS.FF6 TZH:TZM' \
    NLS_NUMERIC_CHARACTERS = '.,' NLS_SORT = BINARY NLS_COMP = BINARY";
/// How long a call waits for the connection while another call still holds it.
const GATE_WAIT: Duration = Duration::from_secs(30);
/// Upper bound of one catalog call (navigator, describe): the call timeout of the metadata
/// session.
const META_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `disconnect` waits for a statement it just asked to stop.
const DISCONNECT_WAIT: Duration = Duration::from_secs(3);

/// Installs the `ring` rustls provider as the process default, once (the client uses an installed
/// provider as it is).
pub(crate) fn install_ring() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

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

/// ORA-01013: the user (or `ALTER SYSTEM CANCEL SQL`) cancelled the running statement.
const ORA_CANCELLED: usize = 1013;

/// The connection itself is gone (as opposed to the server refusing a statement): a dead socket
/// or TLS stream, or the server ending the session (killed, logged off, instance shut down).
pub(crate) fn is_connection_lost(error: &OraError) -> bool {
    match error.kind() {
        ErrorKind::DeadConnection
        | ErrorKind::NotConnected
        | ErrorKind::StreamOperation
        | ErrorKind::TlsOperation
        | ErrorKind::UnableToRecover => true,
        // 28 session killed, 1012 not logged on, 1033/1034/1089 instance starting or going
        // down, 3113/3114/3135/3136 communication lost, 12170/12537/12541/12543/12571 network.
        ErrorKind::DbError(_) => matches!(
            error.db_error_code(),
            Some(28 | 1012 | 1033 | 1034 | 1089 | 3113 | 3114 | 3135 | 3136 | 12170 | 12537 | 12541 | 12543 | 12571)
        ),
        _ => false,
    }
}

/// The call was stopped by the interrupt flag or the call timeout.
fn is_stopped_call(error: &OraError) -> bool {
    matches!(error.kind(), ErrorKind::CallTimeoutExceeded) || error.db_error_code() == Some(ORA_CANCELLED)
}

fn message(error: &OraError) -> String {
    error.to_string().trim().to_owned()
}

/// `error` as the wire error of `area`: a lost connection is `<area>.not_connected`.
pub(crate) fn map_error(area: Area, error: &OraError) -> BackendError {
    if is_connection_lost(error) {
        BackendError::with_code(
            area.not_connected(),
            format!("the connection to the server was lost: {}", message(error)),
        )
    } else if matches!(error.kind(), ErrorKind::CallTimeoutExceeded) {
        BackendError::with_code(area.failed(), "the call timed out")
    } else {
        BackendError::with_code(area.failed(), message(error))
    }
}

/// How a failed call ends, once the cancel request is known.
pub(crate) enum Failure {
    /// The user's cancel stopped it and the session lives on.
    Cancelled,
    /// The session is gone (or could not be reset after an interrupt): close the connection.
    Lost(BackendError),
    /// Something other than the user's cancel interrupted it (a DBA's `CANCEL SQL`): retryable.
    Interrupted,
    /// The server refused the statement; the session is fine.
    Refused(BackendError),
}

impl Failure {
    pub(crate) fn of(area: Area, cancel_requested: bool, error: &OraError) -> Self {
        if is_connection_lost(error) {
            Self::Lost(map_error(area, error))
        } else if is_stopped_call(error) {
            if cancel_requested {
                Self::Cancelled
            } else if area == Area::Query && error.db_error_code() == Some(ORA_CANCELLED) {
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
                "the statement was interrupted by the server (ORA-01013)",
            )
            .retryable(),
        }
    }
}

/// Opens an Oracle session: connect, login and session setup, all within the connect timeout.
pub(crate) fn open_connection(config: &Config) -> Result<Connection, BackendError> {
    install_ring();
    let bad = |error: OraError| BackendError::new(format!("Oracle connect failed: {}", message(&error)));
    let mut client = oracledb::Config::default()
        .set_credentials(&config.user, &config.password)
        .set_connect_string(&config.connect_string())
        .map_err(bad)?
        .set_program(config.application.clone())
        .map_err(bad)?
        .set_transport_connect_timeout(Some(config.connect_timeout));
    if let Some(location) = config.wallet.as_ref().or(config.ca_cert.as_ref()) {
        client = client.set_wallet_location(location.clone());
    }
    if let Some(password) = &config.wallet_password {
        client = client.set_wallet_password(password);
    }
    match config.role {
        Some(Role::Sysdba) => client = client.set_auth_mode(oracledb::AUTH_MODE_SYSDBA),
        Some(Role::Sysoper) => client = client.set_auth_mode(oracledb::AUTH_MODE_SYSOPER),
        None => {}
    }
    // The client has no login timeout of its own (a server that accepts the socket and never
    // answers would hold the call for ever): connect on a helper thread and give up on it.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("tablex-oracle-connect".into())
        .spawn(move || {
            let _ = sender.send(oracledb::connect(client));
        })
        .map_err(|error| BackendError::new(format!("Oracle connect failed: {error}")))?;
    let connection = match receiver.recv_timeout(config.connect_timeout + Duration::from_secs(2)) {
        Err(_) => return Err(BackendError::new("Oracle connect timed out")),
        Ok(Err(error)) => return Err(bad(error)),
        Ok(Ok(connection)) => connection,
    };
    connection.execute(SESSION_SETUP, &[]).map_err(bad)?;
    Ok(connection)
}

/// Cross-thread cancel handle. It holds no reference to the connection, so cancelling never
/// takes the connection lock.
pub struct OraCanceller {
    interrupt: Arc<AtomicBool>,
}

impl OraCanceller {
    pub(crate) fn cancel(&self) {
        // A flag left set for an operation that already ended is cleared by the next one
        // (`ConnState::arm`); the kit's own flag (`ActiveOperation::cancel_requested`) tells
        // a cancel of this operation from one of an earlier one.
        self.interrupt.store(true, Ordering::SeqCst);
    }
}

/// Mutable per-connection state, guarded by [`OraConnection::state`].
pub(crate) struct ConnState {
    /// `None` once disconnected or after the connection was marked broken.
    pub(crate) conn: Option<Connection>,
    /// The user opened a transaction (`SET TRANSACTION`, `SAVEPOINT`) and has not ended it:
    /// statements are not committed after they run and a mutation joins it.
    pub(crate) user_txn: bool,
    broken: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
}

impl ConnState {
    /// Forgets an interrupt request that arrived while no call was running.
    pub(crate) fn arm(&self) {
        self.interrupt.store(false, Ordering::SeqCst);
    }

    /// The connection can no longer be trusted: close it. Every later call fails with
    /// `<area>.not_connected`.
    pub(crate) fn mark_broken(&mut self) {
        self.broken.store(true, Ordering::SeqCst);
        self.conn = None;
    }
}

/// A kit connection: one session, locked for the duration of every operation so requests of
/// one connection never interleave on the wire.
pub struct OraConnection {
    state: Mutex<ConnState>,
    /// The catalog session (navigator, describe): opened lazily, so a catalog call never waits
    /// behind a running user statement.
    meta: Mutex<Option<Connection>>,
    config: Arc<Config>,
    closed: AtomicBool,
    broken: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
}

impl OraConnection {
    pub(crate) fn connect(uri: &str) -> Result<Self, BackendError> {
        let config = Config::parse(uri)?;
        let connection = open_connection(&config)?;
        let interrupt = connection
            .interrupt_handle()
            .map_err(|error| BackendError::new(message(&error)))?;
        let broken = Arc::new(AtomicBool::new(false));
        Ok(Self {
            state: Mutex::new(ConnState {
                conn: Some(connection),
                user_txn: false,
                broken: Arc::clone(&broken),
                interrupt: Arc::clone(&interrupt),
            }),
            meta: Mutex::new(None),
            config: Arc::new(config),
            closed: AtomicBool::new(false),
            broken,
            interrupt,
        })
    }

    pub(crate) fn canceller(&self) -> OraCanceller {
        OraCanceller {
            interrupt: Arc::clone(&self.interrupt),
        }
    }

    /// The connection lock. Waits (blocking the calling thread) for at most [`GATE_WAIT`]: a
    /// call that still holds it is stuck on a server that does not answer, and the next call
    /// must fail (`<area>.busy`) instead of waiting with it.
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

    /// Runs a catalog call on the separate metadata session: it never waits behind a running
    /// user statement and is bounded by [`META_TIMEOUT`] per round trip. A failed call drops the
    /// metadata session; the next call opens a fresh one.
    pub(crate) fn with_meta<T>(
        &self,
        area: Area,
        work: impl FnOnce(&Connection) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        if self.is_broken() {
            return Err(BackendError::with_code(area.not_connected(), "connection closed"));
        }
        let mut meta = self
            .meta
            .lock()
            .map_err(|_| BackendError::new("metadata connection lock poisoned"))?;
        if meta.is_none() {
            let connection = open_connection(&self.config).map_err(|error| {
                BackendError::with_code(area.failed(), format!("metadata {}", error.message))
            })?;
            let _ = connection.set_call_timeout(Some(META_TIMEOUT));
            *meta = Some(connection);
        }
        let result = work(meta.as_ref().expect("opened above"));
        if result.is_err() || self.is_broken() {
            // The statement may have left the session mid-protocol.
            *meta = None;
        }
        result
    }

    /// Closes the session. Waits a bounded time for a statement that was just cancelled to
    /// release the lock; if it does not, the session is closed once the last reference goes away.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.interrupt.store(true, Ordering::SeqCst);
        if let Ok(mut meta) = self.meta.try_lock() {
            *meta = None;
        }
        let deadline = Instant::now() + DISCONNECT_WAIT;
        let mut state = loop {
            match self.state.try_lock() {
                Ok(state) => break state,
                Err(TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => return,
            }
        };
        if let Some(mut connection) = state.conn.take() {
            let _ = connection.close();
        }
    }
}

impl Drop for OraConnection {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.conn = None;
        if let Ok(meta) = self.meta.get_mut() {
            *meta = None;
        }
    }
}

/// Rows of a catalog query as text cells (`""` for NULL), the form the navigator and describe
/// code reads. Names are bound as `:1`, `:2`, ...; `sql` is built from constants and quoted
/// identifiers only.
pub(crate) fn rows(
    connection: &Connection,
    area: Area,
    sql: &str,
    params: &[&str],
) -> Result<Vec<oracledb::Row>, BackendError> {
    let binds: Vec<&dyn oracledb::ToDbValue> = params.iter().map(|param| param as &dyn oracledb::ToDbValue).collect();
    let cursor = connection.query(sql, &binds).map_err(|error| map_error(area, &error))?;
    cursor
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| map_error(area, &error))
}

/// A cell as text (`None` for NULL or a cell that is not text).
pub(crate) fn opt_text(row: &oracledb::Row, index: usize) -> Option<String> {
    row.get::<Option<String>>(index).ok().flatten()
}

/// A cell as text (`""` for NULL).
pub(crate) fn text(row: &oracledb::Row, index: usize) -> String {
    opt_text(row, index).unwrap_or_default()
}

/// A numeric cell (read as text, so it works whatever NUMBER shape the column has).
pub(crate) fn int(row: &oracledb::Row, index: usize) -> i64 {
    opt_text(row, index).and_then(|text| text.parse().ok()).unwrap_or(0)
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
}
