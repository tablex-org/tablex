//! `replication.health` and `replication.discovery`, served by the driver behind
//! the C API: `dbengine_postgres_replication_health` and
//! `dbengine_postgres_replication_discover`, capabilities `replication.health` and
//! `replication.discovery`.
//!
//! Both are per-connection and read-only: the driver runs the constant reads on the
//! connection and answers the parsed model (`NodeHealth`, `DiscoverReply`), so the
//! dialect's SQL lives here and the upstream conninfo's password never leaves the
//! driver. The dialect lives in `crate::replication`, feature-independent so the
//! abi-v1 exports can serve from it too; the wire types live in `engine-driver-api`.
//!
//! Envelope, as every optional host call expects: `{"ok":true,"value":V}`,
//! or `{"ok":false,"error":{"code","message"}}` with code `replication.bad_request`
//! (the request did not parse) or the read's own code.

use std::ffi::c_char;

use engine_ffi_util::string_to_c_ptr;

fn ok(value: serde_json::Value) -> *mut c_char {
    string_to_c_ptr(serde_json::json!({ "ok": true, "value": value }).to_string())
}

fn err(code: &str, message: impl Into<String>) -> *mut c_char {
    string_to_c_ptr(serde_json::json!({
        "ok": false,
        "error": { "code": code, "message": message.into() },
    })
    .to_string())
}

fn parse_request<T: serde::de::DeserializeOwned>(request_json: *const c_char) -> Result<T, *mut c_char> {
    // SAFETY: the host passes a valid, NUL-terminated request string that outlives
    // the call; a null pointer is a bad request, not a crash.
    let request = unsafe {
        if request_json.is_null() {
            return Err(err("replication.bad_request", "request_json is null"));
        }
        match std::ffi::CStr::from_ptr(request_json).to_str() {
            Ok(text) => text,
            Err(error) => return Err(err("replication.bad_request", error.to_string())),
        }
    };
    serde_json::from_str(request).map_err(|error| err("replication.bad_request", error.to_string()))
}

// ---- replication.health (capability `replication.health`) ---------------------------

/// Runs one constant replication read on the connection, as text rows or the
/// read's own error (a failed read is a note in the reply, never a failed check
/// or scan).
async fn replication_read(
    connection: &super::connection::PgConnection,
    sql: &str,
) -> Result<engine_driver_kit::api::TextRows, engine_driver_kit::api::ReadError> {
    connection
        .inner
        .replication_text_rows(sql)
        .await
        .map_err(engine_driver_kit::api::ReadError::Failed)
}

fn health_impl(connection_id: u64) -> *mut c_char {
    use crate::replication::checks;
    let result = crate::__ENGINE_DRIVER_KIT.with_connection(connection_id, "query.not_connected", |connection| {
        let health = super::runtime::block_on(async {
            // Every check is read on its own, so a read the account may not make is
            // a note in the health, never a failed check.
            let rows = checks::CheckRows {
                identity: replication_read(connection, checks::IDENTITY_SQL).await,
                cluster: replication_read(connection, checks::CLUSTER_SQL).await,
                subscriptions: replication_read(connection, checks::SUBSCRIPTIONS_SQL).await,
                workers: replication_read(connection, checks::WORKERS_SQL).await,
                errors: replication_read(connection, checks::ERRORS_SQL).await,
                slots: replication_read(connection, checks::SLOTS_SQL).await,
                origins: replication_read(connection, checks::ORIGINS_SQL).await,
                sequences: replication_read(connection, checks::SEQUENCES_SQL).await,
                publications: replication_read(connection, checks::PUBLICATIONS_SQL).await,
                tables: replication_read(connection, checks::TABLES_SQL).await,
            };
            checks::node_health(&rows)
        });
        match health {
            Ok(health) => Ok(health),
            Err(message) => Err(engine_driver_kit::BackendError::with_code("replication.internal", message)),
        }
    });
    match result {
        Ok(health) => ok(serde_json::json!(health)),
        Err(error) => err(&error.code, error.message),
    }
}

/// `replication.health`: the read-only health checks of this connection's own
/// database, served by the driver. The request is `{}` for now (reserved); the reply
/// value is the `NodeHealth` wire form of `engine-driver-api::replication::checks`. Like the
/// kit's own entry points this is panic-guarded; unlike them it registers no
/// operation, so `dbengine_cancel_operation` does not interrupt these constant reads.
///
/// # Safety
/// `request_json` must be a valid NUL-terminated string (or null, which is ignored).
/// The returned string is owned by the driver and freed with `dbengine_free_string`.
#[no_mangle]
pub unsafe extern "C" fn dbengine_postgres_replication_health(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    let _ = request_json;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| health_impl(connection_id))) {
        Ok(response) => response,
        Err(_) => err("replication.internal", "the driver panicked while reading health"),
    }
}

