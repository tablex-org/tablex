//! One locked Firebird attachment per kit connection plus a lazily opened second one for catalog calls,
//! error mapping and cancellation.
//!
//! The client (`rsfbclient`, the pure-Rust Firebird protocol, vendored) is blocking: a call runs on the
//! thread of the host call that made it. Cancellation is [`FbCanceller`]: it sends the server's
//! `op_cancel` for the attachment (a packet written to a cloned descriptor of the same connection,
//! under the writer's gate so it never lands inside another packet; the running statement fails with
//! `isc_cancelled` and the attachment keeps its state and its transaction), or, when that cannot be
//! done, deletes the statement's row of `MON$STATEMENTS` from a second attachment. The canceller takes
//! none of the connection's locks, and waits for the writer's gate for a bounded time only: a write that
//! is stuck cannot hold a cancel.

use crate::config::Config;
use crate::convert::{BLOB_CELL_LIMIT, COLUMN_BYTES_LIMIT};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::calls::{Calls, CANCEL_GRACE};
use engine_driver_kit::BackendError;
use rsfbclient::{FbError, Queryable, Row, SimpleConnection, SqlType, StatementCancelHandle};
use rsfbclient_core::{
    ibase, TrDataAccessMode, TrIsolationLevel, TrLockResolution, TrRecordVersion, TransactionConfiguration,
};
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

/// The transaction every statement of a session runs in unless it says otherwise: read committed
/// with record versions (a reader never waits for a writer), writes wait for a lock until the server
/// or a cancel ends the wait.
pub(crate) fn read_write() -> TransactionConfiguration {
    TransactionConfiguration {
        data_access: TrDataAccessMode::ReadWrite,
        isolation: TrIsolationLevel::ReadCommited(TrRecordVersion::RecordVersion),
        lock_resolution: TrLockResolution::Wait(None),
    }
}

/// The same, read only: what `payload.read_only` runs in, so that nothing the text calls can write.
pub(crate) fn read_only() -> TransactionConfiguration {
    TransactionConfiguration {
        data_access: TrDataAccessMode::ReadOnly,
        ..read_write()
    }
}

const GDS_LOST: [u32; 8] = [
    ibase::isc_shutdown,
    ibase::isc_att_shutdown,
    ibase::isc_shutdown_timeout,
    ibase::isc_network_error,
    ibase::isc_conn_lost,
    ibase::isc_lost_db_connection,
    ibase::isc_net_read_err,
    ibase::isc_net_write_err,
];

/// The connection itself is gone (as opposed to the server refusing a statement): a dead socket,
/// a reply that could not be read to its end (the client then closed the attachment), or the server
/// ending the attachment (shutdown, forced off).
pub(crate) fn is_connection_lost(attached: bool, error: &FbError) -> bool {
    if !attached {
        return true;
    }
    match error {
        FbError::Io(_) => true,
        FbError::Sql { diagnostics, .. } => diagnostics.gds_codes.iter().any(|code| GDS_LOST.contains(code)),
        FbError::Other(_) | FbError::Refused(_) => false,
    }
}

/// A number for a savepoint name: every savepoint the driver sets has a name of its own, so that it
/// never takes the place of one the user set.
pub(crate) fn next_savepoint() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The server refused a write because the transaction is read only.
pub(crate) fn is_read_only_violation(error: &FbError) -> bool {
    matches!(error, FbError::Sql { diagnostics, .. } if diagnostics.gds_codes.contains(&ibase::isc_read_only_trans))
}

/// The server stopped the statement on a cancel (`isc_cancelled`).
pub(crate) fn is_cancelled(error: &FbError) -> bool {
    matches!(error, FbError::Sql { diagnostics, .. } if diagnostics.gds_codes.contains(&ibase::isc_cancelled))
}

