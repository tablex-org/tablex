//! Reading the catalog of a side (its tables and their columns and key) and writing the statement its rows are read with.
//!
//! The catalog is read on a session of its own, opened for the read and let go of after it, as Find Data and Schema Compare do; the
//! rows are read by `data_transfer::reader`, one page at a time.

use engine_driver_api::sql::{ConstraintKind, TableColumn, TableProperties};
use engine_driver_host::DriverSession;

use super::super::data_transfer::reader::{Keyset, Query};
use super::super::data_transfer::order::RowOrder;
use super::super::data_transfer::Namespace;
use super::super::results::copy::SqlTarget;
use super::super::schema_compare::read::{describe_one, list_objects, supports_schemas};
use super::super::structure_edit::apply::SessionSpec;
use crate::connections::ConnectionKind;
use crate::sql_table::{BinaryLiteral, SqlDialect};

/// A table as the compare needs it: its columns and the names of its primary key, in key order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct TableInfo {
    pub(in crate::app) columns: Vec<TableColumn>,
    pub(in crate::app) key: Vec<String>,
    /// The columns of each unique constraint and of each unique index that holds for every row (not a partial one).
    pub(in crate::app) unique: Vec<Vec<String>>,
    /// The storage engine of a MySQL or MariaDB table that cannot roll back (MyISAM, MEMORY, ARCHIVE, CSV, Aria even with
    /// `TRANSACTIONAL=1` …): what a failed or stale sync wrote stays written there.
    pub(in crate::app) no_rollback: Option<String>,
    /// The tables its foreign keys refer to (as the driver names them): what a script of many tables orders them by.
    pub(in crate::app) parents: Vec<String>,
}

/// The engine a table's `CREATE TABLE` names when a transaction cannot be rolled back on it; `None`: it can, or the text names none.
pub(in crate::app) fn engine_without_rollback(ddl: &str) -> Option<String> {
    use super::super::data_import::mapping::{engine_of_ddl, is_transactional_engine};
    let engine = engine_of_ddl(ddl)?;
    if is_transactional_engine(&engine) {
        return None;
    }
    // Aria with `TRANSACTIONAL=1` is crash-safe, not transactional: a `ROLLBACK` leaves its rows as they are.
    Some(engine)
}

impl TableInfo {
    /// Whether no two rows share the values of `key`: it holds a whole primary key or unique constraint or index (a key with more columns
    /// than a unique key is unique too).
    pub(in crate::app) fn is_unique(&self, key: &[&str]) -> bool {
        let covers = |columns: &[String]| !columns.is_empty() && columns.iter().all(|column| key.iter().any(|name| name.eq_ignore_ascii_case(column)));
        covers(&self.key) || self.unique.iter().any(|columns| covers(columns))
    }
}

pub(in crate::app) fn info_of(properties: TableProperties) -> TableInfo {
    let from_constraint = properties.keys.iter().flatten().find(|constraint| constraint.kind == ConstraintKind::PrimaryKey).map(|constraint| constraint.columns.clone());
    let key = from_constraint.filter(|columns| !columns.is_empty()).unwrap_or_else(|| properties.columns.iter().filter(|column| column.primary_key).map(|column| column.name.clone()).collect());
    let constraints = properties.keys.iter().flatten().filter(|constraint| constraint.kind == ConstraintKind::Unique).map(|constraint| constraint.columns.clone());
    // A partial unique index (`… WHERE …`) says nothing of the rows it leaves out.
    let indexes = properties.indexes.iter().flatten().filter(|index| index.unique && !index.definition.as_deref().is_some_and(|definition| definition.to_ascii_uppercase().contains(" WHERE "))).map(|index| index.columns.clone());
    let unique = constraints.chain(indexes).collect();
    let no_rollback = properties.ddl.as_deref().and_then(engine_without_rollback);
    let parents = properties.foreign_keys.iter().flatten().map(|foreign| foreign.referenced_table.clone()).collect();
    TableInfo { columns: properties.columns, key, unique, no_rollback, parents }
}

/// [`info_of`] for a table that may have no key of its own: the virtual key the user declared stands for it then (a real key always
/// wins).
pub(in crate::app) fn info_with_virtual_key(mut properties: TableProperties, keys: &[engine_storage::virtual_keys::VirtualKey], place: crate::virtual_keys::Place<'_>) -> TableInfo {
    if !properties.keys.iter().flatten().any(|constraint| constraint.kind == ConstraintKind::PrimaryKey) {
        crate::virtual_keys::apply_row_key(&mut properties.columns, keys, place);
    }
    info_of(properties)
}

/// What the compare asks of a catalog.
pub(in crate::app) trait Catalog: Send {
    /// The tables (not the views), sorted.
    fn tables(&mut self) -> Result<Vec<String>, String>;
    /// `None`: the table is not there.
    fn describe(&mut self, table: &str) -> Result<Option<TableInfo>, String>;
}

