//! The load's session: a second session of the connection (never a tab's own, never the shared one), the
//! batches as `batch` mutations of inserts through the driver, and `BEGIN` / `COMMIT` / `ROLLBACK` around
//! them for a one-transaction load.
//!
//! The driver binds every value as a parameter, per dialect, and applies one `batch` in one transaction (inside
//! the load's own transaction it joins through a savepoint and never ends it), so no SQL text is built here.

use std::sync::Arc;

use engine_driver_api::sql::{codes, SqlRowOp, SqlTableIdentity, TableProperties};
use engine_driver_api::{CancelRequest, MutationRequest, QueryRequest};
use engine_driver_host::{DriverHandle, DriverSession, LoaderError};
use serde_json::{Map, Value};

use super::run::{BatchWriter, WriteFailure};
use crate::app::results::editing::PartialApply;
use crate::app::structure_edit::apply::{ApplyControl, SessionSpec};
use crate::connections::ConnectionKind;

/// The table the rows go to, as a mutation names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct TargetTable {
    pub(in crate::app) database: String,
    pub(in crate::app) schema: String,
    pub(in crate::app) object: String,
}

pub(in crate::app) struct DriverWriter {
    session: DriverSession,
    handle: Arc<DriverHandle>,
    control: Arc<ApplyControl>,
    table: TargetTable,
    kind: ConnectionKind,
    /// The bytes of cells one batch may hold, when the server's packet limit says (MySQL and MariaDB): half of it.
    packet_cap: Option<usize>,
    /// The rows one batch may hold, when the server limits what one commit changes (Spanner) or one request holds (BigQuery).
    row_cap: Option<usize>,
    /// This session's own SSH tunnel, when the connection has one. Declared last: it goes after the session
    /// has disconnected through it.
    _tunnel: Option<engine_connect::connect::LiveTunnel>,
}

impl DriverWriter {
    /// Blocking: opens the session.
    pub(in crate::app) fn open(spec: SessionSpec, table: TargetTable, kind: ConnectionKind, control: Arc<ApplyControl>) -> Result<Self, String> {
        let handle = Arc::clone(&spec.handle);
        let (session, tunnel) = spec.open()?;
        let mut writer = Self { session, handle, control, table, kind, packet_cap: None, row_cap: None, _tunnel: tunnel };
        writer.learn_mutation_limit();
        Ok(writer)
    }

    /// A transfer writes timestamps as text that must mean the same instant on every server: the session works in UTC (a MySQL
    /// `timestamp` and a PostgreSQL `timestamptz` read a plain time by the zone of the session). A server that refuses, or that
    /// does not take the setting (ClickHouse before 23.6 ignores it), fails: a transfer that shifts every timestamp is worse than
    /// none.
    pub(in crate::app) fn pin_utc(&mut self) -> Result<(), String> {
        let (sql, check) = match self.kind {
            ConnectionKind::Postgres => ("SET TIME ZONE 'UTC'", None),
            ConnectionKind::Mysql | ConnectionKind::Mariadb => ("SET time_zone = '+00:00'", None),
            ConnectionKind::Clickhouse => ("SET session_timezone = 'UTC'", Some("SELECT timezone()")),
            _ => return Ok(()),
        };
        self.statement(sql, false).map_err(|error| t!("data_import.the_target_session_could_not_be_set", error = error).into_owned())?;
        if let Some(check) = check {
            let database = Some(self.table.database.clone()).filter(|database| !database.is_empty());
            if first_cell(&mut self.session, database, check).as_deref() != Some("UTC") {
                return Err(t!("data_import.the_target_server_does_not_take_a").into_owned());
            }
        }
        Ok(())
    }

    /// MySQL and MariaDB refuse a statement larger than `max_allowed_packet`: a batch holds half of it at most (a cell is a little
    /// longer in the statement than as text), and never more than the usual cap.
    pub(in crate::app) fn learn_packet_limit(&mut self) {
        if !matches!(self.kind, ConnectionKind::Mysql | ConnectionKind::Mariadb) {
            return;
        }
        let database = Some(self.table.database.clone()).filter(|database| !database.is_empty());
        self.packet_cap = first_cell(&mut self.session, database, "SELECT @@max_allowed_packet").and_then(|text| text.trim().parse::<usize>().ok()).map(|limit| (limit / 2).clamp(64 * 1024, super::run::BATCH_BYTES_CAP));
    }

