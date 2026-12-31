//! A query as a BigQuery job: started, waited for, cancelled, and, for a script, the jobs of its statements.
//!
//! * A read goes through `jobs.query` with a `requestId`, so it may be sent again.
//! * What may write goes through `jobs.insert` with a job id chosen here and is never sent again: when its reply is lost
//!   the job is looked up by that id, and only a job that cannot be found or read is "may or may not have run".
//! * A request that starts a job runs on a thread of its own: a cancelled caller returns at once, and that thread cancels
//!   the job once the server has said which it is. A shutdown of the driver ends those threads.
//! * A look at a job whose id is known is made again, for [`STATUS_PATIENCE`], when its reply is lost. A read that is then
//!   given up on has its job cancelled.

use crate::api::{pause, retried, segment, with_query, Api, ApiError, LONG, SHORT};
use engine_gcloud::{Failure, POLL};
use serde_json::{json, Value};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the server is asked to hold a request while the job runs.
const WAIT_MS: u64 = 10_000;
/// How long a `jobs.cancel` is waited for.
const CANCEL_WAIT: Duration = Duration::from_secs(10);
const FIRST_POLL: Duration = Duration::from_millis(100);
const MAX_POLL: Duration = Duration::from_secs(2);
/// How long a look at a job is tried again after replies that did not arrive.
const STATUS_PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JobRef {
    pub id: String,
    pub location: Option<String>,
}

impl JobRef {
    /// The `jobReference` of a reply.
    pub(crate) fn of(reply: &Value) -> Option<Self> {
        let reference = &reply["jobReference"];
        let id = reference["jobId"].as_str().filter(|id| !id.is_empty())?;
        Some(Self { id: id.to_owned(), location: reference["location"].as_str().map(str::to_owned) })
    }

    /// This job, placed where `other` says when it does not say itself.
    fn or_at(mut self, other: Option<&JobRef>) -> Self {
        self.location = self.location.or_else(|| other.and_then(|other| other.location.clone()));
        self
    }

    fn path(&self, collection: &str, more: &[(&str, Option<&str>)]) -> String {
        let mut parameters = vec![("location", self.location.as_deref())];
        parameters.extend_from_slice(more);
        with_query(&format!("{collection}/{}", segment(&self.id)), &parameters)
    }
}

/// Asks the server to stop `job`, and does not care what it says.
fn stop(api: &Api, job: &JobRef) {
    let started = Instant::now();
    let shut_down = engine_gcloud::shutdown_flag();
    let path = with_query(&format!("jobs/{}/cancel", segment(&job.id)), &[("location", job.location.as_deref())]);
    let _ = api.send("POST", &path, None, CANCEL_WAIT, &|| shut_down() || started.elapsed() > CANCEL_WAIT);
}

/// [`stop`] on a thread of its own: a cancel does not wait for the server.
pub(crate) fn cancel(api: &Arc<Api>, job: JobRef) {
    let api = Arc::clone(api);
    if let Ok(worker) = std::thread::Builder::new().name("dbengine-bigquery-cancel".into()).spawn(move || stop(&api, &job)) {
        engine_gcloud::track(worker);
    }
}

/// POSTs `body`, which starts a job (`known`, when its id was chosen here), and waits for the reply or a cancel.
fn submit(api: &Arc<Api>, path: &'static str, body: Value, known: Option<JobRef>, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    // Signed in here: a cancel while the token server is waited for sends nothing.
    api.sign_in(cancelled)?;
    if cancelled() {
        return Err(ApiError::Transport(Failure::Cancelled { sent: false }));
    }
    // No buffer: a reply nobody takes is given back, and its job is then stopped.
    let (sender, receiver) = sync_channel(0);
    let worker_api = Arc::clone(api);
    // Taken here: a shutdown before the thread runs stops it too.
    let shut_down = engine_gcloud::shutdown_flag();
    let worker = std::thread::Builder::new()
        .name("dbengine-bigquery-job".into())
        .spawn(move || {
            let result = worker_api.send("POST", path, Some(&body), LONG, &shut_down);
            if let Err(SendError(result)) = sender.send(result) {
                let running = result.ok().filter(|reply| reply["jobComplete"] != true && reply["status"]["state"] != "DONE");
                let named = running.as_ref().and_then(JobRef::of).map(|job| job.or_at(known.as_ref()));
                if let Some(job) = named.or(known) {
                    stop(&worker_api, &job);
                }
            }
        })
        .map_err(|error| ApiError::Transport(Failure::NotSent(format!("cannot start a request thread: {error}"))))?;
    engine_gcloud::track(worker);
    loop {
        match receiver.recv_timeout(POLL) {
            // A reply that is here is taken, cancelled or not: it says what happened.
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) if cancelled() => return Err(ApiError::Transport(Failure::Cancelled { sent: true })),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(ApiError::Transport(Failure::NoReply("the request failed".into()))),
        }
    }
}