struct DriverCatalog {
    session: DriverSession,
    namespace: Namespace,
    supports_schemas: bool,
    /// The virtual keys of the connection: a table with no real key is compared by the one the user declared.
    virtual_keys: Vec<engine_storage::virtual_keys::VirtualKey>,
    /// This session's own SSH tunnel; declared last, it goes after the session has disconnected through it.
    _tunnel: Option<engine_connect::connect::LiveTunnel>,
}

impl Catalog for DriverCatalog {
    fn tables(&mut self) -> Result<Vec<String>, String> {
        let listed = list_objects(&mut self.session, &self.namespace, self.supports_schemas)?;
        let mut names: Vec<String> = listed.into_iter().filter(|(_, view)| !view).map(|(name, _)| name).collect();
        names.sort_by_cached_key(|name| name.to_lowercase());
        Ok(names)
    }

    fn describe(&mut self, table: &str) -> Result<Option<TableInfo>, String> {
        let place = crate::virtual_keys::Place { database: &self.namespace.database, schema: &self.namespace.schema, table };
        Ok(describe_one(&self.session, &self.namespace, self.supports_schemas, table)?.map(|properties| info_with_virtual_key(properties, &self.virtual_keys, place)))
    }
}

impl Drop for DriverCatalog {
    fn drop(&mut self) {
        let _ = self.session.disconnect();
    }
}

/// Where the sessions of a side come from.
pub(in crate::app) enum Access {
    Driver { spec: Box<SessionSpec>, read_only: bool, kind: ConnectionKind, virtual_keys: Vec<engine_storage::virtual_keys::VirtualKey> },
    #[cfg(test)]
    Injected(std::sync::Arc<super::InjectedFeeds>),
}

impl Clone for Access {
    fn clone(&self) -> Self {
        match self {
            Self::Driver { spec, read_only, kind, virtual_keys } => Self::Driver {
                spec: Box::new(SessionSpec {
                    handle: std::sync::Arc::clone(&spec.handle),
                    uri: spec.uri.clone(),
                    saved: spec.saved.clone(),
                    connect_timeout: spec.connect_timeout,
                    tunnel: spec.tunnel.clone(),
                    connector: spec.connector.clone(),
                    prompts: std::sync::Arc::clone(&spec.prompts),
                }),
                read_only: *read_only,
                kind: *kind,
                virtual_keys: virtual_keys.clone(),
            },
            #[cfg(test)]
            Self::Injected(injected) => Self::Injected(std::sync::Arc::clone(injected)),
        }
    }
}

impl Access {
    /// Blocking: a session for the catalog of `namespace`.
    pub(in crate::app) fn catalog(self, namespace: &Namespace) -> Result<Box<dyn Catalog>, String> {
        match self {
            Self::Driver { spec, kind, virtual_keys, .. } => {
                let (session, tunnel) = spec.open()?;
                let supports = supports_schemas(&session, kind);
                Ok(Box::new(DriverCatalog { session, namespace: namespace.clone(), supports_schemas: supports, virtual_keys, _tunnel: tunnel }))
            }
            #[cfg(test)]
            Self::Injected(injected) => Ok((injected.catalog)(namespace)),
        }
    }

    /// Where the rows of `table` of `namespace` are read from.
    pub(in crate::app) fn feed(self, namespace: &Namespace, _table: &str) -> super::run::FeedSource {
        let database = Some(namespace.database.clone()).filter(|database| !database.is_empty());
        match self {
            Self::Driver { spec, read_only, kind, .. } => super::run::FeedSource::Driver { spec, read_only, kind, database },
            #[cfg(test)]
            Self::Injected(injected) => {
                let (namespace, table) = (namespace.clone(), _table.to_owned());
                super::run::FeedSource::Injected(Box::new(move || (injected.feed)(&namespace, &table)))
            }
        }
    }
}

/// The target of the statements written for `kind`.
pub(in crate::app) fn sql_target(kind: ConnectionKind, dialect: SqlDialect) -> SqlTarget {
    SqlTarget { dialect, binary: BinaryLiteral::of(kind, dialect) }
}

