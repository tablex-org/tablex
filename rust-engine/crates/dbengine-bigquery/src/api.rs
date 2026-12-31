//! The BigQuery REST API v2 (no Google SDK): signed requests and errors.
//!
//! * A 401 renews the token once and sends the request again (the server did nothing with it).
//! * A read the server answered with 429 or 5xx is sent again, a few times, with growing pauses ([`Api::read`]).
//! * Nothing that writes is ever sent twice: what a failed write means is the caller's to say
//!   ([`ApiError::outcome_unknown`]).

use engine_driver_kit::BackendError;
use engine_gcloud::{Client, Failure, SendError, TokenSource, MAX_REPLY, POLL};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;
use std::time::{Duration, Instant};

/// What a service account's token is asked for: queries, jobs and the catalog.
pub(crate) const SCOPES: &str = "https://www.googleapis.com/auth/bigquery";
/// A catalog call, and the longest wait for the next byte of any reply but a query's.
pub(crate) const SHORT: Duration = Duration::from_secs(30);
/// A request the server holds while a job runs (at most about ten seconds, as asked).
pub(crate) const LONG: Duration = Duration::from_secs(60);
/// Times a read is sent when the server says to try again.
const ATTEMPTS: u32 = 4;
const FIRST_BACKOFF: Duration = Duration::from_millis(200);

/// What a path segment or a query value may carry as it is.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~').remove(b':');

/// A dataset, table, routine or job name as one segment of a request's path.
pub(crate) fn segment(name: &str) -> String {
    match name {
        // Never a step up or aside in the path.
        "." => "%2E".into(),
        ".." => "%2E%2E".into(),
        name => utf8_percent_encode(name, SEGMENT).to_string(),
    }
}

/// `path` with the parameters that are there.
pub(crate) fn with_query(path: &str, parameters: &[(&str, Option<&str>)]) -> String {
    let mut out = path.to_owned();
    let mut separator = '?';
    for (name, value) in parameters {
        if let Some(value) = value {
            out.push(separator);
            out.push_str(name);
            out.push('=');
            out.push_str(&utf8_percent_encode(value, SEGMENT).to_string());
            separator = '&';
        }
    }
    out
}

/// An error the server answered with.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ServerError {
    /// 0 for the error of a job that the reply carries.
    pub http: u16,
    /// `invalidQuery`, `notFound`, `accessDenied` ... or `google.rpc.ErrorInfo.reason`.
    pub reason: String,
    pub message: String,
    /// `ErrorInfo.metadata`.
    pub metadata: Value,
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

/// The error of a reply: `{"error":{"code","message","errors":[{"reason"}],"details":[..]}}`.
pub(crate) fn server_error(http: u16, body: &Value) -> ServerError {
    let error = body.get("error").unwrap_or(body);
    let mut found = ServerError {
        http,
        reason: error["errors"][0]["reason"].as_str().unwrap_or_default().to_owned(),
        message: error["message"].as_str().unwrap_or_default().to_owned(),
        metadata: Value::Null,
    };
    // `ErrorInfo` names what a person has to do ("SERVICE_DISABLED") more closely than `errors` does.
    for detail in error["details"].as_array().into_iter().flatten() {
        if detail["@type"].as_str().is_some_and(|kind| kind.ends_with("google.rpc.ErrorInfo")) {
            found.reason = detail["reason"].as_str().unwrap_or_default().to_owned();
            found.metadata = detail["metadata"].clone();
        }
    }
    found
}

/// The `ErrorProto` of a job that failed.
pub(crate) fn job_error(error: &Value) -> ServerError {
    ServerError {
        reason: error["reason"].as_str().unwrap_or_default().to_owned(),
        message: error["message"].as_str().unwrap_or_default().to_owned(),
        ..ServerError::default()
    }
}

