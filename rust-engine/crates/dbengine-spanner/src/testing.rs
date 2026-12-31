//! The offline rig: `engine-gcloud`'s scripted server and sign-in server, the exported entry points, and a fake Spanner.

pub(crate) use engine_gcloud::testing::*;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};

engine_gcloud::kit_harness!();

/// A Spanner that knows one database and makes sessions, numbered from 1.
pub(crate) fn fake_spanner(dialect: &'static str) -> impl Fn(&Request) -> Response + Send + Sync + 'static {
    let sessions = AtomicU64::new(0);
    move |request| {
        let database = "/v1/projects/tablex-test/instances/dev/databases/db";
        if request.method == "GET" && request.path == database {
            return Response::json(200, json!({ "name": &database[4..], "state": "READY", "databaseDialect": dialect }));
        }
        if request.method == "POST" && request.path == format!("{database}/sessions") {
            let number = sessions.fetch_add(1, Ordering::Relaxed) + 1;
            return Response::json(200, json!({ "name": format!("{}/sessions/s{number}", &database[4..]), "multiplexed": true }));
        }
        Response::json(404, json!({ "error": { "code": 404, "status": "NOT_FOUND", "message": format!("Database not found: {}", request.path) } }))
    }
}