/// The statement that reads `columns` (names on this side) of `table`, in the order of `key`, by key where the key allows. `info`
/// gives the types of the key.
pub(in crate::app) fn side_query(kind: ConnectionKind, dialect: SqlDialect, namespace: &Namespace, table: &str, info: &TableInfo, columns: &[&str], key: &[&str]) -> Result<Query, String> {
    let target = sql_target(kind, dialect);
    let schema = Some(namespace.schema.as_str()).filter(|schema| !schema.is_empty());
    let qualified = crate::sql_table::qualified_table(dialect, schema, table).map_err(|error| error.to_string())?;
    let list = columns.iter().map(|name| target.quote(name)).collect::<Result<Vec<_>, _>>()?.join(", ");
    let select = format!("SELECT {list} FROM {qualified}");
    let order = key.iter().map(|name| target.quote(name)).collect::<Result<Vec<_>, _>>()?.join(", ");
    let pairs: Vec<(String, String)> = key
        .iter()
        .map(|name| info.columns.iter().find(|column| column.name == *name || column.name.eq_ignore_ascii_case(name)).map(|column| (column.name.clone(), column.data_type.clone())).ok_or_else(|| (*name).to_owned()))
        .collect::<Result<_, _>>()
        .map_err(|name| t!("data_compare.err_key_missing", column = name).into_owned())?;
    // A key that does not identify a row cannot be paged by key (the rows that share the last key of a page would be skipped) and its
    // pages by offset are not in a total order: a repeated key is what the walk then finds and names.
    let unique = info.is_unique(key);
    let keyset = Keyset::for_table(&select, &pairs, unique, target, kind);
    let database = Some(namespace.database.clone()).filter(|database| !database.is_empty());
    let mut query = Query::new(database, format!("{select} ORDER BY {order}"));
    query.order = match (&keyset, unique) {
        (Some(_), _) => RowOrder::Key,
        (None, true) => RowOrder::UniqueKey,
        (None, false) => RowOrder::Unordered(std::borrow::Cow::Borrowed("the key is not known to be unique")),
    };
    query.keyset = keyset;
    Ok(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> TableInfo {
        let column = |name: &str, data_type: &str, primary_key: bool| TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..TableColumn::default() };
        TableInfo { columns: vec![column("id", "bigint", true), column("name", "text", false), column("score", "double precision", false)], key: vec!["id".into()], unique: vec![vec!["name".into(), "score".into()]], no_rollback: None, parents: vec![] }
    }

    #[test]
    fn the_read_statement_lists_the_compared_columns_and_pages_by_a_key_it_can_compare() {
        let ns = Namespace { connection: "c".into(), database: "shop".into(), schema: "public".into() };
        let query = side_query(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns, "orders", &info(), &["id", "name"], &["id"]).unwrap();
        assert_eq!(query.sql, "SELECT \"id\", \"name\" FROM \"public\".\"orders\" ORDER BY \"id\"");
        assert_eq!(query.database.as_deref(), Some("shop"));
        assert!(query.keyset.is_some() && query.order == RowOrder::Key);
        // A float key has no safe literal: by offset, in the order of the key.
        let by_offset = side_query(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns, "orders", &info(), &["score", "name", "id"], &["id", "score"]).unwrap();
        assert!(by_offset.keyset.is_none() && by_offset.order == RowOrder::UniqueKey);
        assert!(side_query(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns, "orders", &info(), &["id"], &["missing"]).is_err());
        // A key no primary key or unique constraint holds is read by offset, whatever its type; a longer key that holds one is unique.
        let loose = side_query(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns, "orders", &info(), &["name"], &["name"]).unwrap();
        assert!(loose.keyset.is_none() && matches!(loose.order, RowOrder::Unordered(_)));
        assert!(info().is_unique(&["id"]) && info().is_unique(&["score", "id", "name"]) && info().is_unique(&["NAME", "score"]) && !info().is_unique(&["name"]) && !info().is_unique(&[]));
        // MySQL names a table by its database.
        let mysql_ns = Namespace { connection: "c".into(), database: "shop".into(), schema: String::new() };
        let mysql = side_query(ConnectionKind::Mysql, SqlDialect::MYSQL, &mysql_ns, "orders", &info(), &["id"], &["id"]).unwrap();
        assert_eq!(mysql.sql, "SELECT `id` FROM `orders` ORDER BY `id`");
    }

    #[test]
    fn a_table_whose_engine_cannot_roll_back_is_known_from_its_create_statement() {
        let engine = |ddl: &str| engine_without_rollback(ddl);
        let table = |options: &str| format!("CREATE TABLE `t` (\n  `id` int NOT NULL\n) {options}");
        for (options, expected) in [
            ("ENGINE=MyISAM DEFAULT CHARSET=utf8mb4", Some("MyISAM")),
            ("ENGINE=MEMORY", Some("MEMORY")),
            ("ENGINE=ARCHIVE", Some("ARCHIVE")),
            ("ENGINE=CSV", Some("CSV")),
            ("ENGINE=Aria DEFAULT CHARSET=utf8mb4", Some("Aria")),
            ("ENGINE=Aria TRANSACTIONAL=0", Some("Aria")),
            // Crash-safe is not rollback-capable: the rows an Aria table was given stay after a ROLLBACK.
            ("ENGINE=Aria TRANSACTIONAL=1", Some("Aria")),
            ("ENGINE=InnoDB DEFAULT CHARSET=utf8mb4", None),
            ("ENGINE = innodb", None),
            ("ENGINE=ROCKSDB", None),
            // A comment that says engine=InnoDB on a MyISAM table, or transactional=1 on an Aria one, answers nothing.
            ("ENGINE=MyISAM COMMENT='engine=InnoDB transactional=1'", Some("MyISAM")),
            ("ENGINE=Aria COMMENT='TRANSACTIONAL=1'", Some("Aria")),
            ("ENGINE=ARIA TRANSACTIONAL=1 PAGE_CHECKSUM=1", Some("ARIA")),
        ] {
            assert_eq!(engine(&table(options)).as_deref(), expected, "{options}");
        }
        // PostgreSQL and the others have no ENGINE: nothing to warn of.
        assert_eq!(engine("CREATE TABLE t (id integer)"), None);
        let properties = TableProperties { columns: info().columns, ddl: Some(table("ENGINE=MyISAM")), ..TableProperties::default() };
        assert_eq!(info_of(properties).no_rollback.as_deref(), Some("MyISAM"));
        assert_eq!(info_of(TableProperties { columns: info().columns, ..TableProperties::default() }).no_rollback, None);
    }

    #[test]
    fn a_table_without_a_key_is_compared_by_its_virtual_key_and_a_real_key_wins() {
        use engine_storage::virtual_keys::{Kind, VirtualKey};
        let virtual_key = |kind: Kind, columns: &[&str]| VirtualKey {
            id: 1,
            database: "shop".into(),
            schema: "public".into(),
            table: "t".into(),
            kind,
            name: "vk".into(),
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            ref_database: String::new(),
            ref_schema: String::new(),
            ref_table: String::new(),
            ref_columns: Vec::new(),
        };
        let place = crate::virtual_keys::Place { database: "shop", schema: "public", table: "t" };
        let mut keyless = info().columns;
        keyless.iter_mut().for_each(|column| column.primary_key = false);
        let properties = TableProperties { columns: keyless, ..TableProperties::default() };
        assert!(info_of(properties.clone()).key.is_empty(), "no key: the compare cannot pair the rows");
        let by_virtual = info_with_virtual_key(properties.clone(), &[virtual_key(Kind::Primary, &["name", "id"])], place);
        assert!(by_virtual.is_unique(&["id", "name"]), "{:?}", by_virtual.key);
        assert_eq!(by_virtual.key.len(), 2);
        // Another table's key, or a real constraint, changes nothing.
        let elsewhere = crate::virtual_keys::Place { table: "other", ..place };
        assert!(info_with_virtual_key(properties.clone(), &[virtual_key(Kind::Primary, &["id"])], elsewhere).key.is_empty());
        let real = TableProperties { columns: info().columns, ..TableProperties::default() };
        assert_eq!(info_with_virtual_key(real, &[virtual_key(Kind::Primary, &["name"])], place).key, ["id"]);
        let constrained = TableProperties {
            keys: Some(vec![engine_driver_api::sql::TableConstraint { name: "pk".into(), kind: ConstraintKind::PrimaryKey, columns: vec!["id".into()], definition: None }]),
            ..properties
        };
        assert_eq!(info_with_virtual_key(constrained, &[virtual_key(Kind::Primary, &["name"])], place).key, ["id"]);
    }

    #[test]
    fn the_key_is_the_primary_key_constraint_else_the_flagged_columns() {
        let mut properties = TableProperties { columns: info().columns, ..TableProperties::default() };
        assert_eq!(info_of(properties.clone()).key, ["id"]);
        // Unique constraints and indexes are remembered; a partial index and a plain one are not.
        properties.indexes = Some(vec![
            engine_driver_api::sql::TableIndex { name: "u".into(), columns: vec!["name".into()], unique: true, primary: false, method: None, definition: Some("CREATE UNIQUE INDEX u ON t (name)".into()) },
            engine_driver_api::sql::TableIndex { name: "p".into(), columns: vec!["score".into()], unique: true, primary: false, method: None, definition: Some("CREATE UNIQUE INDEX p ON t (score) WHERE score > 0".into()) },
            engine_driver_api::sql::TableIndex { name: "n".into(), columns: vec!["id".into()], unique: false, primary: false, method: None, definition: None },
        ]);
        assert_eq!(info_of(properties.clone()).unique, [vec!["name".to_owned()]]);
        properties.keys = Some(vec![engine_driver_api::sql::TableConstraint { name: "pk".into(), kind: ConstraintKind::PrimaryKey, columns: vec!["name".into(), "id".into()], definition: None }]);
        assert_eq!(info_of(properties).key, ["name", "id"]);
    }
}
