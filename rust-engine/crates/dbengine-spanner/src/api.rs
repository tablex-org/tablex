//! The Spanner REST API v1 (no Google SDK): signed requests, errors and the session.
//!
//! * One **multiplexed session** serves every call of a connection; it is made again, once, when the
//!   server says it is gone.
//! * A 401 renews the token once and sends the request again (the server did nothing with it).
//! * Nothing else is sent twice here: what a failed write means is the caller's to say
//!   ([`ApiError::outcome_unknown`]).

use crate::auth::{SignInError, TokenSource};
use crate::http::{Call, Failure, Http, Reply};
use crate::stream::ResultStream;
use engine_driver_kit::BackendError;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Catalog calls, sessions and transactions.
pub(crate) const SHORT: Duration = Duration::from_secs(60);
/// A statement or a commit: Spanner itself gives up after an hour.
pub(crate) const LONG: Duration = Duration::from_secs(3600);
/// A reply that is read whole (not a result stream).
pub(crate) const MAX_REPLY: usize = 64 * 1024 * 1024;

/// An error the server answered with.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ServerError {
    pub http: u16,
    /// `INVALID_ARGUMENT`, `ABORTED` ...
    pub status: &'static str,
    pub message: String,
    /// `google.rpc.ErrorInfo.reason`.
    pub reason: String,
    /// `ErrorInfo.metadata`.
    pub metadata: Value,
    /// The resource of a `ResourceInfo` detail.
    pub resource_type: String,
    /// `RetryInfo.retryDelay`.
    pub retry_delay: Option<Duration>,
}

#[derive(Debug)]
pub(crate) enum ApiError {
    Server(Box<ServerError>),
    /// The sign-in was refused: a whole sentence.
    SignIn(String),
    Transport(Failure),
    /// A reply that is not what the API says.
    Protocol(String),
}

const STATUS: [&str; 17] = [
    "OK",
    "CANCELLED",
    "UNKNOWN",
    "INVALID_ARGUMENT",
    "DEADLINE_EXCEEDED",
    "NOT_FOUND",
    "ALREADY_EXISTS",
    "PERMISSION_DENIED",
    "RESOURCE_EXHAUSTED",
    "FAILED_PRECONDITION",
    "ABORTED",
    "OUT_OF_RANGE",
    "UNIMPLEMENTED",
    "INTERNAL",
    "UNAVAILABLE",
    "DATA_LOSS",
    "UNAUTHENTICATED",
];

/// A `google.rpc.Status` in any of the shapes it arrives in: `{"error":{..}}`, `[{"error":{..}}]`, or
/// bare as the emulator writes it; `code` is the HTTP status with `status` named beside it, or the
/// gRPC number.
pub(crate) fn server_error(http: u16, body: &Value) -> ServerError {
    let body = body.get(0).unwrap_or(body);
    let body = body.get("error").unwrap_or(body);
    let number = body["code"].as_u64().and_then(|code| STATUS.get(code as usize));
    let status = body["status"]
        .as_str()
        .and_then(|name| STATUS.iter().find(|status| **status == name))
        .or(number)
        .copied()
        .unwrap_or(match http {
            400 => "INVALID_ARGUMENT",
            401 => "UNAUTHENTICATED",
            403 => "PERMISSION_DENIED",
            404 => "NOT_FOUND",
            409 => "ABORTED",
            429 => "RESOURCE_EXHAUSTED",
            500 => "INTERNAL",
            501 => "UNIMPLEMENTED",
            503 => "UNAVAILABLE",
            504 => "DEADLINE_EXCEEDED",
            _ => "UNKNOWN",
        });
    let mut error = ServerError {
        http,
        status,
        message: body["message"].as_str().unwrap_or_default().to_owned(),
        ..ServerError::default()
    };
    for detail in body["details"].as_array().into_iter().flatten() {
        let kind = detail["@type"].as_str().unwrap_or_default();
        if kind.ends_with("google.rpc.ErrorInfo") {
            error.reason = detail["reason"].as_str().unwrap_or_default().to_owned();
            error.metadata = detail["metadata"].clone();
        } else if kind.ends_with("google.rpc.ResourceInfo") {
            error.resource_type = detail["resourceType"].as_str().unwrap_or_default().to_owned();
        } else if kind.ends_with("google.rpc.RetryInfo") {
            error.retry_delay = detail["retryDelay"]
                .as_str()
                .and_then(|delay| delay.strip_suffix('s'))
                .and_then(|seconds| seconds.parse::<f64>().ok())
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
        }
    }
    error
}

