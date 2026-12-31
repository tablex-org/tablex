//! Google BigQuery on the shared driver kit (ABI v2), over its REST API (no Google SDK).

mod api;
mod catalog;
#[cfg(test)]
mod catalog_tests;
mod config;
mod ddl;
mod describe;
mod dialect;
mod job;
mod mutation;
mod navigator;
mod query;
#[cfg(test)]
mod query_tests;
#[cfg(test)]
mod testing;
mod types;

use api::{segment, with_query, Api, Area, SCOPES, SHORT};
use config::Config;
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, QueryRequest,
};
use engine_driver_kit::{BackendError, ConnectRequest, DriverBackend, MutationOutcome, OperationGuard, QueryOutput};
use engine_gcloud::{SignIn, TokenSource};
use job::JobRef;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

const DRIVER: &str = "bigquery";
/// How long a call waits for the connection while another call still holds it.
const GATE_WAIT: Duration = Duration::from_secs(30);
/// Results whose later pages can be read without running their query again.
const KEPT_RESULTS: usize = 8;

/// What makes two requests pages of one result: the text and its default dataset.
pub(crate) type PageKey = (String, Option<String>);

/// One kit connection: one project.
pub struct Connection {
    pub(crate) api: Arc<Api>,
    /// Where unqualified names are looked up when a request names no dataset.
    pub(crate) dataset: Option<String>,
    pub(crate) max_bytes_billed: Option<u64>,
    /// Held for the whole of a query or a mutation, so those of one connection never interleave.
    gate: Mutex<()>,
    closed: AtomicBool,
    /// The job of each query paged last, the newest at the end.
    results: Mutex<Vec<(PageKey, JobRef)>>,
    /// Where each dataset asked about lives (`None`: the server did not say).
    locations: Mutex<HashMap<String, Option<String>>>,
}

impl Connection {
    fn open(config: Config) -> Result<Self, BackendError> {
        let failed = |message: String| BackendError::with_code("connect.failed", message);
        let tokens = match &config.sign_in {
            SignIn::None => None,
            SignIn::File(path) => Some(TokenSource::new(engine_gcloud::load(path).map_err(failed)?, SCOPES)),
        };
        let account = tokens.as_ref().and_then(TokenSource::account).map(str::to_owned);
        let api = Api::new(&config.endpoint, config.project, config.location, tokens);
        // Refuses a wrong project, dataset or account.
        let path = match &config.dataset {
            Some(dataset) => format!("datasets/{}", segment(dataset)),
            None => with_query("datasets", &[("maxResults", Some("1"))]),
        };
        let reply = api.read(&path, SHORT, &|| false).map_err(|error| {
            let account = account.map(|account| format!(" (signed in as {account})")).unwrap_or_default();
            let what = match (&config.dataset, error.not_found()) {
                (Some(dataset), true) => format!("no such dataset: {}.{dataset}. {}", api.project, error.message()),
                _ => error.message(),
            };
            failed(format!("{what}{account}"))
        })?;
        let location = |dataset: &String| (dataset.clone(), reply["location"].as_str().map(str::to_owned));
        let locations = config.dataset.iter().map(location).collect();
        Ok(Self {
            api: Arc::new(api),
            results: Mutex::default(),
            locations: Mutex::new(locations),
            dataset: config.dataset,
            max_bytes_billed: config.max_bytes_billed,
            gate: Mutex::new(()),
            closed: AtomicBool::new(false),
        })
    }

    fn results(&self) -> MutexGuard<'_, Vec<(PageKey, JobRef)>> {
        self.results.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The job that holds the result `key` names, when it was paged lately.
    pub(crate) fn kept(&self, key: &PageKey) -> Option<JobRef> {
        self.results().iter().find(|(kept, _)| kept == key).map(|(_, job)| job.clone())
    }

    pub(crate) fn keep(&self, key: PageKey, job: JobRef) {
        let mut results = self.results();
        results.retain(|(kept, _)| *kept != key);
        if results.len() == KEPT_RESULTS {
            results.remove(0);
        }
        results.push((key, job));
    }

    pub(crate) fn forget(&self, key: &PageKey) {
        self.results().retain(|(kept, _)| kept != key);
    }

    /// Something was written: every page is read afresh.
    pub(crate) fn forget_results(&self) {
        self.results().clear();
    }