    /// The next rows go to `table` (a transfer reuses its session for the tables it writes one after the other).
    pub(in crate::app) fn aim(&mut self, table: TargetTable) {
        self.table = table;
        self.learn_mutation_limit();
    }

    /// Spanner refuses a commit of more than [`SPANNER_COMMIT_MUTATIONS`], and a batch is one commit: the rows of one are
    /// counted from the table as it is, so that a load stays under the limit whatever batch size was asked for.
    fn learn_mutation_limit(&mut self) {
        if self.kind == ConnectionKind::Bigquery {
            return self.learn_request_limit();
        }
        if self.kind != ConnectionKind::Spanner {
            return;
        }
        let object = serde_json::json!({ "database": self.table.database, "schema": self.table.schema, "object": self.table.object });
        let described = self.session.describe_object(&object).ok().and_then(|reply| serde_json::from_value::<TableProperties>(reply).ok());
        // A table that cannot be described is written in batches small enough for any table of a usual width.
        self.row_cap = Some(described.map_or(20, |table| {
            let indexes = table.indexes.iter().flatten().filter(|index| !index.primary).count();
            spanner_rows_per_commit(table.columns.len(), indexes, table.foreign_keys.as_ref().map_or(0, Vec::len))
        }));
    }

    /// A batch of BigQuery is one script whose values are parameters: its driver takes [`BIGQUERY_PARAMETERS`] of them, and a
    /// text and a request of limited size.
    fn learn_request_limit(&mut self) {
        let object = serde_json::json!({ "database": self.table.database, "schema": self.table.schema, "object": self.table.object });
        let described = self.session.describe_object(&object).ok().and_then(|reply| serde_json::from_value::<TableProperties>(reply).ok());
        // A table that cannot be described is written in batches small enough for a wide one.
        self.row_cap = Some(described.map_or(20, |table| bigquery_rows_per_batch(table.columns.len())));
        self.packet_cap = Some(BIGQUERY_CELL_BYTES);
    }

    /// `rows` is how many rows the failed request carried (a partly applied batch the driver's report cannot be read
    /// for is that many rows of unknown outcome).
    fn failure(&self, error: &LoaderError, rows: usize) -> WriteFailure {
        let text = crate::sessions::redact_secrets(&error.to_string());
        // First of all: a commit with no answer may have written the batch, whatever else the words say or a cancel asked.
        if matches!(error, LoaderError::DriverRejected { code, .. } if crate::sessions::is_commit_unknown_code(code)) {
            return WriteFailure::Unconfirmed(text);
        }
        // Before the cancel shortcut: a batch cut off by a cancel may still have written rows, and the report says which.
        if let LoaderError::DriverRejected { code, message, .. } = error {
            if code == codes::MUTATION_PARTIALLY_APPLIED {
                let message = crate::sessions::redact_secrets(message);
                let (applied, unknown) = match PartialApply::parse(&message) {
                    Some(partial) => (partial.applied.len() as u64, partial.unknown.len() as u64),
                    None => (0, rows as u64),
                };
                return WriteFailure::Partial { applied, unknown, message };
            }
        }
        if self.control.is_cancelled() {
            return WriteFailure::Cancelled;
        }
        match error {
            LoaderError::DriverRejected { code, .. } if code.ends_with(".cancelled") => WriteFailure::Cancelled,
            LoaderError::DriverRejected { code, message, .. } if crate::sessions::is_connection_lost_rejection(code, message) => WriteFailure::Lost(text),
            // The server (or the driver, for a value it cannot bind) refused this data.
            // Nobody knows whether a COMMIT that was cut off was applied: that is not a refusal.
            LoaderError::DriverRejected { code, .. } if code.starts_with("mutation.") || code == "query.failed" => WriteFailure::Rejected(message_of(&text)),
            _ => WriteFailure::Lost(text),
        }
    }

