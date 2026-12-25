//! Schema changes: `PATCH …/ddl` starts a long-running operation, which is polled until it is done.
//!
//! One statement is one operation, so that what a script's error says about each of its statements is
//! true. A cancel only ends the wait: the change goes on on the server.

use crate::api::{server_error, Api, ApiError, Area, SHORT};
use crate::http::POLL;
use engine_driver_kit::BackendError;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const FIRST_POLL: Duration = Duration::from_millis(100);
const MAX_POLL: Duration = Duration::from_secs(2);
/// Failed looks at the operation, in a row, before its result is given up on.
const POLL_FAILURES: u32 = 10;

fn unknown(message: String) -> BackendError {
    BackendError::with_code("query.commit_unknown", message)
}

pub(crate) fn apply(api: &Api, statement: &str, cancelled: &dyn Fn() -> bool) -> Result<(), BackendError> {
    let path = format!("{}/ddl", api.database);
    let mut operation = api
        .call("PATCH", &path, Some(&json!({ "statements": [statement] })), SHORT, cancelled)
        .map_err(|error| match error.outcome_unknown() {
            true if error.cancelled() => {
                Area::Query.error("cancelled", "stopped waiting; the schema change may have been started, and then goes on on the server")
            }
            true => unknown(format!("the schema change may have been started: {}", error.message())),
            false => error.into_backend(Area::Query),
        })?;
    let name = operation["name"]
        .as_str()
        .filter(|name| name.starts_with(&format!("{}/operations/", api.database)))
        .ok_or_else(|| unknown("the schema change may have been started: the server named no operation".into()))?
        .to_owned();
    let started = |how: &str| format!("{how}; the schema change goes on on the server (operation {name})");
    let (mut wait, mut failures) = (FIRST_POLL, 0);
    loop {
        if operation["done"].as_bool() == Some(true) {
            return match operation.get("error") {
                None | Some(Value::Null) => Ok(()),
                Some(error) => Err(Area::Query.error("failed", ApiError::Server(Box::new(server_error(200, error))).message())),
            };
        }
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if cancelled() {
                return Err(Area::Query.error("cancelled", started("stopped waiting")));
            }
            std::thread::sleep(POLL);
        }
        wait = MAX_POLL.min(wait * 2);
        match api.call("GET", &name, None, SHORT, cancelled) {
            Ok(next) => (operation, failures) = (next, 0),
            Err(error) if error.cancelled() => return Err(Area::Query.error("cancelled", started("stopped waiting"))),
            Err(error) => {
                failures += 1;
                if failures >= POLL_FAILURES || !error.outcome_unknown() {
                    return Err(unknown(started(&format!("its result could not be read ({})", error.message()))));
                }
            }
        }
    }
}