    /// Where jobs on `dataset` run: what the address says, else where the dataset is, asked once.
    pub(crate) fn location(&self, dataset: &str, cancelled: &dyn Fn() -> bool) -> Option<String> {
        if let Some(location) = &self.api.location {
            return Some(location.clone());
        }
        let locations = || self.locations.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(location) = locations().get(dataset) {
            return location.clone();
        }
        let reply = self.api.read(&format!("datasets/{}", segment(dataset)), SHORT, cancelled).ok()?;
        let location = reply["location"].as_str().map(str::to_owned);
        locations().insert(dataset.to_owned(), location.clone());
        location
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Calls fail with `<area>.not_connected` after a disconnect.
    pub(crate) fn check_open(&self, area: Area) -> Result<(), BackendError> {
        if self.is_closed() {
            return Err(area.error("not_connected", "connection closed"));
        }
        Ok(())
    }

    /// The connection, exclusively, for one operation; `<area>.busy` after [`GATE_WAIT`].
    pub(crate) fn lock(&self, area: Area) -> Result<MutexGuard<'_, ()>, BackendError> {
        let deadline = Instant::now() + GATE_WAIT;
        let mut pause = Duration::from_millis(1);
        loop {
            match self.gate.try_lock() {
                Ok(guard) => return Ok(guard),
                // The gate guards no data of its own.
                Err(TryLockError::Poisoned(poisoned)) => return Ok(PoisonError::into_inner(poisoned)),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(area
                        .error("busy", "the connection is busy with another statement that has not finished; try again")
                        .retryable())
                }
            }
        }
    }
}

/// The capabilities the driver advertises: exactly what it implements.
fn capabilities() -> DriverCapabilities {
    let mut capabilities = DriverCapabilities::new(
        DRIVER,
        "Google BigQuery",
        [
            Capability::Navigator,
            Capability::QuerySql,
            Capability::QuerySqlEstimate,
            Capability::QueryArrowCData,
            Capability::OperationCancel,
            Capability::QueryReadOnly,
            Capability::QueryRunToEnd,
            Capability::MetadataTableProperties,
            Capability::MutationInsert,
            Capability::MutationUpdate,
            Capability::MutationDelete,
            Capability::MutationBatch,
        ]
        .map(|capability| capability.as_str().to_owned())
        .into(),
    );
    capabilities.uri_schemes = vec![DRIVER.into()];
    capabilities.editors = vec!["sql".into()];
    capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
    capabilities.sql_dialect = Some(dialect::info());
    capabilities
}

/// The BigQuery backend.
struct BigQuery;

impl DriverBackend for BigQuery {
    type Connection = Connection;
    type PageContext = ();
    /// A cancel is what the kit records: the waiting request looks at it.
    type Canceller = ();

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn connect(request: &ConnectRequest) -> Result<Connection, BackendError> {
        Connection::open(Config::parse(&request.uri)?)
    }

    fn shutdown() {
        engine_gcloud::join_workers();
    }

    fn disconnect(connection: &Connection) {
        connection.closed.store(true, Ordering::Release);
    }

    fn list_nav_nodes(connection: &Connection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &Connection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(_connection: &Connection) -> Result<(), BackendError> {
        Ok(())
    }

    fn mutate(
        connection: &Connection,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        mutation::mutate(connection, request, operation)
    }

    fn describe_object(connection: &Connection, request: &serde_json::Value) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(BigQuery; cancel_operation, mutate, describe_object);

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::ExportedSymbols;

    #[test]
    fn capabilities_match_the_exported_symbols() {
        let capabilities = capabilities();
        ExportedSymbols::CANCEL_OPERATION
            .union(ExportedSymbols::MUTATE)
            .union(ExportedSymbols::DESCRIBE_OBJECT)
            .validate(&capabilities)
            .expect("exports exactly what is advertised");
        assert_eq!((capabilities.driver.as_str(), capabilities.uri_schemes.as_slice()), ("bigquery", ["bigquery".to_owned()].as_slice()));
        assert!(capabilities.has(Capability::MutationBatch) && capabilities.has(Capability::QueryReadOnly));
        assert!(capabilities.has(Capability::QuerySqlEstimate) && capabilities.has(Capability::QueryRunToEnd));
        assert!(!capabilities.has(Capability::DatabaseCreate) && !capabilities.has_any_export());
    }
}
