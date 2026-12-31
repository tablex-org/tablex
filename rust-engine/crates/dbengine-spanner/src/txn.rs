//! A read-write transaction: run whole, and whole again when Spanner aborts it.
//!
//! * Spanner aborts a transaction to break a lock cycle or when it was idle for about 10 seconds;
//!   the body is then run again in a new one (bounded).
//! * On a multiplexed session every statement answers with a precommit token; the commit carries the
//!   latest, and may answer with a newer one instead of a commit timestamp: it is then sent again
//!   with that one.
//! * A commit that was sent and got no answer may have been applied: that is said
//!   ([`TxnError::CommitUnknown`]), never reported as a failure.

use crate::api::{server_error, Api, ApiError, SHORT, LONG};
use engine_gcloud::{Failure, POLL};
use crate::stream::{keep_latest, ResultStream};
use engine_driver_kit::BackendError;
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

const ATTEMPTS: u32 = 12;
/// No new attempt after this long.
const DEADLINE: Duration = Duration::from_secs(60);
const FIRST_BACKOFF: Duration = Duration::from_millis(20);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
/// How long a rollback is waited for: it frees locks, and a cancel must not wait for a dead server.
const ROLLBACK_WAIT: Duration = Duration::from_secs(2);
/// Commit replies asking to be sent again with a newer precommit token.
const COMMIT_ROUNDS: u32 = 5;

/// Why the body of a transaction stopped.
#[derive(Debug)]
pub(crate) enum Stop {
    Api(ApiError),
    /// The driver's own refusal (a row count that is not one ...).
    Refused(BackendError),
}

impl From<ApiError> for Stop {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

#[derive(Debug)]
pub(crate) enum TxnError {
    /// Nothing was applied.
    Stopped(Stop),
    /// The commit left this computer and its result is not known.
    CommitUnknown(ApiError),
}

/// One attempt.
pub(crate) struct Txn<'a> {
    api: &'a Api,
    session: std::sync::Arc<str>,
    id: String,
    seqno: u64,
    precommit: Option<Value>,
    cancelled: &'a dyn Fn() -> bool,
}