/// The permission a refusal names: `ErrorInfo` says it, else the message does.
fn missing_permission(error: &ServerError) -> Option<&str> {
    error.metadata["permission"].as_str().or_else(|| {
        let at = error.message.find("spanner.")?;
        let rest = &error.message[at..];
        let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.')).unwrap_or(rest.len());
        let permission = rest[..end].trim_end_matches('.');
        (permission.matches('.').count() == 2).then_some(permission)
    })
}

impl ServerError {
    pub(crate) fn session_gone(&self) -> bool {
        self.status == "NOT_FOUND"
            && (self.resource_type.ends_with("google.spanner.v1.Session") || self.message.starts_with("Session not found"))
    }

    /// What the user reads.
    pub(crate) fn sentence(&self) -> String {
        let message = self.message.trim();
        match (self.status, self.reason.as_str()) {
            (_, "SERVICE_DISABLED") => {
                let url = self.metadata["activationUrl"].as_str().unwrap_or("https://console.cloud.google.com/apis/library/spanner.googleapis.com");
                format!("the Cloud Spanner API is not enabled for this project: enable it at {url}, wait a few minutes and try again")
            }
            (_, "BILLING_DISABLED") => format!("billing is not enabled for this Google Cloud project: {message}"),
            (_, "ACCESS_TOKEN_SCOPE_INSUFFICIENT") => format!(
                "the sign-in does not carry a Spanner scope; run `gcloud auth application-default login` again ({message})"
            ),
            ("PERMISSION_DENIED", _) => match missing_permission(self) {
                Some(permission) => format!(
                    "the account lacks the IAM permission {permission}; grant a role that has it (roles/spanner.databaseReader \
                     to read, roles/spanner.databaseUser to write and change the schema): {message}"
                ),
                None => format!("permission denied: {message}"),
            },
            _ if message.is_empty() => format!(
                "the server refused the request ({}, HTTP {}) and sent no message",
                self.status, self.http
            ),
            _ => format!("{message} ({})", self.status),
        }
    }
}

impl ApiError {
    pub(crate) fn status(&self) -> &str {
        match self {
            Self::Server(error) => error.status,
            _ => "",
        }
    }

    pub(crate) fn server(&self) -> Option<&ServerError> {
        match self {
            Self::Server(error) => Some(error),
            _ => None,
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::Server(error) => error.sentence(),
            Self::SignIn(sentence) => sentence.clone(),
            Self::Transport(failure) => failure.to_string(),
            Self::Protocol(reason) => reason.clone(),
        }
    }

    /// A write (a commit, a schema change) that failed this way may or may not have been applied.
    pub(crate) fn outcome_unknown(&self) -> bool {
        match self {
            Self::Server(error) => {
                matches!(error.status, "UNKNOWN" | "DEADLINE_EXCEEDED" | "INTERNAL" | "UNAVAILABLE" | "CANCELLED" | "DATA_LOSS")
            }
            Self::SignIn(_) => false,
            Self::Transport(failure) => match failure {
                Failure::NotSent(_) => false,
                Failure::NoReply(_) => true,
                Failure::Cancelled { sent } => *sent,
            },
            Self::Protocol(_) => true,
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        matches!(self, Self::Transport(Failure::Cancelled { .. }))
    }

    /// The wire error of a call of `area` (`query`, `navigator` ...).
    pub(crate) fn into_backend(self, area: Area) -> BackendError {
        if self.cancelled() {
            return area.error("cancelled", "operation cancelled");
        }
        let retryable = matches!(self.status(), "UNAVAILABLE" | "RESOURCE_EXHAUSTED" | "ABORTED" | "DEADLINE_EXCEEDED")
            || matches!(self, Self::Transport(_));
        let error = area.error("failed", self.message());
        if retryable {
            error.retryable()
        } else {
            error
        }
    }
}

/// The API area of a call, for the error codes the contract names per area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Area {
    Query,
    Mutation,
    Navigator,
    Describe,
}

impl Area {
    pub(crate) fn code(self, what: &str) -> String {
        let area = match self {
            Self::Query => "query",
            Self::Mutation => "mutation",
            Self::Navigator => "navigator",
            Self::Describe => "describe",
        };
        format!("{area}.{what}")
    }

    pub(crate) fn error(self, what: &str, message: impl Into<String>) -> BackendError {
        BackendError::with_code(self.code(what), message)
    }
}

