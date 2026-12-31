//! `replication.health` and `replication.discovery`, served by the driver behind the
//! C API exports `dbengine_postgres_replication_health` and
//! `dbengine_postgres_replication_discover`.
//!
//! Both operations are per-connection and read-only. Every request carries the
//! host-allocated operation_id; the scan runs on the metadata connection under one
//! catalog timeout and arms that connection's cancel token, so host cancellation
//! interrupts the read in flight. Expected SQL failures stay in their row result and
//! become notes; timeout and cancellation are operation errors, never a healthy empty
//! reply.
//!
//! Envelope, as every optional host call expects: {"ok":true,"value":V}, or
//! {"ok":false,"error":{"code","message"}} with code replication.bad_request,
//! replication.not_connected, replication.cancelled, replication.failed, or the read's
//! own code.

use std::ffi::c_char;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::db::postgres::replication_text_rows;
use engine_driver_kit::api::replication::discover::{DiscoverReply, DiscoverRequest};
use engine_driver_kit::api::{OperationId, ReadError, TextRows};
use engine_driver_kit::{BackendError, OperationGuard};
use engine_ffi_util::string_to_c_ptr;

use super::connection::{ArmedCancel, PgConnection, CANCEL_GRACE, CATALOG_TIMEOUT};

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

#[derive(serde::Deserialize)]
struct HealthRequest {
    operation_id: OperationId,
    /// The database the caller asked to check; empty keeps the connection default.
    #[serde(default)]
    database: String,
}

#[derive(serde::Deserialize)]
struct DiscoverOperationRequest {
    operation_id: OperationId,
    #[serde(flatten)]
    request: DiscoverRequest,
}

/// One constant read. The outer error is fatal (cancellation); the inner one is an
/// expected read failure that the health parser turns into a note.
async fn replication_read(
    client: &tokio_postgres::Client,
    cancel: &ArmedCancel,
    sql: &str,
) -> Result<Result<TextRows, ReadError>, BackendError> {
    cancel.check("replication")?;
    Ok(replication_text_rows(client, sql).await.map_err(ReadError::Failed))
}

type ScanFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, BackendError>> + 'a>>;

#[derive(Clone, Copy)]
struct ScanLimits {
    timeout: Duration,
    cancel_grace: Duration,
}

const PRODUCTION_LIMITS: ScanLimits = ScanLimits {
    timeout: CATALOG_TIMEOUT,
    cancel_grace: CANCEL_GRACE,
};

/// Runs one scan on the metadata connection under a single timeout and one armed
/// cancel token. Expected read failures stay inside `scan`; only fatal operation
/// errors cross this boundary. The cancel flag is checked after the call too, since
/// it can arrive during the last read.
fn metadata_scan<T>(
    connection: &PgConnection,
    operation_id: OperationId,
    database: String,
    cancel_requested: &dyn Fn() -> bool,
    what: &'static str,
    limits: ScanLimits,
    scan: impl for<'a> FnOnce(&'a tokio_postgres::Client, &'a ArmedCancel, &'a str) -> ScanFuture<'a, T>,
) -> Result<T, BackendError> {
    let result = connection.with_metadata_within(
        limits.timeout,
        "replication",
        what,
        |_| false,
        move |meta| async move {
            let client = meta.v2_client(&database).await?;
            let armed = connection.cancel.arm(operation_id, client.cancel_token());
            if cancel_requested() {
                return Err(super::query::cancelled("replication").message);
            }
            match armed.watch_within(limits.cancel_grace, scan(client.as_ref(), &armed, &database)).await {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(error)) => Err(error.message),
                Err(_) => Err(format!(
                    "{what} cancel was not acknowledged; the metadata connection was dropped"
                )),
            }
        },
    );
    if cancel_requested() {
        return Err(super::query::cancelled("replication"));
    }
    result.map_err(|error| {
        if error.code.is_some() {
            error
        } else {
            BackendError::with_code("replication.failed", error.message)
        }
    })
}

// ---- replication.health (capability `replication.health`) ---------------------------