impl ServerError {
    /// What the user reads.
    pub(crate) fn sentence(&self) -> String {
        let message = self.message.trim();
        match self.reason.as_str() {
            "SERVICE_DISABLED" => {
                let url = self.metadata["activationUrl"].as_str().unwrap_or("https://console.cloud.google.com/apis/library/bigquery.googleapis.com");
                format!("the BigQuery API is not enabled for this project: enable it at {url}, wait a few minutes and try again")
            }
            "BILLING_DISABLED" | "billingNotEnabled" => format!("billing is not enabled for this Google Cloud project: {message}"),
            "ACCESS_TOKEN_SCOPE_INSUFFICIENT" => {
                format!("the sign-in does not carry a BigQuery scope; run `gcloud auth application-default login` again ({message})")
            }
            // A script's earlier statements have run and were billed: only the refused one was not.
            "bytesBilledLimitExceeded" => format!("{message} (the connection's `max_bytes_billed` refused this statement, which was not billed)"),
            "accessDenied" => format!("permission denied: {message}"),
            reason if message.is_empty() => {
                format!("the server refused the request (HTTP {}{}{reason}) and sent no message", self.http, if reason.is_empty() { "" } else { ", " })
            }
            "" => message.to_owned(),
            reason => format!("{message} ({reason})"),
        }
    }
}

impl ApiError {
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

    pub(crate) fn not_found(&self) -> bool {
        self.server().is_some_and(|error| error.http == 404 || error.reason == "notFound")
    }

    /// `jobs.insert` found a job under the id it was given.
    pub(crate) fn duplicate(&self) -> bool {
        self.server().is_some_and(|error| error.http == 409)
    }

    /// The result is larger than one query may answer with.
    pub(crate) fn too_large(&self) -> bool {
        self.server().is_some_and(|error| matches!(error.reason.as_str(), "responseTooLarge" | "resourcesExceeded"))
    }

    /// The server says to try again (a read only: a write may have been taken).
    fn transient(&self) -> bool {
        self.server().is_some_and(|error| matches!(error.http, 429 | 500 | 502 | 503 | 504))
    }