    /// Runs `call` as an operation the Cancel button can reach. `cancellable: false` for COMMIT and ROLLBACK.
    fn operation<T>(
        &mut self,
        cancellable: bool,
        rows: usize,
        call: impl FnOnce(&mut DriverSession, engine_driver_api::OperationId) -> Result<T, LoaderError>,
    ) -> Result<T, WriteFailure> {
        if cancellable && self.control.is_cancelled() {
            return Err(WriteFailure::Cancelled);
        }
        let operation = self.session.begin_operation().map_err(|error| self.failure(&error, rows))?;
        if cancellable {
            let (handle, connection_id, operation_id) = (Arc::clone(&self.handle), self.session.connection_id(), operation.id());
            let canceller: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let _ = handle.cancel_operation(connection_id, &CancelRequest { operation_id });
            });
            self.control.register(canceller).map_err(|_| WriteFailure::Cancelled)?;
        }
        let result = call(&mut self.session, operation.id());
        self.control.clear_running();
        result.map_err(|error| self.failure(&error, rows))
    }

    fn statement(&mut self, sql: &'static str, cancellable: bool) -> Result<(), WriteFailure> {
        let database = Some(self.table.database.clone()).filter(|database| !database.is_empty());
        self.operation(cancellable, 0, |session, operation_id| {
            let request = QueryRequest {
                kind: "sql".into(),
                operation_id,
                database,
                object: None,
                offset: 0,
                limit: 1,
                payload: serde_json::json!({"sql": sql, "confirmed": true}),
            };
            let json = serde_json::to_string(&request).map_err(|error| LoaderError::MalformedResponse(error.to_string()))?;
            let page = session.open_query(&json)?;
            let _ = session.release_page(page.page_id);
            Ok(())
        })
    }
}

/// The server's words of a driver rejection (`driver rejected the request: <code>: <message>`).
pub(in crate::app) fn message_of(text: &str) -> String {
    text.strip_prefix("driver rejected the request: ")
        .and_then(|rest| rest.split_once(": "))
        .map_or_else(|| text.to_owned(), |(_, message)| message.to_owned())
}

/// The first cell of the first row of `sql` on `session`, as the grid shows it.
pub(in crate::app) fn first_cell(session: &mut DriverSession, database: Option<String>, sql: &str) -> Option<String> {
    use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};
    let operation = session.begin_operation().ok()?;
    let request = QueryRequest { kind: "sql".into(), operation_id: operation.id(), database, object: None, offset: 0, limit: 1, payload: serde_json::json!({ "sql": sql, "confirmed": true }) };
    let page = session.open_query(&serde_json::to_string(&request).ok()?).ok()?;
    let text = session.acquire_arrow_page(page.page_id, 0, page.row_count).ok().and_then(|lease| {
        // SAFETY: the lease holds the Arrow C Data pair the driver exported for this page; import consumes it once.
        let imported = unsafe { lease.into_record_batch() }.ok()?;
        let batch = &imported.batch;
        if batch.num_rows() == 0 || batch.num_columns() == 0 {
            return None;
        }
        let reader = ArrowCellReader::new(batch.column(0).as_ref(), BinaryDisplay::Hex);
        let mut buffer = String::new();
        (!reader.is_null(0)).then(|| reader.text(0, &mut buffer).to_owned())
    });
    let _ = session.release_page(page.page_id);
    text
}

/// The rows of `sql` on `session` (at most `limit`), every cell as the grid shows it (`None`: NULL). `None` when the statement fails.
pub(in crate::app) fn query_rows(session: &mut DriverSession, database: Option<String>, sql: &str, limit: u64) -> Option<Vec<Vec<Option<String>>>> {
    use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};
    let operation = session.begin_operation().ok()?;
    let request = QueryRequest { kind: "sql".into(), operation_id: operation.id(), database, object: None, offset: 0, limit, payload: serde_json::json!({ "sql": sql, "confirmed": true }) };
    let page = session.open_query(&serde_json::to_string(&request).ok()?).ok()?;
    let rows = session.acquire_arrow_page(page.page_id, 0, page.row_count).ok().and_then(|lease| {
        // SAFETY: the lease holds the Arrow C Data pair the driver exported for this page; import consumes it once.
        let imported = unsafe { lease.into_record_batch() }.ok()?;
        let batch = &imported.batch;
        let readers: Vec<_> = (0..batch.num_columns()).map(|column| ArrowCellReader::new(batch.column(column).as_ref(), BinaryDisplay::Hex)).collect();
        let mut buffer = String::new();
        Some(
            (0..batch.num_rows().min(limit as usize))
                .map(|row| readers.iter().map(|reader| (!reader.is_null(row)).then(|| reader.text(row, &mut buffer).to_owned())).collect())
                .collect(),
        )
    });
    let _ = session.release_page(page.page_id);
    rows
}

