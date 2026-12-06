//! IBM Db2 (LUW 11.5 and 12.1) on the shared driver kit (ABI v2), over Db2's own DRDA protocol.
//!
//! * Transport: `engine-drda`, our own pure-Rust DRDA client (no IBM Data Server driver, no
//!   Db2 client libraries), with TLS. Results are read row by row into Arrow builders (`convert`)
//!   and handed to the kit, which exports them through the Arrow C Data Interface; `convert`
//!   documents the Db2-to-Arrow type mapping.
//! * Connection: `db2://user:password@host[:port]/DATABASE[?tls=..&ca_cert=..&server_name=..&..]`
//!   (`config`). One session per kit connection plus a lazily opened second one for catalog calls,
//!   so the navigator never waits behind a running statement.
//! * Cancel: the server aborts the running statement on the interrupt token of the session, asked
//!   over a second short-lived connection; the statement fails with SQLSTATE 57014 and the session
//!   keeps its state and its transaction (`conn::Db2Canceller`).
//! * Queries (`query`, `sql`): paging by `OFFSET .. FETCH FIRST` when the statement has a top-level
//!   `ORDER BY`, else by skipping rows as they arrive; `;` separates statements and `BEGIN .. END`
//!   blocks run whole; every statement is committed unless the user manages a transaction.
//! * Navigator, `describe_object` and mutations (`navigator`, `describe`, `mutate`, `catalog`
//!   over `SYSCAT`; a row is keyed by the columns the caller names).
//!
//! Not supported: `CREATE DATABASE` (an administrator's command), Kerberos and the other
//! authentication plug-ins, `--#SET TERMINATOR` scripts, explain, indexes, types, packages and events as navigator
//! nodes.

mod catalog;
mod config;
mod conn;
mod convert;
mod describe;
mod mutate;
mod navigator;
mod query;
mod sql;

use conn::{Db2Canceller, Db2Connection};
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, OperationId, QueryRequest,
    SqlDialectInfo,
};
use engine_driver_kit::{BackendError, ConnectRequest, DriverBackend, MutationOutcome, OperationGuard, QueryOutput};

const DRIVER: &str = "db2";

/// The capabilities the driver advertises: exactly what it implements.
fn capabilities() -> DriverCapabilities {
    let mut capabilities = DriverCapabilities::new(
        DRIVER,
        "IBM Db2",
        [
            Capability::Navigator,
            Capability::QuerySql,
            Capability::QueryArrowCData,
            Capability::OperationCancel,
            Capability::MutationInsert,
            Capability::MutationUpdate,
            Capability::MutationDelete,
            Capability::MutationBatch,
            Capability::MetadataTableProperties,
            Capability::MetadataSchemaColumns,
            Capability::QueryReadOnly,
            Capability::QueryRunToEnd,
        ]
        .map(|capability| capability.as_str().to_owned())
        .into(),
    );
    capabilities.uri_schemes = ["db2"].map(String::from).into();
    capabilities.editors = vec!["sql".into()];
    capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
    capabilities.sql_dialect = Some(SqlDialectInfo {
        identifier_quote: "\"".into(),
        string_literal_quote: "'".into(),
        supports_schemas: true,
        database_qualified_names: false,
        like_requires_text_cast: false,
        string_backslash_escapes: false,
        double_quote_identifiers: true,
        bracket_identifiers: false,
    });
    capabilities
}

/// Db2 backend.
struct Db2;

impl DriverBackend for Db2 {
    type Connection = Db2Connection;
    type PageContext = ();
    type Canceller = Db2Canceller;

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn connect(request: &ConnectRequest) -> Result<Db2Connection, BackendError> {
        Db2Connection::connect(&request.uri)
    }

    fn disconnect(connection: &Db2Connection) {
        connection.close();
    }

    fn list_nav_nodes(connection: &Db2Connection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &Db2Connection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(connection: &Db2Connection) -> Result<Db2Canceller, BackendError> {
        Ok(connection.canceller())
    }

    /// Asks the server to abort the running statement; takes no lock.
    fn cancel(canceller: &Db2Canceller, _operation_id: OperationId) -> Result<(), BackendError> {
        canceller.cancel()
    }

    fn mutate(
        connection: &Db2Connection,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        mutate::mutate(connection, request, operation)
    }

    fn describe_object(
        connection: &Db2Connection,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(Db2; cancel_operation, mutate, describe_object);

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::ExportedSymbols;

    #[test]
    fn capabilities_match_the_exported_symbols_and_describe_the_dialect() {
        let capabilities = capabilities();
        ExportedSymbols::CANCEL_OPERATION
            .union(ExportedSymbols::MUTATE)
            .union(ExportedSymbols::DESCRIBE_OBJECT)
            .validate(&capabilities)
            .expect("exports exactly what is advertised");
        assert_eq!(capabilities.driver, "db2");
        assert_eq!(capabilities.display_name, "IBM Db2");
        assert_eq!(capabilities.uri_schemes, ["db2"]);
        assert_eq!(capabilities.editors, ["sql"]);
        for capability in [
            Capability::Navigator,
            Capability::QuerySql,
            Capability::QueryArrowCData,
            Capability::OperationCancel,
            Capability::MutationInsert,
            Capability::MutationUpdate,
            Capability::MutationDelete,
            Capability::MutationBatch,
            Capability::MetadataTableProperties,
            Capability::MetadataSchemaColumns,
            Capability::QueryReadOnly,
            Capability::QueryRunToEnd,
        ] {
            assert!(capabilities.has(capability), "{capability}");
        }
        assert!(!capabilities.has(Capability::DatabaseCreate));
        assert!(!capabilities.has_any_export());
        let dialect = capabilities.sql_dialect.as_ref().expect("dialect");
        assert!(dialect.supports_schemas && !dialect.database_qualified_names);
        assert!(dialect.double_quote_identifiers && !dialect.bracket_identifiers);
        for kind in ["database", "schema", "table", "view", "alias", "materialized_view", "column"] {
            assert!(capabilities.navigator_kinds.iter().any(|k| k == kind), "{kind}");
        }
    }
}