// ---- replication.discovery (capability `replication.discovery`) ---------------------

fn discover_impl(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    use crate::replication::checks;
    use crate::replication::discover;
    use engine_driver_kit::api::replication::discover::{DiscoverReply, DiscoverRequest};
    let request: DiscoverRequest = match parse_request(request_json) {
        Ok(request) => request,
        Err(reply) => return reply,
    };
    let result = crate::__ENGINE_DRIVER_KIT.with_connection(connection_id, "query.not_connected", |connection| {
        let reply = super::runtime::block_on(async {
            // Every read is on its own, so a read the account may not make (the
            // superuser-only conninfo, say) is a note in the reply, never a failed
            // scan; the fallback signals still have the slot names and addresses.
            let rows = discover::DiscoverRows {
                identity: replication_read(connection, checks::IDENTITY_SQL).await,
                cluster: replication_read(connection, checks::CLUSTER_SQL).await,
                subscriptions: replication_read(connection, discover::SUBSCRIPTIONS_SQL).await,
                subscription_conninfo: replication_read(connection, discover::SUBSCRIPTION_CONNINFO_SQL).await,
                senders: replication_read(connection, discover::SENDERS_SQL).await,
                receivers: replication_read(connection, discover::RECEIVERS_SQL).await,
                publications: replication_read(connection, checks::PUBLICATIONS_SQL).await,
            };
            let mut notes = Vec::new();
            let snapshot = discover::snapshot(
                request.node.clone(),
                request.configured_host.clone(),
                request.configured_port,
                &rows,
                &mut notes,
            );
            DiscoverReply { snapshot, notes }
        });
        match reply {
            Ok(reply) => Ok(reply),
            Err(message) => Err(engine_driver_kit::BackendError::with_code("replication.internal", message)),
        }
    });
    match result {
        Ok(reply) => ok(serde_json::json!(reply)),
        Err(error) => err(&error.code, error.message),
    }
}

/// `replication.discovery`: the read-only discovery scan of this connection's own
/// database, served by the driver. The request is a `DiscoverRequest` (the node's
/// identity and the configured address the match signals use); the reply value is
/// the `DiscoverReply` wire form of `engine-driver-api::replication::discover` — the node's
/// snapshot with the upstream conninfo parsed, so the password never leaves the
/// driver, plus the notes of the reads that failed. Like the kit's own entry
/// points this is panic-guarded; unlike them it registers no operation, so
/// `dbengine_cancel_operation` does not interrupt these constant reads.
///
/// # Safety
/// `request_json` must be a valid NUL-terminated string (or null, which is answered
/// with a bad-request envelope). The returned string is owned by the driver and
/// freed with `dbengine_free_string`.
#[no_mangle]
pub unsafe extern "C" fn dbengine_postgres_replication_discover(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| discover_impl(connection_id, request_json))) {
        Ok(response) => response,
        Err(_) => err("replication.internal", "the driver panicked while scanning discovery"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_connection_is_an_error_envelope() {
        let request = std::ffi::CString::new("{}").expect("no NUL");
        let response = unsafe { dbengine_postgres_replication_health(999, request.as_ptr()) };
        assert!(!response.is_null());
        let text = unsafe { std::ffi::CStr::from_ptr(response) }.to_str().unwrap().to_owned();
        unsafe { engine_ffi_util::free_string(response) };
        let reply: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "query.not_connected", "{reply}");
    }

    fn call_discover(connection_id: u64, text: &str) -> serde_json::Value {
        let request = std::ffi::CString::new(text).expect("no NUL in the request");
        let response = unsafe { dbengine_postgres_replication_discover(connection_id, request.as_ptr()) };
        assert!(!response.is_null(), "the export answers with a string");
        let reply = unsafe { std::ffi::CStr::from_ptr(response) }
            .to_str()
            .expect("the reply is UTF-8")
            .to_owned();
        unsafe { engine_ffi_util::free_string(response) };
        serde_json::from_str(&reply).expect("the reply is JSON")
    }

    #[test]
    fn discovery_an_unknown_connection_is_an_error_envelope() {
        let reply = call_discover(999, "{}");
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "query.not_connected", "{reply}");
    }

    #[test]
    fn discovery_a_bad_request_is_an_error_envelope_not_a_crash() {
        let reply = call_discover(999, "not json");
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "replication.bad_request", "{reply}");
        let response = unsafe { dbengine_postgres_replication_discover(999, std::ptr::null()) };
        assert!(!response.is_null());
        let text = unsafe { std::ffi::CStr::from_ptr(response) }.to_str().unwrap().to_owned();
        unsafe { engine_ffi_util::free_string(response) };
        let reply: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["error"]["code"], "replication.bad_request", "{reply}");
    }
}