impl DriverWriter {
    /// [`query_rows`] on this session, in the table's database.
    pub(in crate::app) fn query_rows(&mut self, sql: &str, limit: u64) -> Option<Vec<Vec<Option<String>>>> {
        query_rows(&mut self.session, Some(self.table.database.clone()).filter(|database| !database.is_empty()), sql, limit)
    }
}

/// The statement that opens the transaction of a load. MySQL and MariaDB spell it `START TRANSACTION` (`BEGIN`
/// would also work, but only that is a transaction in every mode of the server); in SQL Server a bare `BEGIN`
/// opens a block, not a transaction.
fn begin_statement(kind: ConnectionKind) -> &'static str {
    crate::transaction::start_transaction_statement(kind)
}

#[cfg(test)]
#[test]
fn each_database_gets_a_begin_it_understands() {
    assert_eq!(begin_statement(ConnectionKind::Mssql), "BEGIN TRANSACTION");
    assert_eq!(begin_statement(ConnectionKind::Db2), "BEGIN TRANSACTION");
    // Firebird has no BEGIN either: SET TRANSACTION is what the driver reads as "the user manages the transaction".
    assert_eq!(begin_statement(ConnectionKind::Firebird), "SET TRANSACTION");
    assert_eq!(begin_statement(ConnectionKind::Mysql), "START TRANSACTION");
    assert_eq!(begin_statement(ConnectionKind::Mariadb), "START TRANSACTION");
    assert_eq!(begin_statement(ConnectionKind::Postgres), "BEGIN");
    assert_eq!(begin_statement(ConnectionKind::Sqlite), "BEGIN");
    assert_eq!(begin_statement(ConnectionKind::Duckdb), "BEGIN");
    // A bare `BEGIN` opens a PL/SQL block in Oracle.
    assert_eq!(begin_statement(ConnectionKind::Oracle), "SET TRANSACTION READ WRITE");
}

/// What the BigQuery driver takes in one request: its parameters (one for each value), and of the rows of one script its
/// text (1 MB, a statement for each row) and the whole request (10 MB), which the other two caps stay under.
const BIGQUERY_PARAMETERS: usize = 10_000;
const BIGQUERY_ROWS: usize = 500;
const BIGQUERY_CELL_BYTES: usize = 4 * 1024 * 1024;

fn bigquery_rows_per_batch(columns: usize) -> usize {
    (BIGQUERY_PARAMETERS / columns.max(1)).clamp(1, BIGQUERY_ROWS)
}

/// Spanner's quota "mutations per commit (including indexes)": one for each column written to each row, and more for each index
/// the row is put into (<https://cloud.google.com/spanner/quotas#limits-for-creating-reading-updating-and-deleting-data>).
const SPANNER_COMMIT_MUTATIONS: usize = 80_000;

/// The rows of one batch of a table of `columns` columns. An index entry is counted as a whole row (more than it is: its key,
/// stored and primary key columns), a foreign key as an index (Spanner backs one with an index), and half of the limit is left
/// for what the app cannot see, such as change streams.
fn spanner_rows_per_commit(columns: usize, indexes: usize, foreign_keys: usize) -> usize {
    (SPANNER_COMMIT_MUTATIONS / 2 / (columns.max(1) * (1 + indexes + foreign_keys))).max(1)
}

impl BatchWriter for DriverWriter {
    fn batch_rows_cap(&self) -> usize {
        self.row_cap.unwrap_or(usize::MAX)
    }

    fn batch_bytes_cap(&self) -> usize {
        self.packet_cap.unwrap_or(super::run::BATCH_BYTES_CAP)
    }

