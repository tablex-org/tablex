//! The abi-v1 flat exports of the replication operations, for the hosts that load
//! this driver without the v2 kit (the Swift app): `dbengine_postgres_replication_*`.
//!
//! The dialect is the same `crate::replication` module the v2 exports serve; only
//! the shell differs. Where the v2 exports answer the kit's envelope
//! (`{"ok":true,"value":V}` / `{"ok":false,"error":{"code","message"}}`), these answer
//! the abi-v1 convention every other `dbengine_*` export uses — the payload itself on
//! success, `{"error": message}` on failure — so a host's existing response parsing
//! works unchanged; an error code travels in the message instead of a separate field.
//!
//! The signatures mirror the v2 exports parameter for parameter, so a host shares
//! its call sites across the two abis. Like the v2 exports each is panic-guarded.
//! The read-only operations (health, discovery) run their constant reads on the
//! connection's own database, each read on its own so a read the account may not
//! make is a note in the reply, never a failed check or scan.

use std::os::raw::c_char;

use engine_driver_api::replication::discover::{DiscoverReply, DiscoverRequest};
use engine_driver_api::{ReadError, TextRows};
use engine_ffi_util::{error_json, success_json};

use crate::db::postgres::PostgresConn;
use crate::replication::{checks, discover};
use crate::{c_string, postgres_conn, run_with_timeout};

fn parse_request<T: serde::de::DeserializeOwned>(request_json: *const c_char) -> Result<T, *mut c_char> {
    let text = match c_string(request_json, "request_json") {
        Ok(text) => text,
        Err(error) => return Err(error_json(&error)),
    };
    serde_json::from_str(&text).map_err(|error| error_json(&format!("the replication request did not parse: {error}")))
}

/// One constant replication read, as text rows or the read's own error (a failed
/// read is a note in the reply, never a failed check or scan).
async fn replication_read(conn: &PostgresConn, sql: &str) -> Result<TextRows, ReadError> {
    conn.replication_text_rows(sql).await.map_err(ReadError::from_server)
}

// ---- replication.health ---------------------------------------------------------------

fn health_impl(connection_id: u64) -> *mut c_char {
    let conn = match postgres_conn(connection_id) {
        Ok(conn) => conn,
        Err(error) => return error_json(&error),
    };
    match run_with_timeout(async move {
        // Every check is read on its own, so a read the account may not make is
        // a note in the health, never a failed check.
        let rows = checks::CheckRows {
            identity: replication_read(&conn, checks::IDENTITY_SQL).await,
            cluster: replication_read(&conn, checks::CLUSTER_SQL).await,
            subscriptions: replication_read(&conn, checks::SUBSCRIPTIONS_SQL).await,
            workers: replication_read(&conn, checks::WORKERS_SQL).await,
            errors: replication_read(&conn, checks::ERRORS_SQL).await,
            slots: replication_read(&conn, checks::SLOTS_SQL).await,
            origins: replication_read(&conn, checks::ORIGINS_SQL).await,
            sequences: replication_read(&conn, checks::SEQUENCES_SQL).await,
            publications: replication_read(&conn, checks::PUBLICATIONS_SQL).await,
            tables: replication_read(&conn, checks::TABLES_SQL).await,
        };
        checks::node_health(&rows)
    }) {
        Some(health) => success_json(&health),
        None => error_json("Operation timed out"),
    }
}

/// `replication.health`: the read-only health checks of this connection's own
/// database. The request is `{}` for now (reserved, as in the v2 export); the reply
/// is the `NodeHealth` wire form.
///
/// # Safety
/// `request_json` must be a valid NUL-terminated string (or null, which is ignored).
/// The returned string is owned by the driver and freed with `dbengine_free_string`.
#[no_mangle]
pub unsafe extern "C" fn dbengine_postgres_replication_health(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    let _ = request_json;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| health_impl(connection_id))) {
        Ok(response) => response,
        Err(_) => error_json("the driver panicked while reading health"),
    }
}

// ---- replication.discovery ------------------------------------------------------------

fn discover_impl(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    let request: DiscoverRequest = match parse_request(request_json) {
        Ok(request) => request,
        Err(reply) => return reply,
    };
    let conn = match postgres_conn(connection_id) {
        Ok(conn) => conn,
        Err(error) => return error_json(&error),
    };
    match run_with_timeout(async move {
        // Every read is on its own, so a read the account may not make (the
        // superuser-only conninfo, say) is a note in the reply, never a failed
        // scan; the fallback signals still have the slot names and addresses.
        let rows = discover::DiscoverRows {
            identity: replication_read(&conn, checks::IDENTITY_SQL).await,
            cluster: replication_read(&conn, checks::CLUSTER_SQL).await,
            subscriptions: replication_read(&conn, discover::SUBSCRIPTIONS_SQL).await,
            subscription_conninfo: replication_read(&conn, discover::SUBSCRIPTION_CONNINFO_SQL).await,
            senders: replication_read(&conn, discover::SENDERS_SQL).await,
            receivers: replication_read(&conn, discover::RECEIVERS_SQL).await,
            publications: replication_read(&conn, checks::PUBLICATIONS_SQL).await,
        };
        let mut notes = Vec::new();
        let snapshot = discover::snapshot(request.node, request.configured_host, request.configured_port, &rows, &mut notes);
        DiscoverReply { snapshot, notes }
    }) {
        Some(reply) => success_json(&reply),
        None => error_json("Operation timed out"),
    }
}