fn health_impl(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    use crate::replication::checks;

    let request: HealthRequest = match parse_request(request_json) {
        Ok(request) => request,
        Err(reply) => return reply,
    };
    let operation_id = request.operation_id;
    let database = request.database;
    let result = crate::__ENGINE_DRIVER_KIT.with_operation(
        connection_id,
        operation_id,
        "replication.failed",
        "replication.not_connected",
        "replication.cancelled",
        move |connection: &PgConnection, operation: &mut OperationGuard<'_>| {
            let active = operation.activate(())?;
            metadata_scan(
                connection,
                active.operation_id(),
                database,
                &|| active.cancel_requested(),
                "replication health",
                PRODUCTION_LIMITS,
                |client, armed, database| Box::pin(async move {
                    let identity = replication_read(client, armed, checks::IDENTITY_SQL).await?;
                    if let Err(message) = checks::validate_requested_database(&identity, database) {
                        return Err(BackendError::with_code("replication.failed", message));
                    }
                    let cluster = replication_read(client, armed, checks::CLUSTER_SQL).await?;
                    let subscriptions = replication_read(client, armed, checks::SUBSCRIPTIONS_SQL).await?;
                    let workers = replication_read(client, armed, checks::WORKERS_SQL).await?;
                    let slots = replication_read(client, armed, checks::SLOTS_SQL).await?;
                    let publications = replication_read(client, armed, checks::PUBLICATIONS_SQL).await?;
                    // PG14 has no pg_stat_subscription_stats. Do not issue a
                    // doomed read there; an unexpected failure on 15+ is essential.
                    let errors = if checks::error_counters_supported(&identity) {
                        replication_read(client, armed, checks::ERRORS_SQL).await?
                    } else {
                        Ok(Vec::new())
                    };
                    let rows = checks::CheckRows {
                        identity,
                        cluster,
                        subscriptions,
                        workers,
                        errors,
                        slots,
                        publications,
                    };
                    Ok(checks::node_health(&rows))
                }),
            )
        },
    );
    match result {
        Ok(health) => ok(serde_json::json!(health)),
        Err(error) => err(&error.code, error.message),
    }
}

/// `replication.health`: the read-only health checks of the requested database.
/// The request is `{"operation_id":N,"database":"shop"}`; an omitted or empty
/// database keeps the connection default. The reply value is the `NodeHealth`
/// wire form of `engine-driver-api::replication::checks`.
///
/// # Safety
/// `request_json` must be a valid NUL-terminated string. The returned string is owned
/// by the driver and freed with `dbengine_free_string`.
#[no_mangle]
pub unsafe extern "C" fn dbengine_postgres_replication_health(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| health_impl(connection_id, request_json))) {
        Ok(response) => response,
        Err(_) => err("replication.internal", "the driver panicked while reading health"),
    }
}

// ---- replication.discovery (capability `replication.discovery`) ---------------------

fn discover_impl(connection_id: u64, request_json: *const c_char) -> *mut c_char {
    use crate::replication::checks;
    use crate::replication::discover;

    let request: DiscoverOperationRequest = match parse_request(request_json) {
        Ok(request) => request,
        Err(reply) => return reply,
    };
    let operation_id = request.operation_id;
    let request = request.request;
    let database = request.node.database.clone();
    let result = crate::__ENGINE_DRIVER_KIT.with_operation(
        connection_id,
        operation_id,
        "replication.failed",
        "replication.not_connected",
        "replication.cancelled",
        move |connection: &PgConnection, operation: &mut OperationGuard<'_>| {
            let active = operation.activate(())?;
            metadata_scan(
                connection,
                active.operation_id(),
                database,
                &|| active.cancel_requested(),
                "replication discovery",
                PRODUCTION_LIMITS,
                |client, armed, database| Box::pin(async move {
                    let identity = replication_read(client, armed, checks::IDENTITY_SQL).await?;
                    if let Err(message) = checks::validate_requested_database(&identity, database) {
                        return Err(BackendError::with_code("replication.failed", message));
                    }
                    let rows = discover::DiscoverRows {
                        identity,
                        subscriptions: replication_read(client, armed, discover::SUBSCRIPTIONS_SQL).await?,
                        subscription_conninfo: replication_read(client, armed, discover::SUBSCRIPTION_CONNINFO_SQL).await?,
                        senders: replication_read(client, armed, discover::SENDERS_SQL).await?,
                        publications: replication_read(client, armed, checks::PUBLICATIONS_SQL).await?,
                    };
                    let mut notes = Vec::new();
                    let snapshot = discover::snapshot(request.node.clone(), &rows, &mut notes);
                    Ok(DiscoverReply { snapshot, notes })
                }),
            )
        },
    );
    match result {
        Ok(reply) => ok(serde_json::json!(reply)),
        Err(error) => err(&error.code, error.message),
    }
}