impl Txn<'_> {
    /// `body` with this transaction and the next sequence number.
    fn in_transaction(&mut self, mut body: Value) -> Value {
        self.seqno += 1;
        body["transaction"] = json!({ "id": self.id });
        body["seqno"] = self.seqno.to_string().into();
        body
    }

    /// Runs one statement; the caller reads its stream and hands the token back with
    /// [`finished`](Self::finished).
    pub(crate) fn execute(&mut self, body: Value) -> Result<ResultStream, ApiError> {
        let body = self.in_transaction(body);
        self.api.execute(&self.session, &body, self.cancelled)
    }

    pub(crate) fn finished(&mut self, stream: &ResultStream) {
        if let Some(token) = &stream.summary().precommit_token {
            keep_latest(&mut self.precommit, token.clone());
        }
    }

    /// Runs DML statements in one call: the rows each changed, and why the one after the last of
    /// them was refused, if one was.
    pub(crate) fn batch(&mut self, statements: &[Value]) -> Result<(Vec<u64>, Option<ApiError>), ApiError> {
        let body = self.in_transaction(json!({ "statements": statements }));
        let path = format!("{}:executeBatchDml", self.session);
        let reply = self.api.call("POST", &path, Some(&body), LONG, self.cancelled)?;
        if let Some(token) = reply.get("precommitToken") {
            keep_latest(&mut self.precommit, token.clone());
        }
        let counts = reply["resultSets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|result| {
                if let Some(token) = result.get("precommitToken") {
                    keep_latest(&mut self.precommit, token.clone());
                }
                row_count(&result["stats"]).ok_or_else(|| ApiError::Protocol("the server did not say how many rows changed".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let failed = (reply["status"]["code"].as_u64().unwrap_or(0) != 0)
            .then(|| ApiError::Server(Box::new(server_error(200, &reply["status"]))));
        if failed.is_none() && counts.len() != statements.len() {
            return Err(ApiError::Protocol("the server did not run every statement and gave no reason".into()));
        }
        Ok((counts, failed))
    }
}

/// `stats.rowCountExact`, which travels as a string.
pub(crate) fn row_count(stats: &Value) -> Option<u64> {
    stats["rowCountExact"].as_str().and_then(|count| count.parse().ok())
}

fn rollback(api: &Api, session: &str, id: &str) {
    let started = Instant::now();
    let path = format!("{session}:rollback");
    // Best effort: a transaction that is not rolled back ends by itself after ten idle seconds.
    let _ = api.call("POST", &path, Some(&json!({ "transactionId": id })), SHORT, &|| started.elapsed() > ROLLBACK_WAIT);
}

/// Sends the commit until it is answered with a timestamp.
fn commit(api: &Api, session: &str, id: &str, mut token: Option<Value>, cancelled: &dyn Fn() -> bool) -> Result<(), ApiError> {
    let path = format!("{session}:commit");
    for _ in 0..COMMIT_ROUNDS {
        let mut body = Map::new();
        body.insert("transactionId".into(), id.into());
        if let Some(token) = &token {
            body.insert("precommitToken".into(), token.clone());
        }
        let reply = api.call("POST", &path, Some(&Value::Object(body)), LONG, cancelled)?;
        if reply.get("commitTimestamp").is_some() {
            return Ok(());
        }
        match reply.get("precommitToken") {
            Some(newer) => token = Some(newer.clone()),
            None => return Err(ApiError::Protocol("the server answered the commit without saying it committed".into())),
        }
    }
    // Each reply said "not committed yet". Spanner did not abort it, so it is not run again as if it had.
    Err(ApiError::Server(Box::new(crate::api::ServerError {
        status: "FAILED_PRECONDITION",
        message: "the server kept asking for the commit again".into(),
        ..Default::default()
    })))
}

/// Whether the whole transaction is worth running again after `error`.
fn again(api: &Api, session: &str, error: &ApiError) -> bool {
    match error.server() {
        Some(server) if server.session_gone() => {
            api.forget_session(session);
            true
        }
        Some(server) => server.status == "ABORTED",
        None => false,
    }
}

fn pause(attempt: u32, error: &ApiError, cancelled: &dyn Fn() -> bool) -> Result<(), ApiError> {
    let backoff = MAX_BACKOFF.min(FIRST_BACKOFF * 2_u32.saturating_pow(attempt));
    let wait = error.server().and_then(|server| server.retry_delay).unwrap_or(backoff).min(DEADLINE);
    let until = Instant::now() + wait;
    while Instant::now() < until {
        if cancelled() {
            return Err(ApiError::Transport(Failure::Cancelled { sent: false }));
        }
        std::thread::sleep(POLL.min(until.saturating_duration_since(Instant::now())));
    }
    Ok(())
}

/// Runs `body` in a read-write transaction and commits it. `commit: false` rolls it back instead.
pub(crate) fn run<T>(
    api: &Api,
    keep: bool,
    cancelled: &dyn Fn() -> bool,
    mut body: impl FnMut(&mut Txn<'_>) -> Result<T, Stop>,
) -> Result<T, TxnError> {
    let stopped = |error: ApiError| TxnError::Stopped(Stop::Api(error));
    let started = Instant::now();
    // The attempt Spanner aborted, and the session it was of.
    let mut previous: Option<(String, String)> = None;
    let aborted = |error: &ApiError, session: &str, id: &str| {
        (error.status() == "ABORTED").then(|| (session.to_owned(), id.to_owned()))
    };
    for attempt in 0.. {
        let last = attempt + 1 >= ATTEMPTS || started.elapsed() >= DEADLINE;
        let (session, begun) = api
            .in_session(cancelled, |session| {
                // Named only to the session it ran in: not after that one was made again.
                let options = match previous.as_ref().filter(|(of, _)| of == session) {
                    Some((_, id)) => json!({ "options": { "readWrite": { "multiplexedSessionPreviousTransactionId": id } } }),
                    None => json!({ "options": { "readWrite": {} } }),
                };
                let path = format!("{session}:beginTransaction");
                Ok((session.to_owned(), api.call("POST", &path, Some(&options), SHORT, cancelled)?))
            })
            .map_err(stopped)?;
        let id = begun["id"].as_str().ok_or_else(|| stopped(ApiError::Protocol("the server began no transaction".into())))?;
        let mut txn = Txn {
            api,
            session: session.as_str().into(),
            id: id.to_owned(),
            seqno: 0,
            precommit: begun.get("precommitToken").cloned(),
            cancelled,
        };
        let value = match body(&mut txn) {
            Ok(value) => value,
            Err(Stop::Api(error)) if !last && !cancelled() && again(api, &session, &error) => {
                rollback(api, &session, &txn.id);
                pause(attempt, &error, cancelled).map_err(stopped)?;
                previous = aborted(&error, &session, &txn.id);
                continue;
            }
            Err(stop) => {
                rollback(api, &session, &txn.id);
                return Err(TxnError::Stopped(stop));
            }
        };
        if !keep {
            rollback(api, &session, &txn.id);
            return Ok(value);
        }
        if cancelled() {
            rollback(api, &session, &txn.id);
            return Err(stopped(ApiError::Transport(Failure::Cancelled { sent: false })));
        }
        match commit(api, &session, &txn.id, txn.precommit.take(), cancelled) {
            Ok(()) => return Ok(value),
            Err(error) if !last && !cancelled() && again(api, &session, &error) => {
                pause(attempt, &error, cancelled).map_err(stopped)?;
                previous = aborted(&error, &session, &txn.id);
            }
            Err(error) if error.outcome_unknown() => return Err(TxnError::CommitUnknown(error)),
            Err(error) => {
                rollback(api, &session, &txn.id);
                return Err(stopped(error));
            }
        }
    }
    unreachable!("the last attempt returns")
}