/// A GET about a job whose id is known.
fn status(api: &Api, path: &str, idle: Duration, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    let started = Instant::now();
    let mut wait = FIRST_POLL;
    loop {
        match api.read(path, idle, cancelled) {
            Err(ApiError::Transport(Failure::NoReply(_) | Failure::NotSent(_))) if started.elapsed() < STATUS_PATIENCE => {
                pause(wait, cancelled)?;
                wait = MAX_POLL.min(wait * 2);
            }
            result => return result,
        }
    }
}

/// Where in a result a page starts.
#[derive(Clone, Copy)]
enum At<'a> {
    Start,
    /// The row of this number, from 0.
    Row(u64),
    /// The `pageToken` of the page before.
    Token(&'a str),
}

/// A page of `job`'s result, waiting a while for the job to end.
fn page(api: &Api, job: &JobRef, from: At<'_>, max: u64, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    let (max, wait) = (max.to_string(), WAIT_MS.to_string());
    let (row, token) = match from {
        At::Start => (None, None),
        At::Row(row) => (Some(row.to_string()), None),
        At::Token(token) => (None, Some(token)),
    };
    let path = job.path(
        "queries",
        &[
            ("timeoutMs", Some(&wait)),
            ("maxResults", Some(&max)),
            ("formatOptions.useInt64Timestamp", Some("true")),
            ("startIndex", row.as_deref()),
            ("pageToken", token),
        ],
    );
    status(api, &path, LONG, cancelled)
}