/// Whether a resource name the server gave may follow `/v1/` in a request: it need not spell the
/// project as the address did, but it cannot leave the API's path.
pub(crate) fn is_resource_name(name: &str, collection: &str) -> bool {
    name.starts_with("projects/")
        && name.contains(&format!("/{collection}/"))
        && name.bytes().all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'?' | b'#' | b'%' | b'\\'))
        && name.split('/').all(|segment| !matches!(segment, "" | "." | ".."))
}

pub(crate) struct Api {
    http: Http,
    /// `scheme://host[:port]/v1/`.
    base: String,
    /// `None`: the emulator, which gets no `Authorization`.
    pub(crate) tokens: Option<TokenSource>,
    /// `projects/P/instances/I/databases/D`.
    pub(crate) database: String,
    session: Mutex<Option<Arc<str>>>,
}

impl Api {
    pub(crate) fn new(endpoint: &str, database: String, tokens: Option<TokenSource>) -> Self {
        Self { http: Http::new(), base: format!("{endpoint}/v1/"), tokens, database, session: Mutex::default() }
    }

    /// Sends a request and returns its reply if the server accepted it.
    pub(crate) fn send(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        idle: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Reply, ApiError> {
        let url = format!("{}{path}", self.base);
        let body = body.map(|body| body.to_string().into_bytes());
        let mut renewed = false;
        loop {
            let token = match &self.tokens {
                Some(tokens) => Some(tokens.token(&self.http, cancelled).map_err(|error| match error {
                    SignInError::Refused(sentence) => ApiError::SignIn(sentence),
                    // Nothing of the request itself has left yet.
                    SignInError::Transport(Failure::Cancelled { .. }) => ApiError::Transport(Failure::Cancelled { sent: false }),
                    SignInError::Transport(failure) => {
                        ApiError::Transport(Failure::NotSent(format!("the sign-in server: {failure}")))
                    }
                })?),
                None => None,
            };
            let bearer = token.as_ref().map(|token| format!("Bearer {}", token.value));
            let mut headers: Vec<(&'static str, &str)> = Vec::new();
            if body.is_some() {
                headers.push(("content-type", "application/json"));
            }
            if let Some(bearer) = &bearer {
                headers.push(("authorization", bearer));
            }
            if let Some(project) = self.tokens.as_ref().and_then(|tokens| tokens.credentials.quota_project.as_deref()) {
                headers.push(("x-goog-user-project", project));
            }
            let call = Call { method, url: &url, headers: &headers, body: body.clone(), idle };
            let mut reply = self.http.send(call, cancelled).map_err(ApiError::Transport)?;
            if (200..300).contains(&reply.status) {
                return Ok(reply);
            }
            if reply.status == 401 && !renewed {
                if let (Some(tokens), Some(token)) = (&self.tokens, &token) {
                    tokens.rejected(token.generation, cancelled);
                    renewed = true;
                    continue;
                }
            }
            let text = reply.read_all(MAX_REPLY, cancelled).map_err(ApiError::Transport)?;
            let value = serde_json::from_slice(&text).unwrap_or(Value::Null);
            let mut error = server_error(reply.status, &value);
            // A proxy or the server may quote the request back.
            if let Some(token) = &token {
                if error.message.contains(token.value.as_ref()) {
                    error.message = error.message.replace(token.value.as_ref(), "***");
                }
            }
            if error.status == "UNAUTHENTICATED" && self.tokens.is_none() {
                return Err(ApiError::SignIn(
                    "the server wants a sign-in: give a credential file with `credentials`".into(),
                ));
            }
            return Err(ApiError::Server(Box::new(error)));
        }
    }

    /// A request whose reply is one JSON document.
    pub(crate) fn call(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        idle: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Value, ApiError> {
        let mut reply = self.send(method, path, body, idle, cancelled)?;
        let text = reply.read_all(MAX_REPLY, cancelled).map_err(ApiError::Transport)?;
        serde_json::from_slice(&text).map_err(|_| ApiError::Protocol("the server's reply is not JSON".into()))
    }

    pub(crate) fn session(&self, cancelled: &dyn Fn() -> bool) -> Result<Arc<str>, ApiError> {
        if let Some(session) = self.session.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            return Ok(session);
        }
        // Made without the lock: two callers at once make two, and either serves.
        let path = format!("{}/sessions", self.database);
        let reply = self.call("POST", &path, Some(&json!({ "session": { "multiplexed": true } })), SHORT, cancelled)?;
        let name = reply["name"]
            .as_str()
            .filter(|name| is_resource_name(name, "sessions"))
            .ok_or_else(|| ApiError::Protocol("the server made no session".into()))?;
        let session: Arc<str> = name.into();
        *self.session.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&session));
        Ok(session)
    }