    fn begin(&mut self) -> Result<(), WriteFailure> {
        self.statement(begin_statement(self.kind), true)
    }

    fn insert(&mut self, rows: Vec<Map<String, Value>>) -> (Vec<Map<String, Value>>, Result<u64, WriteFailure>) {
        let count = rows.len();
        let identity = SqlTableIdentity { schema: Some(self.table.schema.clone()).filter(|schema| !schema.is_empty()) };
        let (database, object) = (Some(self.table.database.clone()).filter(|database| !database.is_empty()), self.table.object.clone());
        let Ok(identity) = serde_json::to_value(identity) else { return (Vec::new(), Err(WriteFailure::Lost("the table identity cannot be encoded".to_owned()))) };
        // The rows move into the request (a `SqlBatch` of inserts, as a value) and come out of it again afterwards.
        let changes: Vec<Value> = rows
            .into_iter()
            .map(|values| {
                let mut change = Map::with_capacity(2);
                change.insert("op".to_owned(), Value::String(SqlRowOp::Insert.kind().to_owned()));
                change.insert("values".to_owned(), Value::Object(values));
                Value::Object(change)
            })
            .collect();
        let payload = Value::Object(Map::from_iter([("changes".to_owned(), Value::Array(changes))]));
        let mut sent = None;
        let result = self.operation(true, count, |session, operation_id| {
            let request = MutationRequest { operation_id, kind: "batch".into(), database, object: Some(object), identity, payload };
            let result = session.mutate(&request);
            sent = Some(request.payload);
            result
        });
        (rows_of(sent), result.map(|result| result.affected_rows))
    }

    fn commit(&mut self) -> Result<(), WriteFailure> {
        self.statement("COMMIT", false)
    }

    fn rollback(&mut self) {
        let _ = self.statement("ROLLBACK", false);
    }
}

/// The `values` of each change of a batch payload, taken back out of it.
fn rows_of(payload: Option<Value>) -> Vec<Map<String, Value>> {
    let Some(Value::Object(mut payload)) = payload else { return Vec::new() };
    let Some(Value::Array(changes)) = payload.remove("changes") else { return Vec::new() };
    changes
        .into_iter()
        .filter_map(|change| match change {
            Value::Object(mut change) => match change.remove("values") {
                Some(Value::Object(values)) => Some(values),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

impl Drop for DriverWriter {
    fn drop(&mut self) {
        let _ = self.session.disconnect();
    }
}

/// Whether the driver of a connection can take the load at all.
pub(in crate::app) fn insert_supported(capabilities: &engine_driver_api::DriverCapabilities) -> Result<(), &'static str> {
    use engine_driver_api::Capability;
    if !capabilities.has(Capability::MutationBatch) {
        return Err(tstatic!("data_import.this_driver_cannot_apply_batched_row"));
    }
    if !capabilities.supports_mutation_kind(SqlRowOp::Insert.kind()) {
        return Err(tstatic!("data_import.this_driver_cannot_insert_rows"));
    }
    Ok(())
}

#[cfg(test)]
mod bigquery_tests {
    use super::*;

    #[test]
    fn a_batch_stays_under_what_one_request_holds() {
        for (columns, rows) in [(0, 500), (1, 500), (20, 500), (21, 476), (100, 100), (10_000, 1), (20_000, 1)] {
            assert_eq!(bigquery_rows_per_batch(columns), rows, "{columns} columns");
        }
    }
}

#[cfg(test)]
mod spanner_tests {
    use super::*;

    #[test]
    fn a_batch_stays_under_the_mutations_a_commit_may_hold() {
        for (columns, indexes, keys, rows) in [(1, 0, 0, 40_000), (16, 0, 0, 2_500), (16, 3, 1, 500), (1024, 32, 0, 1), (0, 0, 0, 40_000)] {
            assert_eq!(spanner_rows_per_commit(columns, indexes, keys), rows, "{columns} columns, {indexes} indexes, {keys} keys");
            assert!(rows * columns * (1 + indexes + keys) <= SPANNER_COMMIT_MUTATIONS / 2 || rows == 1);
        }
    }
}