/// `replication.discovery`: the read-only discovery scan of this connection's own
/// database. The request is a `DiscoverRequest` (the node's identity and the
/// configured address the match signals use); the reply is the `DiscoverReply` wire
/// form — the node's snapshot with the upstream conninfo parsed, so the password
/// never leaves the driver, plus the notes of the reads that failed.
///
/// # Safety
/// `request_json` must be a valid NUL-terminated string (or null, which is answered
/// with an error envelope). The returned string is owned by the driver and freed
/// with `dbengine_free_string`.
#[no_mangle]
pub unsafe extern "C" fn dbengine_postgres_replication_discover(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| discover_impl(connection_id, request_json))) {
        Ok(response) => response,
        Err(_) => error_json("the driver panicked while scanning discovery"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(response: *mut c_char) -> serde_json::Value {
        assert!(!response.is_null(), "the export answers with a string");
        let reply = unsafe { std::ffi::CStr::from_ptr(response) }
            .to_str()
            .expect("the reply is UTF-8")
            .to_owned();
        unsafe { engine_ffi_util::free_string(response) };
        serde_json::from_str(&reply).expect("the reply is JSON")
    }

    #[test]
    fn a_null_request_is_an_error_envelope() {
        let reply = take(unsafe { dbengine_postgres_replication_discover(999, std::ptr::null()) });
        assert!(reply["error"].as_str().is_some_and(|message| !message.is_empty()), "{reply}");
    }

    #[test]
    fn a_bad_request_is_an_error_envelope() {
        let request = std::ffi::CString::new("not json").expect("no NUL");
        let reply = take(unsafe { dbengine_postgres_replication_discover(999, request.as_ptr()) });
        assert!(reply["error"].as_str().is_some_and(|message| message.contains("did not parse")), "{reply}");
    }

    #[test]
    fn an_unknown_connection_is_an_error_envelope() {
        // Health ignores its request; discovery parses it first, so it gets a valid
        // one to reach the connection check.
        let request = std::ffi::CString::new(r#"{"node":{"connection_id":"x","database":"db"}}"#).expect("no NUL");
        for response in [
            unsafe { dbengine_postgres_replication_health(999, std::ptr::null()) },
            unsafe { dbengine_postgres_replication_discover(999, request.as_ptr()) },
        ] {
            let reply = take(response);
            assert!(
                reply["error"].as_str().is_some_and(|message| message.contains("No PostgreSQL connection")),
                "{reply}"
            );
        }
    }

    /// Live test against a real PostgreSQL, through the same FFI the Swift app
    /// calls. `#[ignore]`d like the driver's other live tests: asking for it
    /// (`-- --ignored live_`) without TABLEX_TEST_PG_URI is an error, not a silent
    /// pass. Read-only: health and discovery never write.
    #[test]
    #[ignore]
    fn live_health_and_discover_through_the_abi_v1_ffi() {
        let uri = std::env::var("TABLEX_TEST_PG_URI").unwrap_or_else(|_| {
            panic!("set TABLEX_TEST_PG_URI (for example postgres://tablex:tablex@127.0.0.1:55432/tablex)")
        });
        let uri = std::ffi::CString::new(uri).expect("no NUL in the URI");
        let name = std::ffi::CString::new("abi-v1-live").expect("no NUL");

        // Connect through the abi-v1 export; the reply is the raw {"id": n} payload.
        let reply = take(unsafe { crate::dbengine_connect(uri.as_ptr(), name.as_ptr()) });
        let id = reply["id"].as_u64().unwrap_or_else(|| panic!("the connect failed: {reply}"));

        // Health: the identity read answers; a read the account may not make (the
        // superuser-only cluster id, say) is a note, not an error envelope.
        let health = take(unsafe { dbengine_postgres_replication_health(id, std::ptr::null()) });
        assert!(health.get("error").is_none(), "{health}");
        let database = health["identity"]["database"].as_str().expect("the identity database").to_owned();
        assert!(!database.is_empty(), "{health}");
        assert!(
            health["identity"]["version"].as_str().is_some_and(|version| version.contains("PostgreSQL")),
            "{health}"
        );

        // Discovery: the snapshot names the same node the health identified.
        let request = serde_json::json!({ "node": { "connection_id": "live", "database": database } });
        let request = std::ffi::CString::new(serde_json::to_string(&request).expect("the request serializes")).expect("no NUL");
        let discovery = take(unsafe { dbengine_postgres_replication_discover(id, request.as_ptr()) });
        assert!(discovery.get("error").is_none(), "{discovery}");
        assert_eq!(discovery["snapshot"]["node"]["database"].as_str(), Some(database.as_str()), "{discovery}");

        let disconnected = take(crate::dbengine_disconnect(id));
        assert!(disconnected.get("error").is_none(), "{disconnected}");
    }
}
