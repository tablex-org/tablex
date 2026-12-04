//! Oracle Database on the shared driver kit (ABI v2), over Oracle's own TNS/TTC protocol.
//!
//! * Transport: `oracledb`, Oracle's pure-Rust client (no Oracle Client / Instant Client
//!   libraries), vendored with a `ring` TLS provider and an interrupt from another thread (see
//!   `vendor/oracledb/PATCHES.md`). It speaks the 12c and later password verifiers (the 11g
//!   verifier too) and connects to Oracle Database 12.2, 18, 19, 21 and 23ai (Free). Results are
//!   read row by row into Arrow builders (`convert`) and handed to the kit, which exports them
//!   through the Arrow C Data Interface; `convert` documents the Oracle-to-Arrow type mapping.
//! * Connection: `oracle://user:password@host[:port]/service[?sid=..&tls=..&ca_cert=..]`
//!   (`config`: service name, SID, a full Easy Connect string or descriptor, TCPS with a CA
//!   file or an Oracle wallet, SYSDBA and SYSOPER). One session per kit connection plus a lazily
//!   opened second one for catalog calls, so the navigator never waits behind a running
//!   statement.
//! * Cancel: an interrupt of the call that waits for the database. The canceller sets a flag the
//!   waiting read looks at every 100 ms, the client sends the interrupt marker and resets the
//!   session; the session keeps its state and its transaction (`conn`).
//! * Queries (`query`, `sql`): paging by `OFFSET .. FETCH` when the statement has a top-level
//!   `ORDER BY`, else by skipping rows as they arrive; `;` and `/` lines separate statements and
//!   PL/SQL blocks run whole; every statement that is not a query is committed unless the user
//!   manages a transaction.
//! * Navigator, `describe_object` (`DBMS_METADATA.GET_DDL`) and mutations (`navigator`,
//!   `describe`, `mutate`; a row is keyed by its primary key columns or its `ROWID`).
//!
//! Not supported: `CREATE DATABASE` (a schema is a user), Kerberos, Oracle Net encryption
//! beyond TLS, accepting an untrusted TLS certificate without its CA file, `DBMS_OUTPUT` text,
//! and object, collection and `BFILE` values (shown as `<TYPE>`).

mod catalog;
mod config;
mod conn;
mod convert;
mod describe;
mod mutate;
mod navigator;
mod query;
mod sql;

use conn::{OraCanceller, OraConnection};
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, OperationId, QueryRequest,
    SqlDialectInfo,
};
use engine_driver_kit::{BackendError, ConnectRequest, DriverBackend, MutationOutcome, OperationGuard, QueryOutput};

const DRIVER: &str = "oracle";

/// The capabilities the driver advertises: exactly what it implements.
fn capabilities() -> DriverCapabilities {
    let mut capabilities = DriverCapabilities::new(
        DRIVER,
        "Oracle",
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
    capabilities.uri_schemes = ["oracle"].map(String::from).into();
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

/// Oracle backend.
struct Oracle;

impl DriverBackend for Oracle {
    type Connection = OraConnection;
    type PageContext = ();
    type Canceller = OraCanceller;

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn connect(request: &ConnectRequest) -> Result<OraConnection, BackendError> {
        OraConnection::connect(&request.uri)
    }

    fn disconnect(connection: &OraConnection) {
        connection.close();
    }

    fn list_nav_nodes(connection: &OraConnection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &OraConnection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(connection: &OraConnection) -> Result<OraCanceller, BackendError> {
        Ok(connection.canceller())
    }

    /// Sets the interrupt flag of the running call; takes no lock.
    fn cancel(canceller: &OraCanceller, _operation_id: OperationId) -> Result<(), BackendError> {
        canceller.cancel();
        Ok(())
    }

    fn mutate(
        connection: &OraConnection,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        mutate::mutate(connection, request, operation)
    }

    fn describe_object(
        connection: &OraConnection,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(Oracle; cancel_operation, mutate, describe_object);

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
        assert_eq!(capabilities.driver, "oracle");
        assert_eq!(capabilities.display_name, "Oracle");
        assert_eq!(capabilities.uri_schemes, ["oracle"]);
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
        for kind in ["database", "schema", "table", "view", "package", "column"] {
            assert!(capabilities.navigator_kinds.iter().any(|k| k == kind), "{kind}");
        }
    }
}