/// The error's text for a user: the server's message without the client's prefix.
pub(crate) fn message(error: &FbError) -> String {
    match error {
        FbError::Sql { msg, .. } => msg.trim().to_owned(),
        FbError::Io(error) => format!("network error: {error}"),
        FbError::Other(text) | FbError::Refused(text) => text.trim().to_owned(),
    }
}

/// `error` as the wire error of `area`: a lost connection is `<area>.not_connected`.
pub(crate) fn map_error(area: Area, attached: bool, error: &FbError) -> BackendError {
    if is_connection_lost(attached, error) {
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
    /// Something other than the user's cancel stopped it (a DBA deleting the statement from
    /// `MON$STATEMENTS`): retryable.
    Interrupted,
    /// The server refused the statement; the session is fine.
    Refused(BackendError),
}

impl Failure {
    pub(crate) fn of(area: Area, cancel_requested: bool, attached: bool, error: &FbError) -> Self {
        if is_connection_lost(attached, error) {
            Self::Lost(map_error(area, attached, error))
        } else if is_cancelled(error) {
            if cancel_requested {
                Self::Cancelled
            } else if area == Area::Query {
                Self::Interrupted
            } else {
                Self::Refused(map_error(area, attached, error))
            }
        } else {
            Self::Refused(map_error(area, attached, error))
        }
    }

    pub(crate) fn error(self, area: Area) -> BackendError {
        match self {
            Self::Cancelled => BackendError::with_code(area.cancelled(), "the statement was cancelled"),
            Self::Lost(error) | Self::Refused(error) => error,
            Self::Interrupted => BackendError::with_code(
                codes::QUERY_INTERRUPTED,
                "the statement was cancelled by someone else (isc_cancelled)",
            )
            .retryable(),
        }
    }
}

fn open_error(area_failed: &'static str, error: &FbError) -> BackendError {
    let text = message(error);
    BackendError::with_code(area_failed, format!("Firebird connect failed: {text}"))
}

/// Opens an attachment: connect, login and attach, all within the connect timeout.
/// `io_timeout` bounds every later wait for the server (`None`: a slow statement is no error).
pub(crate) fn open_connection(
    config: &Config,
    transaction: TransactionConfiguration,
    io_timeout: Option<Duration>,
) -> Result<SimpleConnection, BackendError> {
    let fail = |error: FbError| open_error("connect.failed", &error);
    let mut builder = config.builder();
    builder.stmt_cache_size(0).transaction(transaction);
    let mut connection: SimpleConnection = builder.connect().map_err(fail)?.into();
    connection.set_blob_limits(BLOB_CELL_LIMIT, COLUMN_BYTES_LIMIT);
    if let Some(timeout) = io_timeout {
        connection.set_io_timeout(Some(timeout)).map_err(fail)?;
    }
    Ok(connection)
}

/// Cross-thread cancel handle. It holds no reference to the connection, so cancelling never takes the
/// connection lock.
///
/// This is the one place that knows how a statement is cancelled: swap it when the client's cancel
/// changes.
pub struct FbCanceller {
    calls: Calls,
    handle: Option<StatementCancelHandle>,
    config: Arc<Config>,
    attachment_id: Option<i64>,
}

impl FbCanceller {
    /// Asks the server to stop the statement now running on the attachment (one packet; no reply is
    /// awaited). Does nothing when none runs. When `op_cancel` cannot be sent (the handle is gone, the
    /// socket refuses) the statement's row of `MON$STATEMENTS` is deleted from a second attachment.
    pub(crate) fn cancel(&self) -> Result<(), BackendError> {
        let mut reason = String::from("no cancel handle");
        if let Some(handle) = &self.handle {
            let stuck = handle.clone();
            self.calls.abort_if_stuck(CANCEL_GRACE, move || {
                let _ = stuck.abort();
            });
            match handle.request() {
                Ok(true) => return Ok(()),
                Ok(false) => reason = "the cancel handle was revoked".to_owned(),
                Err(error) => reason = message(&error),
            }
        }
        let Some(id) = self.attachment_id else {
            return Err(BackendError::new(format!("cancel failed: {reason}")));
        };
        let fail = |error: &dyn std::fmt::Display| BackendError::new(format!("cancel failed ({reason}); the fallback failed too: {error}"));
        let mut other = open_connection(&self.config, read_write(), Some(META_TIMEOUT)).map_err(|error| fail(&error.message))?;
        let result = other.begin_transaction().and_then(|()| {
            use rsfbclient::Execute;
            other
                .execute("DELETE FROM MON$STATEMENTS WHERE MON$ATTACHMENT_ID = ? AND MON$STATE IN (1, 2)", (id,))
                .map(|_| ())
        });
        let result = result.and_then(|()| other.commit());
        let _ = other.close();
        result.map_err(|error| fail(&message(&error)))
    }
}

/// Mutable per-connection state, guarded by [`FbConnection::state`].
pub(crate) struct ConnState {
    /// `None` once disconnected or after the connection was marked broken.
    pub(crate) conn: Option<SimpleConnection>,
    /// The user opened a transaction (`SET TRANSACTION`, `BEGIN`, `SAVEPOINT`) and has not ended it:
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

/// A kit connection: one attachment, locked for the duration of every operation so requests of one
/// connection never interleave on the wire.
pub struct FbConnection {
    state: Mutex<ConnState>,
    /// The catalog attachment (navigator, describe): opened lazily, so a catalog call never waits
    /// behind a running user statement.
    meta: Mutex<Option<SimpleConnection>>,
    config: Arc<Config>,
    closed: AtomicBool,
    broken: Arc<AtomicBool>,
    pub(crate) calls: Calls,
    handle: Option<StatementCancelHandle>,
    attachment_id: Option<i64>,
}

impl FbConnection {
    pub(crate) fn connect(uri: &str) -> Result<Self, BackendError> {
        let config = Config::parse(uri)?;
        let started = Instant::now();
        let mut connection = open_connection(&config, read_write(), None)?;
        let handle = connection.statement_cancel_handle().ok();
        // The probe is part of the connect: it gets what is left of the connect timeout (at least a
        // second), so a server that attaches and then stops answering does not hold the caller.
        let probe_wait = config.connect_timeout.saturating_sub(started.elapsed()).max(Duration::from_secs(1));
        connection
            .set_io_timeout(Some(probe_wait))
            .map_err(|error| open_error("connect.failed", &error))?;
        let attachment_id: Option<i64> = connection
            .query_first::<_, (i64,)>("SELECT CURRENT_CONNECTION FROM RDB$DATABASE", ())
            .map_err(|error| open_error("connect.failed", &error))?
            .map(|(id,)| id);
        // Attached: a statement waits as long as it takes.
        connection
            .set_io_timeout(None)
            .map_err(|error| open_error("connect.failed", &error))?;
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
            calls: Calls::default(),
            handle,
            attachment_id,
        })
    }

    pub(crate) fn canceller(&self) -> FbCanceller {
        FbCanceller {
            calls: self.calls.clone(),
            handle: self.handle.clone(),
            config: Arc::clone(&self.config),
            attachment_id: self.attachment_id,
        }
    }

    pub(crate) fn config(&self) -> &Config {
        &self.config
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
                    return Err(BackendError::with_code(area.not_connected(), "the connection state is poisoned"))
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

    /// Runs a catalog call on the separate metadata attachment: it never waits behind a running user
    /// statement and is bounded by [`META_TIMEOUT`] per wait. The transaction (read only) is ended
    /// after the call, so the catalog holds no locks. A failed call drops the metadata attachment; the
    /// next call opens a fresh one.
    pub(crate) fn with_meta<T>(
        &self,
        area: Area,
        work: impl FnOnce(&mut SimpleConnection) -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        if self.is_broken() {
            return Err(BackendError::with_code(area.not_connected(), "connection closed"));
        }
        let mut meta = self
            .meta
            .lock()
            .map_err(|_| BackendError::new("metadata connection lock poisoned"))?;
        if meta.is_none() {
            let connection = open_connection(&self.config, read_only(), Some(META_TIMEOUT))
                .map_err(|error| BackendError::with_code(area.failed(), format!("metadata {}", error.message)))?;
            *meta = Some(connection);
        }
        let connection = meta.as_mut().expect("opened above");
        let result = work(connection);
        if result.is_err() || self.is_broken() {
            // The statement may have left the attachment mid-protocol.
            *meta = None;
        }
        result
    }

    /// Closes the attachment. Waits a bounded time for a statement that was just cancelled to release
    /// the lock; if it does not (a write that is stuck does not see a cancel), the socket is shut down
    /// without taking any lock, which fails whatever the statement is blocked in, and the attachment
    /// is closed once the last reference goes away.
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
                Err(TryLockError::WouldBlock) => {
                    // The last resort: cut the socket (no gate, no cipher lock), so that the call that
                    // holds the connection fails and lets it go.
                    if let Some(handle) = &self.handle {
                        let _ = handle.abort();
                    }
                    self.broken.store(true, Ordering::SeqCst);
                    return;
                }
            }
        };
        if let Some(mut connection) = state.conn.take() {
            // A server that does not answer the detach must not hold the caller either.
            let _ = connection.set_io_timeout(Some(DISCONNECT_WAIT));
            let _ = connection.close();
        }
    }
}