/// `replication.discovery`: the read-only snapshot of the one database named by the
/// request. The upstream conninfo is parsed in the driver so its password never
/// leaves; the reply contains display fields only, not connection matching data.
///
/// # Safety
/// `request_json` must be a valid NUL-terminated string. The returned string is owned
/// by the driver and freed with `dbengine_free_string`.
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

    fn call_health(connection_id: u64, text: &str) -> serde_json::Value {
        let request = std::ffi::CString::new(text).expect("no NUL");
        let response = unsafe { dbengine_postgres_replication_health(connection_id, request.as_ptr()) };
        assert!(!response.is_null());
        let text = unsafe { std::ffi::CStr::from_ptr(response) }.to_str().unwrap().to_owned();
        unsafe { engine_ffi_util::free_string(response) };
        serde_json::from_str(&text).unwrap()
    }

    fn call_discover(connection_id: u64, text: &str) -> serde_json::Value {
        let request = std::ffi::CString::new(text).expect("no NUL");
        let response = unsafe { dbengine_postgres_replication_discover(connection_id, request.as_ptr()) };
        assert!(!response.is_null());
        let text = unsafe { std::ffi::CStr::from_ptr(response) }.to_str().unwrap().to_owned();
        unsafe { engine_ffi_util::free_string(response) };
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn an_unknown_connection_is_an_error_envelope() {
        let reply = call_health(999, "{\"operation_id\":1}");
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "replication.not_connected", "{reply}");
    }

    #[test]
    fn health_requires_the_host_operation_id() {
        let reply = call_health(999, "{}");
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "replication.bad_request", "{reply}");
    }

    #[test]
    fn discovery_uses_the_same_operation_envelope() {
        let reply = call_discover(999, "{}");
        assert_eq!(reply["error"]["code"], "replication.bad_request", "{reply}");
        let reply = call_discover(
            999,
            "{\"operation_id\":2,\"node\":{\"connection_id\":\"chosen\",\"database\":\"shop\"}}",
        );
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "replication.not_connected", "{reply}");
    }

    fn fake_connection() -> (crate::v2::tls::tests::fake::Server, PgConnection) {
        use crate::v2::tls::tests::fake;

        let server = crate::v2::runtime::block_on(fake::start_with(
            vec![fake::Answer::No; 16],
            fake::Auth::Ok,
            fake::Linger::Close,
        ))
        .expect("the fake PostgreSQL server starts");
        let uri = format!("postgres://u@127.0.0.1:{}/d?sslmode=disable", server.port);
        let inner = crate::v2::runtime::block_on(crate::db::postgres::PostgresConn::v2_connect(&uri))
            .expect("the runtime answers")
            .expect("the user session connects");
        (server, PgConnection::new(inner))
    }

    #[test]
    fn a_metadata_scan_times_out_instead_of_waiting_forever() {
        let (_server, connection) = fake_connection();
        let started = std::time::Instant::now();
        let error = metadata_scan(
            &connection,
            OperationId(91),
            String::new(),
            &|| false,
            "test replication scan",
            ScanLimits {
                timeout: Duration::from_millis(50),
                cancel_grace: Duration::from_millis(50),
            },
            |_, _, _| Box::pin(std::future::pending::<Result<(), BackendError>>()),
        )
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("replication.failed"));
        assert!(error.message.contains("timed out"), "{}", error.message);
        assert!(
            started.elapsed() >= Duration::from_millis(50)
                && started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_host_cancel_ends_a_metadata_scan_within_its_grace() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let (_server, connection) = fake_connection();
        let requested = Arc::new(AtomicBool::new(false));
        let cancel_requested = || requested.load(Ordering::Acquire);
        let started = std::time::Instant::now();
        let result = std::thread::scope(|scope| {
            let scan = scope.spawn(|| {
                metadata_scan(
                    &connection,
                    OperationId(92),
                    String::new(),
                    &cancel_requested,
                    "test replication scan",
                    ScanLimits {
                        timeout: Duration::from_secs(5),
                        cancel_grace: Duration::from_millis(100),
                    },
                    |_, _, _| Box::pin(std::future::pending::<Result<(), BackendError>>()),
                )
            });
            std::thread::sleep(Duration::from_millis(100));
            requested.store(true, Ordering::Release);
            connection.cancel.cancel(OperationId(92)).expect("the cancel is delivered");
            scan.join().expect("the scan thread finishes")
        });
        let error = result.unwrap_err();
        assert_eq!(error.code.as_deref(), Some("replication.cancelled"), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }
}