/// The first page of `job`'s result once it has one; `reply` is what is known so far. A read given up on, by a cancel or
/// because the server cannot be asked any more, has its job cancelled.
pub(crate) fn finished(
    api: &Arc<Api>,
    job: &JobRef,
    mut reply: Value,
    max: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, ApiError> {
    let mut wait = FIRST_POLL;
    while reply["jobComplete"] != true {
        let next = page(api, job, At::Start, max, cancelled).and_then(|next| {
            // The server held the request; a server that does not is not asked without a pause.
            if next["jobComplete"] != true {
                pause(wait, cancelled)?;
                wait = MAX_POLL.min(wait * 2);
            }
            Ok(next)
        });
        reply = next.inspect_err(|error| {
            // An answer about the job itself (it failed) is not one to stop it for.
            let answered = error.server().is_some_and(|server| server.http < 500 && server.http != 429);
            if !answered {
                cancel(api, job.clone());
            }
        })?;
    }
    Ok(reply)
}

fn whole(reply: Value) -> Result<Value, ApiError> {
    match reply["jobComplete"] == true {
        true => Ok(reply),
        false => Err(ApiError::Protocol("a finished job's result is no longer there".into())),
    }
}

/// The page after the one that gave `token`.
pub(crate) fn next_page(api: &Api, job: &JobRef, token: &str, max: u64, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    page(api, job, At::Token(token), max, cancelled).and_then(whole)
}

/// The page of a finished job's result that starts at row `row`: nothing before it is sent.
pub(crate) fn page_at(api: &Api, job: &JobRef, row: u64, max: u64, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    page(api, job, At::Row(row), max, cancelled).and_then(whole)
}

/// Where a job of `query` runs, when the address says. Data of another project is where that project put it, so BigQuery
/// places a query about it by what it names.
fn place(api: &Api, query: &Value) -> Option<String> {
    api.location.clone().filter(|_| query["connectionProperties"].is_null())
}

/// Starts the read `query` (the fields of a `QueryRequest` that say what runs) and returns its job and first page.
pub(crate) fn read(api: &Arc<Api>, query: &Value, max: u64, cancelled: &dyn Fn() -> bool) -> Result<(JobRef, Value), ApiError> {
    let mut body = query.clone();
    body["requestId"] = engine_gcloud::unique_id().into();
    body["maxResults"] = max.into();
    body["timeoutMs"] = WAIT_MS.into();
    body["formatOptions"] = json!({ "useInt64Timestamp": true });
    if let Some(location) = place(api, query) {
        body["location"] = location.into();
    }
    let reply = retried(cancelled, || submit(api, "queries", body.clone(), None, cancelled))?;
    // Every query has a job unless asked otherwise.
    let job = JobRef::of(&reply).ok_or_else(|| ApiError::Protocol("the server named no job".into()))?;
    let reply = finished(api, &job, reply, max, cancelled)?;
    Ok((job, reply))
}

/// A job of `configuration` under an id of its own.
fn new_job(api: &Api, configuration: Value) -> (JobRef, Value) {
    let job = JobRef { id: format!("tablex_{}", engine_gcloud::unique_id()), location: place(api, &configuration["query"]) };
    let mut reference = json!({ "projectId": api.project, "jobId": job.id });
    if let Some(location) = &job.location {
        reference["location"] = location.as_str().into();
    }
    (job, json!({ "jobReference": reference, "configuration": configuration }))
}

/// What `query` would read and what kind of statement it is, without running it.
pub(crate) fn dry_run(api: &Arc<Api>, query: &Value, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    let mut query = query.clone();
    // A limit on billed bytes must not hide the number it is checked against: nothing is billed here.
    if let Some(fields) = query.as_object_mut() {
        fields.remove("maximumBytesBilled");
    }
    let (_, body) = new_job(api, json!({ "dryRun": true, "query": query }));
    let reply = retried(cancelled, || api.send("POST", "jobs", Some(&body), SHORT, cancelled))?;
    match &reply["status"]["errorResult"] {
        Value::Null => Ok(reply),
        error => Err(ApiError::Server(Box::new(crate::api::job_error(error)))),
    }
}

/// Why a write has no finished job to show.
#[derive(Debug)]
pub(crate) enum WriteError {
    /// The server did not take it: nothing ran.
    NotRun(ApiError),
    /// It was sent, and may or may not have run.
    Unknown { job: String, reason: String },
}

/// Runs `query` (a `JobConfigurationQuery`), which may write, once, and returns its `Job` when it has ended
/// (successfully or not: see `status.errorResult`).
///
/// `location` is where the data it names lives, for the lookups when the address names no place and no reply does.
pub(crate) fn write(
    api: &Arc<Api>,
    query: Value,
    location: Option<String>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, WriteError> {
    let (mut job, body) = new_job(api, json!({ "query": query }));
    // Not in the request: the server places a job by what it names.
    job.location = job.location.or(location);
    let unknown = |job: &JobRef, error: ApiError| WriteError::Unknown {
        job: job.id.clone(),
        reason: match error.cancelled() {
            true => "stopped waiting and asked BigQuery to cancel it".into(),
            false => error.message(),
        },
    };
    let look = |job: &JobRef| status(api, &job.path("jobs", &[]), SHORT, cancelled);
    let mut state = match submit(api, "jobs", body, Some(job.clone()), cancelled) {
        Ok(state) => state,
        // A job of this id is there already (something on the way sent the request twice): it is looked up.
        Err(error) if !error.outcome_unknown() && !error.duplicate() => return Err(WriteError::NotRun(error)),
        // A cancel stops the job from the thread that sent it.
        Err(error) if error.cancelled() => return Err(unknown(&job, error)),
        // No answer: the job is there under its id, or nothing can be said.
        Err(error) => look(&job).map_err(|_| unknown(&job, error))?,
    };
    if let Some(named) = JobRef::of(&state) {
        job = named.or_at(Some(&job));
    }
    let mut wait = FIRST_POLL;
    while state["status"]["state"] != "DONE" {
        state = pause(wait, cancelled).and_then(|()| look(&job)).map_err(|error| {
            if error.cancelled() {
                cancel(api, job.clone());
            }
            unknown(&job, error)
        })?;
        wait = MAX_POLL.min(wait * 2);
    }
    Ok(state)
}

/// The jobs of the statements of the script `parent`, when it has any, in the order they ran.
pub(crate) fn children(api: &Api, parent: &Value, cancelled: &dyn Fn() -> bool) -> Result<Vec<Value>, ApiError> {
    let statistics = &parent["statistics"];
    let any = statistics["numChildJobs"].as_str().and_then(|count| count.parse::<u64>().ok()).is_some_and(|count| count > 0);
    let Some(job) = JobRef::of(parent).filter(|_| any) else {
        return Ok(Vec::new());
    };
    let mut jobs = api.list("jobs", &[("parentJobId", Some(&job.id)), ("projection", Some("full"))], "jobs", cancelled)?;
    jobs.retain(|child| child["statistics"]["parentJobId"].as_str().is_none_or(|parent| parent == job.id));
    // Statements of one millisecond are told apart by the number their job's id ends in.
    let number = |text: &Value| text.as_str().and_then(|text| text.parse::<u64>().ok()).unwrap_or(0);
    jobs.sort_by_key(|child| {
        let index = child["jobReference"]["jobId"].as_str().and_then(|id| id.rsplit('_').next());
        (number(&child["statistics"]["creationTime"]), index.and_then(|index| index.parse::<u64>().ok()))
    });
    Ok(jobs)
}

/// The job of `job` itself.
pub(crate) fn get(api: &Api, job: &JobRef, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    status(api, &job.path("jobs", &[]), SHORT, cancelled)
}