    pub(crate) fn forget_session(&self, gone: &str) {
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if session.as_deref() == Some(gone) {
            *session = None;
        }
    }

    /// Runs `request` with the session's name; once more with a new session when the server says
    /// that one is gone (it did nothing with the request then).
    pub(crate) fn in_session<T>(
        &self,
        cancelled: &dyn Fn() -> bool,
        request: impl Fn(&str) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let session = self.session(cancelled)?;
        match request(&session) {
            Err(error) if error.server().is_some_and(ServerError::session_gone) => {
                self.forget_session(&session);
                request(&self.session(cancelled)?)
            }
            result => result,
        }
    }

    /// Starts `executeStreamingSql` in `session` (its whole name).
    pub(crate) fn execute(&self, session: &str, body: &Value, cancelled: &dyn Fn() -> bool) -> Result<ResultStream, ApiError> {
        let path = format!("{session}:executeStreamingSql");
        Ok(ResultStream::new(self.send("POST", &path, Some(body), LONG, cancelled)?))
    }

    /// Makes the session, so that a connection that cannot have one fails at connect.
    pub(crate) fn open_session(&self) -> Result<(), ApiError> {
        self.session(&|| false).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_read_in_every_shape_they_arrive_in() {
        let real = json!({"error": {"code": 400, "message": "Syntax error", "status": "INVALID_ARGUMENT"}});
        let streamed = json!([{"error": {"code": 400, "message": "Syntax error", "status": "INVALID_ARGUMENT"}}]);
        let emulator = json!({"code": 3, "message": "Syntax error"});
        for body in [real, streamed, emulator] {
            let error = server_error(400, &body);
            assert_eq!((error.status, error.sentence().as_str()), ("INVALID_ARGUMENT", "Syntax error (INVALID_ARGUMENT)"), "{body}");
        }
        assert_eq!(server_error(400, &Value::Null).sentence(), "the server refused the request (INVALID_ARGUMENT, HTTP 400) and sent no message");
        let aborted = server_error(409, &json!({"error": {"code": 409, "status": "ABORTED", "message": "x", "details": [
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "0.5s"}]}}));
        assert_eq!((aborted.status, aborted.retry_delay), ("ABORTED", Some(Duration::from_millis(500))));
    }

    #[test]
    fn a_refusal_says_what_to_do() {
        let permission = server_error(403, &json!({"error": {"code": 403, "status": "PERMISSION_DENIED",
            "message": "Caller is missing IAM permission spanner.databases.beginOrRollbackReadWriteTransaction on resource projects/p."}}));
        assert!(permission.sentence().contains("lacks the IAM permission spanner.databases.beginOrRollbackReadWriteTransaction;"), "{}", permission.sentence());
        let info = |reason: &str, metadata: Value| {
            server_error(403, &json!({"error": {"code": 403, "status": "PERMISSION_DENIED", "message": "m", "details": [
                {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason, "metadata": metadata}]}}))
            .sentence()
        };
        assert!(info("SERVICE_DISABLED", json!({"activationUrl": "https://enable.example"})).contains("not enabled for this project: enable it at https://enable.example"));
        assert!(info("BILLING_DISABLED", json!({})).contains("billing is not enabled"));
        assert!(info("IAM_PERMISSION_DENIED", json!({"permission": "spanner.sessions.create"})).contains("permission spanner.sessions.create;"));
    }

    #[test]
    fn only_a_write_the_server_may_have_taken_is_unknown() {
        let server = |status: &'static str| ApiError::Server(Box::new(ServerError { status, ..ServerError::default() }));
        for status in ["UNKNOWN", "INTERNAL", "UNAVAILABLE", "DEADLINE_EXCEEDED", "CANCELLED"] {
            assert!(server(status).outcome_unknown(), "{status}");
        }
        for status in ["ABORTED", "INVALID_ARGUMENT", "ALREADY_EXISTS", "FAILED_PRECONDITION", "PERMISSION_DENIED"] {
            assert!(!server(status).outcome_unknown(), "{status}");
        }
        assert!(ApiError::Transport(Failure::NoReply(String::new())).outcome_unknown());
        assert!(ApiError::Transport(Failure::Cancelled { sent: true }).outcome_unknown());
        assert!(!ApiError::Transport(Failure::NotSent(String::new())).outcome_unknown());
        assert!(!ApiError::Transport(Failure::Cancelled { sent: false }).outcome_unknown());
    }
}