    /// A write that failed this way may or may not have been taken.
    pub(crate) fn outcome_unknown(&self) -> bool {
        match self {
            Self::Server(error) => error.http >= 500 || error.http == 408,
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
        let retryable = self.transient()
            || self.server().is_some_and(|error| matches!(error.reason.as_str(), "rateLimitExceeded" | "backendError"))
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

/// Waits `pause`, unless cancelled first.
pub(crate) fn pause(pause: Duration, cancelled: &dyn Fn() -> bool) -> Result<(), ApiError> {
    let until = Instant::now() + pause;
    loop {
        if cancelled() {
            return Err(ApiError::Transport(Failure::Cancelled { sent: true }));
        }
        if Instant::now() >= until {
            return Ok(());
        }
        std::thread::sleep(POLL);
    }
}

/// Runs `request`, a read, again while the server says to try again.
pub(crate) fn retried<T>(cancelled: &dyn Fn() -> bool, request: impl Fn() -> Result<T, ApiError>) -> Result<T, ApiError> {
    let mut backoff = FIRST_BACKOFF;
    let mut attempt = 1;
    loop {
        match request() {
            Err(error) if error.transient() && attempt < ATTEMPTS => {
                pause(backoff, cancelled)?;
                backoff *= 2;
                attempt += 1;
            }
            result => return result,
        }
    }
}

pub(crate) struct Api {
    client: Client,
    /// `scheme://host[:port]/bigquery/v2/`.
    root: String,
    /// `projects/P/` of the connection's own project, where every job runs.
    own: String,
    pub(crate) project: String,
    /// Where jobs run, when the address says.
    pub(crate) location: Option<String>,
}

/// How a path of another project starts (see [`Api::datasets`]): no resource of a project is called that.
const ELSEWHERE: &str = "projects/";

impl Api {
    pub(crate) fn new(endpoint: &str, project: String, location: Option<String>, tokens: Option<TokenSource>) -> Self {
        let own = format!("{ELSEWHERE}{}/", segment(&project));
        Self { client: Client::new("bigquery", tokens), root: format!("{endpoint}/bigquery/v2/"), own, project, location }
    }

    fn refusal(&self, error: SendError) -> ApiError {
        match error {
            SendError::SignIn(sentence) => ApiError::SignIn(sentence),
            SendError::Transport(failure) => ApiError::Transport(failure),
            SendError::Rejected { status: 401, .. } if !self.client.signs_in() => {
                ApiError::SignIn("the server wants a sign-in: give a credential file with `credentials`".into())
            }
            SendError::Rejected { status, body } => ApiError::Server(Box::new(server_error(status, &body))),
        }
    }

    /// Signs in before a request that must not be left to a thread of its own while the token server is waited for.
    pub(crate) fn sign_in(&self, cancelled: &dyn Fn() -> bool) -> Result<(), ApiError> {
        self.client.sign_in(cancelled).map_err(|error| self.refusal(error))
    }

    /// The path of the datasets of `project`.
    pub(crate) fn datasets(&self, project: &str) -> String {
        match project == self.project {
            true => "datasets".into(),
            false => format!("{ELSEWHERE}{}/datasets", segment(project)),
        }
    }

    /// One request whose reply is one JSON document; `path` is under the connection's project, or one of [`Self::datasets`].
    pub(crate) fn send(
        &self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        idle: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Value, ApiError> {
        let own = if path.starts_with(ELSEWHERE) { "" } else { self.own.as_str() };
        let url = format!("{}{own}{path}", self.root);
        let mut reply = self.client.send(method, &url, body, idle, cancelled).map_err(|error| self.refusal(error))?;
        let text = reply.read_all(MAX_REPLY, cancelled).map_err(ApiError::Transport)?;
        serde_json::from_slice(&text).map_err(|_| ApiError::Protocol("the server's reply is not JSON".into()))
    }

    /// A GET, sent again while the server says to try again.
    pub(crate) fn read(&self, path: &str, idle: Duration, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
        retried(cancelled, || self.send("GET", path, None, idle, cancelled))
    }

    /// The `items` of every page of the list at `path`.
    pub(crate) fn list(
        &self,
        path: &str,
        parameters: &[(&str, Option<&str>)],
        items: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<Value>, ApiError> {
        let mut found = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut all = parameters.to_vec();
            all.push(("maxResults", Some("1000")));
            all.push(("pageToken", token.as_deref()));
            let mut reply = self.read(&with_query(path, &all), SHORT, cancelled)?;
            // A reply that is not an object has no items: indexing it to take them would panic.
            if let Some(Value::Array(page)) = reply.get_mut(items).map(Value::take) {
                found.extend(page);
            }
            let next = reply["nextPageToken"].as_str().filter(|next| !next.is_empty()).map(str::to_owned);
            if next.is_none() {
                return Ok(found);
            }
            if next == token {
                return Err(ApiError::Protocol("the server's list does not move on".into()));
            }
            token = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_name_stays_one_segment_of_the_path() {
        assert_eq!(segment("sales_2024"), "sales_2024");
        assert_eq!(segment("example.com:app"), "example.com:app");
        assert_eq!(segment("a/b?c#d e"), "a%2Fb%3Fc%23d%20e");
        assert_eq!((segment(".."), segment(".")), ("%2E%2E".into(), "%2E".into()));
        assert_eq!(with_query("jobs", &[("a", None), ("b", Some("x&y")), ("c", Some("1"))]), "jobs?b=x%26y&c=1");
    }

    #[test]
    fn a_refusal_says_what_to_do() {
        let reply = |reason: &str, message: &str| server_error(400, &json!({"error": {"code": 400, "message": message, "errors": [{"reason": reason}]}}));
        assert_eq!(reply("invalidQuery", "Syntax error").sentence(), "Syntax error (invalidQuery)");
        assert!(reply("bytesBilledLimitExceeded", "Query exceeded limit").sentence().contains("`max_bytes_billed`"));
        assert_eq!(reply("accessDenied", "no bigquery.tables.getData").sentence(), "permission denied: no bigquery.tables.getData");
        assert_eq!(server_error(503, &Value::Null).sentence(), "the server refused the request (HTTP 503) and sent no message");
        let disabled = server_error(403, &json!({"error": {"message": "m", "errors": [{"reason": "accessDenied"}], "details": [
            {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "SERVICE_DISABLED", "metadata": {"activationUrl": "https://enable.example"}}]}}));
        assert!(disabled.sentence().contains("enable it at https://enable.example"), "{}", disabled.sentence());
    }

    #[test]
    fn only_a_write_the_server_may_have_taken_is_unknown() {
        let server = |http| ApiError::Server(Box::new(ServerError { http, ..ServerError::default() }));
        for http in [500, 502, 503, 504, 408] {
            assert!(server(http).outcome_unknown(), "{http}");
        }
        for http in [400, 403, 404, 409, 429] {
            assert!(!server(http).outcome_unknown(), "{http}");
        }
        assert!(ApiError::Transport(Failure::NoReply(String::new())).outcome_unknown());
        assert!(!ApiError::Transport(Failure::NotSent(String::new())).outcome_unknown());
        assert!(!ApiError::Transport(Failure::Cancelled { sent: false }).outcome_unknown());
    }
}
