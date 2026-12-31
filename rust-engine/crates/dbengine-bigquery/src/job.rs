//! A query as a BigQuery job: started, waited for, cancelled, and, for a script, the jobs of its statements.
//!
//! * A read goes through `jobs.query` with a `requestId`, so it may be sent again.
//! * What may write goes through `jobs.insert` with a job id chosen here and is never sent again: when its reply is lost
//!   the job is looked up by that id, and only a job that cannot be found or read is "may or may not have run".
//! * A request that starts a job runs on a thread of its own: a cancelled caller returns at once, and that thread cancels
//!   the job once the server has said which it is.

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

    fn path(&self, collection: &str, more: &[(&str, Option<&str>)]) -> String {
        let mut parameters = vec![("location", self.location.as_deref())];
        parameters.extend_from_slice(more);
        with_query(&format!("{collection}/{}", segment(&self.id)), &parameters)
    }
}

/// Asks the server to stop `job`, and does not care what it says.
fn stop(api: &Api, job: &JobRef) {
    let started = Instant::now();
    let path = with_query(&format!("jobs/{}/cancel", segment(&job.id)), &[("location", job.location.as_deref())]);
    let _ = api.send("POST", &path, None, CANCEL_WAIT, &|| started.elapsed() > CANCEL_WAIT);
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
    let worker = std::thread::Builder::new()
        .name("dbengine-bigquery-job".into())
        .spawn(move || {
            let result = worker_api.send("POST", path, Some(&body), LONG, &|| false);
            if let Err(SendError(result)) = sender.send(result) {
                let running = result.ok().filter(|reply| reply["jobComplete"] != true && reply["status"]["state"] != "DONE");
                // The server's name for it says where it runs.
                if let Some(job) = running.as_ref().and_then(JobRef::of).or(known) {
                    stop(&worker_api, &job);
                }
            }
        })
        .map_err(|error| ApiError::Transport(Failure::NotSent(format!("cannot start a request thread: {error}"))))?;
    engine_gcloud::track(worker);
    loop {
        if cancelled() {
            return Err(ApiError::Transport(Failure::Cancelled { sent: true }));
        }
        match receiver.recv_timeout(POLL) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(ApiError::Transport(Failure::NoReply("the request failed".into()))),
        }
    }
}

/// The page of `job`'s result that `token` names (the first without one), waiting a while for the job to end.
fn page(api: &Api, job: &JobRef, token: Option<&str>, max: u64, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    let (max, wait) = (max.to_string(), WAIT_MS.to_string());
    let path = job.path(
        "queries",
        &[("timeoutMs", Some(&wait)), ("maxResults", Some(&max)), ("formatOptions.useInt64Timestamp", Some("true")), ("pageToken", token)],
    );
    api.read(&path, LONG, cancelled)
}

/// The first page of `job`'s result once it has one; `reply` is what is known so far. A cancel stops the job.
pub(crate) fn finished(
    api: &Arc<Api>,
    job: &JobRef,
    mut reply: Value,
    max: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Value, ApiError> {
    let mut wait = FIRST_POLL;
    while reply["jobComplete"] != true {
        let next = page(api, job, None, max, cancelled).and_then(|next| {
            // The server held the request; a server that does not is not asked without a pause.
            if next["jobComplete"] != true {
                pause(wait, cancelled)?;
                wait = MAX_POLL.min(wait * 2);
            }
            Ok(next)
        });
        reply = next.inspect_err(|error| {
            if error.cancelled() {
                cancel(api, job.clone());
            }
        })?;
    }
    Ok(reply)
}

/// The page after the one that gave `token`.
pub(crate) fn next_page(api: &Api, job: &JobRef, token: &str, max: u64, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    let reply = page(api, job, Some(token), max, cancelled)?;
    match reply["jobComplete"] == true {
        true => Ok(reply),
        false => Err(ApiError::Protocol("a finished job's result is no longer there".into())),
    }
}

/// Starts the read `query` (the fields of a `QueryRequest` that say what runs) and returns its job and first page.
pub(crate) fn read(api: &Arc<Api>, query: &Value, max: u64, cancelled: &dyn Fn() -> bool) -> Result<(JobRef, Value), ApiError> {
    let mut body = query.clone();
    body["requestId"] = engine_gcloud::unique_id().into();
    body["maxResults"] = max.into();
    body["timeoutMs"] = WAIT_MS.into();
    body["formatOptions"] = json!({ "useInt64Timestamp": true });
    if let Some(location) = &api.location {
        body["location"] = location.as_str().into();
    }
    let reply = retried(cancelled, || submit(api, "queries", body.clone(), None, cancelled))?;
    // Every query has a job unless asked otherwise.
    let job = JobRef::of(&reply).ok_or_else(|| ApiError::Protocol("the server named no job".into()))?;
    let reply = finished(api, &job, reply, max, cancelled)?;
    Ok((job, reply))
}

/// A job of `configuration` under an id of its own.
fn new_job(api: &Api, configuration: Value) -> (JobRef, Value) {
    let job = JobRef { id: format!("tablex_{}", engine_gcloud::unique_id()), location: api.location.clone() };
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
pub(crate) fn write(api: &Arc<Api>, query: Value, cancelled: &dyn Fn() -> bool) -> Result<Value, WriteError> {
    let (mut job, body) = new_job(api, json!({ "query": query }));
    let unknown = |job: &JobRef, error: ApiError| WriteError::Unknown {
        job: job.id.clone(),
        reason: match error.cancelled() {
            true => "stopped waiting and asked BigQuery to cancel it".into(),
            false => error.message(),
        },
    };
    let look = |job: &JobRef| api.read(&job.path("jobs", &[]), SHORT, cancelled);
    let mut state = match submit(api, "jobs", body, Some(job.clone()), cancelled) {
        Ok(state) => state,
        Err(error) if !error.outcome_unknown() => return Err(WriteError::NotRun(error)),
        // A cancel stops the job from the thread that sent it.
        Err(error) if error.cancelled() => return Err(unknown(&job, error)),
        // No answer: the job is there under its id, or nothing can be said.
        Err(error) => look(&job).map_err(|_| unknown(&job, error))?,
    };
    if let Some(named) = JobRef::of(&state) {
        job = named;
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

/// The jobs of the statements of the script `parent`, when it has any.
pub(crate) fn children(api: &Api, parent: &Value, cancelled: &dyn Fn() -> bool) -> Result<Vec<Value>, ApiError> {
    let statistics = &parent["statistics"];
    let any = statistics["numChildJobs"].as_str().and_then(|count| count.parse::<u64>().ok()).is_some_and(|count| count > 0);
    let Some(job) = JobRef::of(parent).filter(|_| any) else {
        return Ok(Vec::new());
    };
    let mut jobs = api.list("jobs", &[("parentJobId", Some(&job.id)), ("projection", Some("full"))], "jobs", cancelled)?;
    jobs.retain(|child| child["statistics"]["parentJobId"].as_str().is_none_or(|parent| parent == job.id));
    Ok(jobs)
}

/// The job of `job` itself.
pub(crate) fn get(api: &Api, job: &JobRef, cancelled: &dyn Fn() -> bool) -> Result<Value, ApiError> {
    api.read(&job.path("jobs", &[]), SHORT, cancelled)
}
