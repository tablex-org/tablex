//! The offline rig: `engine-gcloud`'s scripted server and sign-in server, the exported entry points, and a fake BigQuery
//! whose calls after connect are a test's to answer.

pub(crate) use engine_gcloud::testing::*;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

engine_gcloud::kit_harness!();

/// The path of the fake project.
pub(crate) const PROJECT: &str = "/bigquery/v2/projects/tablex-test";

/// What a connect asks for.
pub(crate) fn connect_reply(request: &Request) -> Option<Response> {
    let asked = request.path.strip_prefix(PROJECT)?;
    (request.method == "GET" && matches!(asked, "/datasets?maxResults=1" | "/datasets/demo"))
        .then(|| Response::json(200, json!({ "datasets": [] })))
}

/// One call after connect.
#[derive(Debug, Clone)]
pub(crate) struct Sent {
    /// `query` (`jobs.query`), `results` (`getQueryResults`), `insert`, `dry` (an insert with `dryRun`), `job`, `cancel`,
    /// `children` (`jobs.list`), else `GET` or `POST`.
    pub verb: &'static str,
    /// Under the project, with its query string; of another project, from its `projects/`.
    pub path: String,
    pub body: Value,
}

pub(crate) type Calls = Arc<Mutex<Vec<Sent>>>;

pub(crate) fn verbs(calls: &Calls) -> Vec<&'static str> {
    calls.lock().unwrap().iter().map(|call| call.verb).collect()
}

/// The `n`th call of `verb`.
pub(crate) fn sent(calls: &Calls, verb: &str, n: usize) -> Sent {
    let calls = calls.lock().unwrap();
    let found = calls.iter().filter(|call| call.verb == verb).nth(n);
    found.cloned().unwrap_or_else(|| panic!("no call {n} of {verb} in {:?}", calls.iter().map(|call| call.verb).collect::<Vec<_>>()))
}

fn verb(request: &Request, path: &str, body: &Value) -> &'static str {
    let resource = path.split('?').next().unwrap_or_default();
    match (request.method.as_str(), resource) {
        ("POST", "queries") => "query",
        ("GET", path) if path.starts_with("queries/") => "results",
        ("POST", "jobs") if body["configuration"]["dryRun"] == true => "dry",
        ("POST", "jobs") => "insert",
        ("GET", "jobs") => "children",
        ("POST", path) if path.ends_with("/cancel") => "cancel",
        ("GET", path) if path.starts_with("jobs/") => "job",
        ("GET", _) => "GET",
        _ => "POST",
    }
}

/// A fake project: `script(call, n)` answers each call after connect, `n` counting the calls of that verb from 0.
pub(crate) fn fake(script: impl Fn(&Sent, usize) -> Response + Send + Sync + 'static) -> (Server, Calls) {
    let calls = Calls::default();
    let seen = Arc::clone(&calls);
    let server = serve(move |request| {
        if let Some(reply) = connect_reply(request) {
            return reply;
        }
        let own = request.path.strip_prefix(PROJECT).map(|path| path.trim_start_matches('/'));
        let path = own.or_else(|| request.path.strip_prefix("/bigquery/v2/")).expect("a call of a project").to_owned();
        let body = request.json();
        let call = Sent { verb: verb(request, &path, &body), path, body };
        let number = {
            let mut calls = seen.lock().unwrap();
            let number = calls.iter().filter(|other| other.verb == call.verb).count();
            calls.push(call.clone());
            number
        };
        script(&call, number)
    });
    (server, calls)
}

/// A connection to [`fake`]`(script)`; `options` follow the address.
pub(crate) fn connect_with(
    options: &str,
    script: impl Fn(&Sent, usize) -> Response + Send + Sync + 'static,
) -> (Kit, Calls, Server) {
    let (server, calls) = fake(script);
    let kit = Kit::connect(&format!("bigquery://tablex-test/demo?endpoint={}{options}", server.url)).expect("connect");
    (kit, calls, server)
}

pub(crate) fn connect(script: impl Fn(&Sent, usize) -> Response + Send + Sync + 'static) -> (Kit, Calls, Server) {
    connect_with("", script)
}

pub(crate) fn ok(value: Value) -> Response {
    Response::json(200, value)
}

pub(crate) fn refused(status: u16, reason: &str, message: &str) -> Response {
    Response::json(status, json!({ "error": { "code": status, "message": message, "errors": [{ "reason": reason, "message": message }] } }))
}

/// A reply that stops before its end.
pub(crate) fn lost() -> Response {
    Response { status: 200, cut: true, ..Response::default() }
}

/// A server that says nothing.
pub(crate) fn silent() -> Response {
    Response { status: 200, hang: true, ..Response::default() }
}

/// `fields` of a schema, from `(name, type)`.
pub(crate) fn schema(columns: &[(&str, &str)]) -> Value {
    json!({ "fields": columns.iter().map(|(name, kind)| json!({ "name": name, "type": kind })).collect::<Vec<_>>() })
}

pub(crate) fn row(cells: &[Value]) -> Value {
    json!({ "f": cells.iter().map(|cell| json!({ "v": cell })).collect::<Vec<_>>() })
}

pub(crate) fn job_reference(id: &str) -> Value {
    json!({ "projectId": "tablex-test", "jobId": id, "location": "EU" })
}

/// A finished result of one `INT64` column `n` holding `numbers`.
pub(crate) fn numbers(numbers: &[u64]) -> Value {
    let rows: Vec<Value> = numbers.iter().map(|n| row(&[n.to_string().into()])).collect();
    json!({ "jobComplete": true, "jobReference": job_reference("j1"), "schema": schema(&[("n", "INTEGER")]), "rows": rows })
}

/// A `Job` that has ended, with `statistics.query`.
pub(crate) fn done(statistics: Value) -> Value {
    json!({ "jobReference": job_reference("w1"), "status": { "state": "DONE" }, "statistics": { "query": statistics } })
}

/// A `Job` that ended in `reason`.
pub(crate) fn failed(reason: &str, message: &str) -> Value {
    json!({ "jobReference": job_reference("w1"), "status": { "state": "DONE", "errorResult": { "reason": reason, "message": message } } })
}