impl Drop for FbConnection {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        state.conn = None;
        if let Ok(meta) = self.meta.get_mut() {
            *meta = None;
        }
    }
}

/// A catalog row: its cells as text (`None` for NULL).
pub(crate) type CatalogRow = Vec<Option<String>>;

/// A cell as text; `None` for NULL.
pub(crate) fn cell_text(value: &SqlType) -> Option<String> {
    Some(match value {
        SqlType::Null => return None,
        SqlType::Text(text) | SqlType::TextBlob(text) => text.clone(),
        SqlType::Integer(value) => value.to_string(),
        SqlType::Int128(value) => value.to_string(),
        SqlType::Floating(value) => value.to_string(),
        SqlType::Decimal(value) => value.to_string(),
        SqlType::Boolean(value) => value.to_string(),
        SqlType::Timestamp(value) => value.to_string(),
        SqlType::Time(value) => value.to_string(),
        SqlType::Binary(bytes) | SqlType::Octets(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        SqlType::Array(_) => "[array]".to_owned(),
    })
}

/// Rows of a catalog query as text cells. `sql` is built from constants, [`lit`] literals and
/// quoted identifiers only.
pub(crate) fn rows(connection: &mut SimpleConnection, area: Area, sql: &str) -> Result<Vec<CatalogRow>, BackendError> {
    let attached = |connection: &SimpleConnection| connection.is_attached();
    let found: Vec<Row> = connection
        .query(sql, ())
        .map_err(|error| map_error(area, attached(connection), &error))?;
    Ok(found
        .iter()
        .map(|row| row.cols.iter().map(|column| cell_text(&column.value)).collect())
        .collect())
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

/// A cell as text (`None` for NULL), without the blanks a `CHAR` pads with.
pub(crate) fn opt_text(row: &CatalogRow, index: usize) -> Option<String> {
    row.get(index).cloned().flatten().map(|text| text.trim_end().to_owned())
}

/// A cell as text (`""` for NULL), without the blanks a `CHAR` pads with: what a system table's names
/// (`CHAR(63)` / `CHAR(31)`) need.
pub(crate) fn text(row: &CatalogRow, index: usize) -> String {
    opt_text(row, index).unwrap_or_default()
}

/// A cell as text exactly as stored (`None` for NULL): a blob of source text keeps its last blanks.
pub(crate) fn raw_text(row: &CatalogRow, index: usize) -> Option<String> {
    row.get(index).cloned().flatten()
}

/// A numeric cell.
pub(crate) fn int(row: &CatalogRow, index: usize) -> i64 {
    opt_text(row, index).and_then(|text| text.trim().parse().ok()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql_error(codes: &[u32]) -> FbError {
        FbError::Sql {
            msg: "x".into(),
            code: -901,
            diagnostics: Box::new(rsfbclient::SqlDiagnostics {
                gds_codes: codes.to_vec(),
                ..Default::default()
            }),
        }
    }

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
        assert!(is_connection_lost(false, &FbError::Other("whatever".into())));
        assert!(is_connection_lost(true, &FbError::Io(std::io::Error::other("reset"))));
        assert!(!is_connection_lost(true, &sql_error(&[ibase::isc_no_priv])));
        assert!(is_connection_lost(true, &sql_error(&[ibase::isc_att_shutdown])));
        assert!(is_connection_lost(true, &sql_error(&[ibase::isc_network_error])));
        assert!(!is_connection_lost(true, &FbError::Other("no such column".into())));
    }

    #[test]
    fn a_cancel_is_the_users_only_when_one_was_requested() {
        let cancelled = sql_error(&[ibase::isc_cancelled]);
        assert!(matches!(Failure::of(Area::Query, true, true, &cancelled), Failure::Cancelled));
        assert!(matches!(Failure::of(Area::Query, false, true, &cancelled), Failure::Interrupted));
        assert!(matches!(Failure::of(Area::Mutation, false, true, &cancelled), Failure::Refused(_)));
        assert!(matches!(Failure::of(Area::Mutation, true, false, &cancelled), Failure::Lost(_)));
        let error = Failure::Cancelled.error(Area::Mutation);
        assert_eq!(error.code.as_deref(), Some("mutation.cancelled"));
    }

    #[test]
    fn cells_are_text_and_char_padding_is_trimmed() {
        let row: CatalogRow = vec![Some("EMPLOYEE   ".into()), None, Some("12".into()), Some("text  ".into())];
        assert_eq!(text(&row, 0), "EMPLOYEE");
        assert_eq!(opt_text(&row, 1), None);
        assert_eq!(int(&row, 2), 12);
        assert_eq!(raw_text(&row, 3).as_deref(), Some("text  "));
        assert_eq!(cell_text(&SqlType::Integer(-3)).as_deref(), Some("-3"));
        assert_eq!(cell_text(&SqlType::Null), None);
    }
}

/// Live: `op_cancel` is the cancel; these two cover the fallback that needs a server.
#[cfg(test)]
mod live {
    use super::*;

    const SLOW: &str = "SELECT COUNT(*) FROM RDB$RELATION_FIELDS a, RDB$RELATION_FIELDS b, RDB$FIELDS c \
                        WHERE a.RDB$FIELD_POSITION + b.RDB$FIELD_POSITION + c.RDB$FIELD_TYPE < 0";

    fn uri() -> String {
        std::env::var("TABLEX_TEST_FIREBIRD_URI").expect("set TABLEX_TEST_FIREBIRD_URI")
    }

    /// Runs the slow statement on a thread, cancels it the way `how` says, and returns what the thread saw.
    fn cancelled_by(how: impl FnOnce(&FbCanceller) -> Result<(), BackendError>, strip_handle: bool) -> (bool, Instant) {
        let connection = FbConnection::connect(&uri()).expect("connect");
        let mut canceller = connection.canceller();
        if strip_handle {
            // As when the packet cannot be sent (a revoked handle, a refused write).
            canceller.handle = None;
        }
        let mut guard = connection.lock(Area::Query).expect("lock");
        let mut conn = guard.conn.take().expect("the attachment");
        let thread = std::thread::spawn(move || {
            let result = conn.query::<_, Row>(SLOW, ());
            (conn, result)
        });
        std::thread::sleep(Duration::from_millis(700));
        let started = Instant::now();
        how(&canceller).expect("cancel");
        let (mut conn, result) = thread.join().expect("the statement's thread");
        let stopped = result.as_ref().is_err_and(is_cancelled);
        // The attachment goes on: a cancel is not a reconnect.
        let again: Vec<(i64,)> = conn.query("SELECT 1 FROM RDB$DATABASE", ()).expect("the attachment is usable");
        assert_eq!(again, [(1,)]);
        (stopped, started)
    }

    /// A cancel that arrives while nothing runs (the statement ended an instant before) must not be
    /// held for the next statement.
    #[test]
    #[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
    fn a_cancel_that_arrives_when_nothing_runs_does_not_cancel_the_next_statement() {
        let connection = FbConnection::connect(&uri()).expect("connect");
        let canceller = connection.canceller();
        let outcome = canceller.cancel();
        eprintln!("idle cancel: {outcome:?}");
        let mut guard = connection.lock(Area::Query).expect("lock");
        let conn = guard.conn.as_mut().expect("the attachment");
        for _ in 0..3 {
            let again: Result<Vec<(i64,)>, _> = conn.query("SELECT 1 FROM RDB$DATABASE", ());
            assert_eq!(again.expect("the statement after an idle cancel runs"), [(1,)]);
        }
        // A statement that runs long enough to be rescheduled is the one a held cancel would stop.
        canceller.cancel().expect("a second idle cancel");
        let long: Result<Vec<(i64,)>, _> = conn.query(
            "EXECUTE BLOCK RETURNS (n BIGINT) AS DECLARE i BIGINT = 0; BEGIN WHILE (i < 3000000) DO i = i + 1; n = i; SUSPEND; END",
            (),
        );
        assert_eq!(long.expect("the long statement after an idle cancel runs"), [(3_000_000,)]);
    }

    /// The same at the edge: a cancel sent at every instant around the end of a short statement
    /// either stops that statement or finds nothing running; it never stops the statement after it.
    #[test]
    #[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
    fn a_cancel_around_the_end_of_a_statement_never_reaches_the_next_one() {
        const SHORT: &str =
            "EXECUTE BLOCK RETURNS (n BIGINT) AS DECLARE i BIGINT = 0; BEGIN WHILE (i < 300000) DO i = i + 1; n = i; SUSPEND; END";
        let connection = FbConnection::connect(&uri()).expect("connect");
        let canceller = connection.canceller();
        let mut conn = connection.lock(Area::Query).expect("lock").conn.take().expect("the attachment");
        let (mut stopped, mut finished) = (0, 0);
        for round in 0..150_u64 {
            let thread = std::thread::spawn(move || {
                let result = conn.query::<_, (i64,)>(SHORT, ());
                (conn, result)
            });
            std::thread::sleep(Duration::from_micros(500 * (round % 30)));
            let _ = canceller.cancel();
            let (back, result) = thread.join().expect("the statement's thread");
            conn = back;
            match result {
                Ok(_) => finished += 1,
                Err(error) => {
                    assert!(is_cancelled(&error), "round {round}: {error}");
                    stopped += 1;
                }
            }
            let next = conn.query::<_, (i64,)>("SELECT 1 FROM RDB$DATABASE", ());
            assert_eq!(next.unwrap_or_else(|error| panic!("round {round}: the next statement failed: {error}")), [(1,)]);
        }
        eprintln!("stopped {stopped}, finished {finished}");
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
    fn op_cancel_stops_a_statement_without_a_second_attachment() {
        let (stopped, started) = cancelled_by(FbCanceller::cancel, false);
        assert!(stopped);
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    }

    #[test]
    #[ignore = "needs TABLEX_TEST_FIREBIRD_URI"]
    fn the_monitoring_tables_stop_a_statement_when_op_cancel_cannot_be_sent() {
        let (stopped, started) = cancelled_by(FbCanceller::cancel, true);
        assert!(stopped, "the DELETE FROM MON$STATEMENTS fallback must stop it");
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    }
}
