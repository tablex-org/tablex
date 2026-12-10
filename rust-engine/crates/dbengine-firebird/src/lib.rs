//! Firebird (3.0, 4.0 and 5.0) on the shared driver kit (ABI v2), over Firebird's own wire protocol.
//!
//! * Transport: `rsfbclient`, the pure-Rust Firebird client (no `fbclient` library), vendored with fixes
//!   (`vendor/rsfbclient/PATCHES.md`): protocol 13 and later, Srp and Srp256 login, Arc4 wire
//!   encryption (or none). Results are read row by row into Arrow builders (`convert`) and handed to
//!   the kit, which exports them through the Arrow C Data Interface; `convert` documents the
//!   Firebird-to-Arrow type mapping.
//! * Connection: `firebird://user[:password]@host[:port]/<alias-or-path>[?charset=..&role=..&wire_crypt=..&connect_timeout=..]`
//!   (`config`). One attachment per kit connection plus a lazily opened second one for catalog calls,
//!   so the navigator never waits behind a running statement.
//! * Cancel: the server's `op_cancel` for the attachment, written to a cloned descriptor of the same
//!   connection under the write gate (a packet never lands inside another); the statement fails
//!   with `isc_cancelled` and the attachment keeps its state and its transaction. When that cannot be
//!   sent, the statement's row of `MON$STATEMENTS` is deleted from a second attachment
//!   (`conn::FbCanceller`). A cancel that arrives when nothing runs is dropped by the server (checked
//!   on 3.0, 4.0 and 5.0), so it never stops the next statement.
//! * Queries (`query`, `sql`): paging by `OFFSET .. FETCH FIRST` when the statement has a top-level
//!   `ORDER BY`, else by skipping rows as they arrive; `;` separates statements, `SET TERM` is read,
//!   and `EXECUTE BLOCK` and routines run whole; every statement is committed unless the user manages a
//!   transaction.
//! * Navigator, `describe_object` and mutations (`navigator`, `describe`, `mutate`, `catalog` over the
//!   `RDB$` tables; a row is keyed by the columns the caller names, or by its `RDB$DB_KEY`). The plan of
//!   a statement is `describe_object` with `{"kind": "plan", "sql": ..}`.
//!
//! Not supported: embedded mode (a host is always needed), `Legacy_Auth` and Firebird 2.x, ChaCha wire
//! encryption (a server that offers only it must also offer Arc4), `CREATE DATABASE` through a
//! connection, Firebird 6 schemas.

mod catalog;
mod config;
mod conn;
mod convert;
mod describe;
mod mutate;
mod navigator;
mod query;
mod sql;

use conn::{FbCanceller, FbConnection};
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, OperationId, QueryRequest,
    SqlDialectInfo,
};
use engine_driver_kit::{BackendError, ConnectRequest, DriverBackend, MutationOutcome, OperationGuard, QueryOutput};

const DRIVER: &str = "firebird";

/// The capabilities the driver advertises: exactly what it implements.
fn capabilities() -> DriverCapabilities {
    let mut capabilities = DriverCapabilities::new(
        DRIVER,
        "Firebird",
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
    capabilities.uri_schemes = ["firebird"].map(String::from).into();
    capabilities.editors = vec!["sql".into()];
    capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
    // Firebird before 6 has no schemas (6 adds them; not built here).
    capabilities.sql_dialect = Some(SqlDialectInfo {
        identifier_quote: "\"".into(),
        string_literal_quote: "'".into(),
        supports_schemas: false,
        database_qualified_names: false,
        like_requires_text_cast: false,
        string_backslash_escapes: false,
        double_quote_identifiers: true,
        bracket_identifiers: false,
    });
    capabilities
}

/// Firebird backend.
struct Firebird;

impl DriverBackend for Firebird {
    type Connection = FbConnection;
    type PageContext = ();
    type Canceller = FbCanceller;

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn connect(request: &ConnectRequest) -> Result<FbConnection, BackendError> {
        FbConnection::connect(&request.uri)
    }

    fn disconnect(connection: &FbConnection) {
        connection.close();
    }

    fn list_nav_nodes(connection: &FbConnection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &FbConnection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(connection: &FbConnection) -> Result<FbCanceller, BackendError> {
        Ok(connection.canceller())
    }

    /// Asks the server to stop the running statement; takes no lock.
    fn cancel(canceller: &FbCanceller, _operation_id: OperationId) -> Result<(), BackendError> {
        canceller.cancel()
    }

    fn mutate(
        connection: &FbConnection,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        mutate::mutate(connection, request, operation)
    }

    fn describe_object(
        connection: &FbConnection,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(Firebird; cancel_operation, mutate, describe_object);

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
        assert_eq!(capabilities.driver, "firebird");
        assert_eq!(capabilities.display_name, "Firebird");
        assert_eq!(capabilities.uri_schemes, ["firebird"]);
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
        assert!(!dialect.supports_schemas && !dialect.database_qualified_names);
        assert!(dialect.double_quote_identifiers && !dialect.bracket_identifiers);
        assert_eq!(dialect.identifier_quote, "\"");
        for kind in [
            "database", "table", "view", "system_table", "function", "procedure", "trigger", "sequence", "package", "domain", "exception", "column",
        ] {
            assert!(capabilities.navigator_kinds.iter().any(|k| k == kind), "{kind}");
        }
    }
}
