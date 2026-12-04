//! The session a dashboard reads through.
//!
//! **One session of its own**, opened from the connection's profile exactly as the Process List and Find Data open theirs
//! (`secondary_session_spec`: the same credentials, TLS and SSH tunnel) and never a SQL tab's: a sample must not queue behind a
//! running query, nor join a manual transaction. Every statement it sends is a plain read.
//!
//! The tab keeps the session for as long as it lives, so a sample every second is a query, not a login. It opens when the first
//! sample needs it, goes after a failed sample (the next one connects again) and with the tab. Everything runs off the UI thread, one
//! sample at a time. A sample that takes too long is cancelled through [`Cancel`] (SQL servers; Redis answers `INFO` from memory).

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch};

use super::super::accounts::{CancelOperation, DriverCatalog};
use super::super::redis_session::DriverRedisSession;
use super::super::structure_edit::apply::SessionSpec;
use super::engine::{Clock, Probe};
use crate::sql_account::catalog::{ReadError, TextRows};

/// What a dashboard asks of its session.
pub(in crate::app) trait DashSession: Send {
    /// A read, as text (SQL servers).
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError>;
    /// `INFO` (Redis): the server's report.
    fn redis_info(&mut self) -> Result<String, ReadError>;
}

/// Where the cancel of the statement in flight is kept: the tab calls it when the sample has taken too long.
pub(in crate::app) type Cancel = Arc<Mutex<Option<CancelOperation>>>;

/// The session and what it has learned about its server.
pub(in crate::app) struct Live {
    session: Box<dyn DashSession>,
    pub(in crate::app) probe: Probe,
}

impl Live {
    pub(in crate::app) fn session(&mut self) -> (&mut dyn DashSession, &mut Probe) {
        (&mut *self.session, &mut self.probe)
    }
}

/// A session of the driver: SQL, or Redis commands.
enum DriverDash {
    Sql(DriverCatalog),
    Redis(DriverRedisSession),
}

struct Driver {
    inner: DriverDash,
    cancel: Cancel,
}

impl DashSession for Driver {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        let DriverDash::Sql(catalog) = &mut self.inner else { return Err(ReadError::Malformed("this is a Redis session".into())) };
        let cancel = Arc::clone(&self.cancel);
        let started = move |operation: CancelOperation| -> Result<(), ReadError> {
            *cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(operation);
            Ok(())
        };
        let rows = catalog.rows_with(sql, Some(&started));
        self.cancel.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        rows
    }

    fn redis_info(&mut self) -> Result<String, ReadError> {
        let DriverDash::Redis(redis) = &mut self.inner else { return Err(ReadError::Malformed("this is not a Redis session".into())) };
        let batch = redis.query("redis.command", crate::redis::command_payload("INFO", false), 0)?;
        info_text(&batch).ok_or_else(|| ReadError::Malformed("INFO did not answer a text".into()))
    }
}

/// The one cell `INFO` answers: bytes of a bulk string, or text of a verbatim one.
fn info_text(batch: &RecordBatch) -> Option<String> {
    let column = batch.column_by_name("value")?;
    if let Some(bytes) = column.as_binary_opt::<i32>() {
        return (bytes.len() == 1 && !bytes.is_null(0)).then(|| String::from_utf8_lossy(bytes.value(0)).into_owned());
    }
    let text = column.as_string_opt::<i32>()?;
    (text.len() == 1 && !text.is_null(0)).then(|| text.value(0).to_owned())
}

/// Test double: what a tab gets for its session, and the clock that stamps its samples.
#[cfg(test)]
pub(in crate::app) struct Injected {
    pub(in crate::app) make: Box<dyn Fn() -> Box<dyn DashSession> + Send + Sync>,
    pub(in crate::app) clock: Clock,
}

/// How to open the session, when the tab has none.
pub(in crate::app) enum SessionSource {
    Driver { spec: Box<SessionSpec>, redis: bool },
    #[cfg(test)]
    Injected(Arc<Injected>),
}

/// Seconds on a monotonic clock that starts with the first sample of the process.
pub(super) fn real_clock() -> Clock {
    static BASE: OnceLock<Instant> = OnceLock::new();
    Arc::new(|| BASE.get_or_init(Instant::now).elapsed().as_secs_f64())
}

impl SessionSource {
    /// The clock that stamps a sample read through this source.
    pub(in crate::app) fn clock(&self) -> Clock {
        match self {
            Self::Driver { .. } => real_clock(),
            #[cfg(test)]
            Self::Injected(injected) => Arc::clone(&injected.clock),
        }
    }

    fn open(self, cancel: &Cancel) -> Result<Live, ReadError> {
        let session: Box<dyn DashSession> = match self {
            Self::Driver { spec, redis } => {
                let catalog = DriverCatalog::open(*spec)?;
                let inner = if redis { DriverDash::Redis(DriverRedisSession(catalog)) } else { DriverDash::Sql(catalog) };
                Box::new(Driver { inner, cancel: Arc::clone(cancel) })
            }
            #[cfg(test)]
            Self::Injected(injected) => (injected.make)(),
        };
        Ok(Live { session, probe: Probe::default() })
    }
}

/// The tab's session, once it has one.
pub(in crate::app) type Slot = Arc<Mutex<Option<Live>>>;

/// Runs `work` on the tab's session (opened from `source` if there is none), blocking: call it off the UI thread. A failed request
/// drops the session, so the next one starts from a new connection.
pub(in crate::app) fn with_session<T>(
    slot: &Slot,
    source: Result<SessionSource, String>,
    cancel: &Cancel,
    work: impl FnOnce(&mut Live) -> Result<T, ReadError>,
) -> Result<T, ReadError> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(source.map_err(ReadError::Failed)?.open(cancel)?);
    }
    let live = guard.as_mut().expect("opened above");
    let result = work(live);
    if result.is_err() {
        *guard = None;
    }
    result
}

/// Lets go of the session without waiting for the server (a disconnect is a network round trip): on a worker thread, unless a sample
/// is using it, in which case that sample's thread is the last to hold it and lets go.
pub(in crate::app) fn release(slot: &Slot) {
    let taken = slot.try_lock().ok().and_then(|mut guard| guard.take());
    if taken.is_some() {
        std::thread::spawn(move || drop(taken));
    }
}
