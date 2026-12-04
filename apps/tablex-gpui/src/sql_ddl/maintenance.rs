//! The navigator's Maintenance menu: which operations a dialect runs on a table, a schema or a
//! database, and their statements (VACUUM, ANALYZE and REINDEX of PostgreSQL; OPTIMIZE, ANALYZE,
//! CHECK and REPAIR of MySQL and MariaDB; the database-level VACUUM, ANALYZE and REINDEX of
//! SQLite; VACUUM, ANALYZE and CHECKPOINT of DuckDB).
//!
//! These are not structure changes: they are not reviewed as a change-set (a transaction around a
//! `VACUUM` is refused by PostgreSQL) and they answer with rows (`CHECK TABLE`). The app runs
//! them as the script of a SQL tab on the connection's own session, in autocommit, where the
//! result lands in the tab's result area.

use super::{ident, table_sql, DdlDialect, DdlError, TableId};

/// What a Maintenance menu is opened on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MaintenanceScope {
    Table,
    Schema,
    Database,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MaintenanceOp {
    Vacuum,
    VacuumAnalyze,
    Analyze,
    Reindex,
    Optimize,
    Check,
    Repair,
    Checkpoint,
}

impl MaintenanceOp {
    #[cfg(test)]
    pub const ALL: [Self; 8] = [Self::Vacuum, Self::VacuumAnalyze, Self::Analyze, Self::Reindex, Self::Optimize, Self::Check, Self::Repair, Self::Checkpoint];

    /// The statement's leading words.
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Vacuum => "VACUUM",
            Self::VacuumAnalyze => "VACUUM ANALYZE",
            Self::Analyze => "ANALYZE",
            Self::Reindex => "REINDEX",
            Self::Optimize => "OPTIMIZE",
            Self::Check => "CHECK",
            Self::Repair => "REPAIR",
            Self::Checkpoint => "CHECKPOINT",
        }
    }

    pub fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Vacuum => t!("menu.maintenance_vacuum"),
            Self::VacuumAnalyze => t!("menu.maintenance_vacuum_analyze"),
            Self::Analyze => t!("menu.maintenance_analyze"),
            Self::Reindex => t!("menu.maintenance_reindex"),
            Self::Optimize => t!("menu.maintenance_optimize"),
            Self::Check => t!("menu.maintenance_check"),
            Self::Repair => t!("menu.maintenance_repair"),
            Self::Checkpoint => t!("menu.maintenance_checkpoint"),
        }
    }

    pub fn selector(self) -> &'static str {
        match self {
            Self::Vacuum => "maintenance-vacuum",
            Self::VacuumAnalyze => "maintenance-vacuum-analyze",
            Self::Analyze => "maintenance-analyze",
            Self::Reindex => "maintenance-reindex",
            Self::Optimize => "maintenance-optimize",
            Self::Check => "maintenance-check",
            Self::Repair => "maintenance-repair",
            Self::Checkpoint => "maintenance-checkpoint",
        }
    }
}

/// What an operation runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaintenanceTarget {
    /// One or several tables.
    Tables(Vec<TableId>),
    /// A schema by name.
    Schema(String),
    /// A database by name (the one the statements run in).
    Database(String),
}

fn unsupported(d: &dyn DdlDialect, op: MaintenanceOp, what: &str) -> DdlError {
    DdlError::Unsupported(format!("{} has no {} {what}.", d.label(), op.keyword()))
}

/// One statement per table: `<head> <table>`.
fn per_table(d: &dyn DdlDialect, head: &str, tables: &[TableId]) -> Result<Vec<String>, DdlError> {
    if tables.is_empty() {
        return Err(DdlError::Invalid("No table to run it on.".into()));
    }
    tables.iter().map(|table| Ok(format!("{head} {}", table_sql(d, table)?))).collect()
}

/// One statement naming every table: `<head> a, b`.
fn one_for_all(d: &dyn DdlDialect, head: &str, tables: &[TableId]) -> Result<Vec<String>, DdlError> {
    if tables.is_empty() {
        return Err(DdlError::Invalid("No table to run it on.".into()));
    }
    let names: Result<Vec<String>, DdlError> = tables.iter().map(|table| table_sql(d, table)).collect();
    Ok(vec![format!("{head} {}", names?.join(", "))])
}

// ---- PostgreSQL ---------------------------------------------------------------------------------------

pub(super) fn postgres_ops(scope: MaintenanceScope) -> &'static [MaintenanceOp] {
    use MaintenanceOp::*;
    match scope {
        MaintenanceScope::Table | MaintenanceScope::Database => &[Vacuum, VacuumAnalyze, Analyze, Reindex],
        // Only REINDEX has a schema form; VACUUM and ANALYZE take a table or the whole database.
        MaintenanceScope::Schema => &[Reindex],
    }
}

pub(super) fn postgres_statements(d: &dyn DdlDialect, op: MaintenanceOp, target: &MaintenanceTarget) -> Result<Vec<String>, DdlError> {
    use MaintenanceOp::*;
    match (target, op) {
        (MaintenanceTarget::Tables(tables), Vacuum | VacuumAnalyze | Analyze) => per_table(d, op.keyword(), tables),
        (MaintenanceTarget::Tables(tables), Reindex) => per_table(d, "REINDEX TABLE", tables),
        (MaintenanceTarget::Schema(name), Reindex) => Ok(vec![format!("REINDEX SCHEMA {}", ident(d, "schema", name)?)]),
        (MaintenanceTarget::Database(_), Vacuum | VacuumAnalyze | Analyze) => Ok(vec![op.keyword().to_owned()]),
        (MaintenanceTarget::Database(name), Reindex) => Ok(vec![format!("REINDEX DATABASE {}", ident(d, "database", name)?)]),
        _ => Err(unsupported(d, op, "for this")),
    }
}

// ---- MySQL and MariaDB -------------------------------------------------------------------------------------

pub(super) fn mysql_ops(scope: MaintenanceScope) -> &'static [MaintenanceOp] {
    use MaintenanceOp::*;
    match scope {
        MaintenanceScope::Table => &[Optimize, Analyze, Check, Repair],
        // No statement of these takes a database: they list tables.
        MaintenanceScope::Schema | MaintenanceScope::Database => &[],
    }
}

pub(super) fn mysql_statements(d: &dyn DdlDialect, op: MaintenanceOp, target: &MaintenanceTarget) -> Result<Vec<String>, DdlError> {
    use MaintenanceOp::*;
    match (target, op) {
        // One statement for all the tables: the server answers with one row per table.
        (MaintenanceTarget::Tables(tables), Optimize | Analyze | Check | Repair) => one_for_all(d, &format!("{} TABLE", op.keyword()), tables),
        _ => Err(unsupported(d, op, "for this")),
    }
}

// ---- SQLite -----------------------------------------------------------------------------------------------

pub(super) fn sqlite_ops(scope: MaintenanceScope) -> &'static [MaintenanceOp] {
    use MaintenanceOp::*;
    match scope {
        // `VACUUM` rebuilds the whole file: it has no table form.
        MaintenanceScope::Table => &[Analyze, Reindex],
        MaintenanceScope::Database => &[Vacuum, Analyze, Reindex],
        MaintenanceScope::Schema => &[],
    }
}

pub(super) fn sqlite_statements(d: &dyn DdlDialect, op: MaintenanceOp, target: &MaintenanceTarget) -> Result<Vec<String>, DdlError> {
    use MaintenanceOp::*;
    match (target, op) {
        (MaintenanceTarget::Tables(tables), Analyze | Reindex) => per_table(d, op.keyword(), tables),
        (MaintenanceTarget::Database(name), Vacuum | Analyze) => Ok(vec![format!("{} {}", op.keyword(), ident(d, "database", name)?)]),
        // REINDEX takes a collation, table or index, never a schema: bare, it rebuilds every index.
        (MaintenanceTarget::Database(_), Reindex) => Ok(vec!["REINDEX".to_owned()]),
        _ => Err(unsupported(d, op, "for this")),
    }
}

// ---- DuckDB -----------------------------------------------------------------------------------------------

pub(super) fn duckdb_ops(scope: MaintenanceScope) -> &'static [MaintenanceOp] {
    use MaintenanceOp::*;
    match scope {
        MaintenanceScope::Table => &[Analyze],
        MaintenanceScope::Database => &[Vacuum, Analyze, Checkpoint],
        MaintenanceScope::Schema => &[],
    }
}

pub(super) fn duckdb_statements(d: &dyn DdlDialect, op: MaintenanceOp, target: &MaintenanceTarget) -> Result<Vec<String>, DdlError> {
    use MaintenanceOp::*;
    match (target, op) {
        (MaintenanceTarget::Tables(tables), Analyze) => per_table(d, "ANALYZE", tables),
        (MaintenanceTarget::Database(_), Vacuum | Analyze) => Ok(vec![op.keyword().to_owned()]),
        (MaintenanceTarget::Database(name), Checkpoint) => Ok(vec![format!("CHECKPOINT {}", ident(d, "database", name)?)]),
        _ => Err(unsupported(d, op, "for this")),
    }
}

// ---- Oracle -----------------------------------------------------------------------------------------------

pub(super) fn oracle_ops(scope: MaintenanceScope) -> &'static [MaintenanceOp] {
    use MaintenanceOp::*;
    match scope {
        // Gather optimizer statistics (DBMS_STATS) of a table or of every table of a schema.
        MaintenanceScope::Table | MaintenanceScope::Schema => &[Analyze],
        MaintenanceScope::Database => &[],
    }
}

/// `CALL DBMS_STATS.GATHER_TABLE_STATS('owner', 'table')`: the names are the catalog's own, so they are string literals, not quoted
/// identifiers. A table with no schema is the session user's.
pub(super) fn oracle_statements(d: &dyn DdlDialect, op: MaintenanceOp, target: &MaintenanceTarget) -> Result<Vec<String>, DdlError> {
    use MaintenanceOp::*;
    let owner = |schema: Option<&str>| schema.filter(|schema| !schema.is_empty()).map_or_else(|| "USER".to_owned(), |schema| super::literal(d, schema));
    match (target, op) {
        (MaintenanceTarget::Tables(tables), Analyze) => {
            if tables.is_empty() {
                return Err(DdlError::Invalid("No table to run it on.".into()));
            }
            tables
                .iter()
                .map(|table| {
                    ident(d, "table", &table.name)?;
                    Ok(format!("CALL DBMS_STATS.GATHER_TABLE_STATS({}, {})", owner(table.schema.as_deref()), super::literal(d, &table.name)))
                })
                .collect()
        }
        (MaintenanceTarget::Schema(name), Analyze) => {
            ident(d, "schema", name)?;
            Ok(vec![format!("CALL DBMS_STATS.GATHER_SCHEMA_STATS({})", super::literal(d, name))])
        }
        _ => Err(unsupported(d, op, "for this")),
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::connections::ConnectionKind::{self, Clickhouse, Duckdb, Mariadb, Mongodb, Mssql, Mysql, Postgres, Sqlite};

    fn tables(names: &[&str], schema: Option<&str>) -> MaintenanceTarget {
        MaintenanceTarget::Tables(names.iter().map(|name| TableId { schema: schema.map(str::to_owned), name: (*name).to_owned() }).collect())
    }

    fn sql(kind: ConnectionKind, op: MaintenanceOp, target: &MaintenanceTarget) -> Vec<String> {
        dialect_for(kind).unwrap().maintenance_statements(op, target).unwrap_or_else(|error| panic!("{kind:?} {op:?}: {error}"))
    }

    fn ops(kind: ConnectionKind, scope: MaintenanceScope) -> Vec<MaintenanceOp> {
        dialect_for(kind).map(|dialect| dialect.maintenance_ops(scope).to_vec()).unwrap_or_default()
    }

    #[test]
    fn postgres_vacuums_analyzes_and_reindexes_a_table_a_schema_and_a_database() {
        let two = tables(&["orders", "items"], Some("shop"));
        assert_eq!(sql(Postgres, MaintenanceOp::Vacuum, &two), ["VACUUM \"shop\".\"orders\"", "VACUUM \"shop\".\"items\""]);
        assert_eq!(sql(Postgres, MaintenanceOp::VacuumAnalyze, &two), ["VACUUM ANALYZE \"shop\".\"orders\"", "VACUUM ANALYZE \"shop\".\"items\""]);
        assert_eq!(sql(Postgres, MaintenanceOp::Analyze, &two), ["ANALYZE \"shop\".\"orders\"", "ANALYZE \"shop\".\"items\""]);
        assert_eq!(sql(Postgres, MaintenanceOp::Reindex, &two), ["REINDEX TABLE \"shop\".\"orders\"", "REINDEX TABLE \"shop\".\"items\""]);
        assert_eq!(sql(Postgres, MaintenanceOp::Reindex, &MaintenanceTarget::Schema("sh\"op".into())), ["REINDEX SCHEMA \"sh\"\"op\""]);
        let database = MaintenanceTarget::Database("warehouse".into());
        assert_eq!(sql(Postgres, MaintenanceOp::Vacuum, &database), ["VACUUM"]);
        assert_eq!(sql(Postgres, MaintenanceOp::VacuumAnalyze, &database), ["VACUUM ANALYZE"]);
        assert_eq!(sql(Postgres, MaintenanceOp::Analyze, &database), ["ANALYZE"]);
        assert_eq!(sql(Postgres, MaintenanceOp::Reindex, &database), ["REINDEX DATABASE \"warehouse\""]);
        // A schema has only the REINDEX form.
        assert_eq!(ops(Postgres, MaintenanceScope::Schema), [MaintenanceOp::Reindex]);
        assert!(dialect_for(Postgres).unwrap().maintenance_statements(MaintenanceOp::Vacuum, &MaintenanceTarget::Schema("s".into())).is_err());
    }

    #[test]
    fn mysql_and_mariadb_name_every_table_in_one_statement() {
        for kind in [Mysql, Mariadb] {
            let two = tables(&["orders", "items"], Some("shop"));
            assert_eq!(sql(kind, MaintenanceOp::Optimize, &two), ["OPTIMIZE TABLE `shop`.`orders`, `shop`.`items`"]);
            assert_eq!(sql(kind, MaintenanceOp::Analyze, &two), ["ANALYZE TABLE `shop`.`orders`, `shop`.`items`"]);
            assert_eq!(sql(kind, MaintenanceOp::Check, &two), ["CHECK TABLE `shop`.`orders`, `shop`.`items`"]);
            assert_eq!(sql(kind, MaintenanceOp::Repair, &two), ["REPAIR TABLE `shop`.`orders`, `shop`.`items`"]);
            assert_eq!(ops(kind, MaintenanceScope::Table), [MaintenanceOp::Optimize, MaintenanceOp::Analyze, MaintenanceOp::Check, MaintenanceOp::Repair]);
            // No statement takes a database.
            assert!(ops(kind, MaintenanceScope::Database).is_empty() && ops(kind, MaintenanceScope::Schema).is_empty());
            assert!(dialect_for(kind).unwrap().maintenance_statements(MaintenanceOp::Vacuum, &two).is_err());
        }
    }

    #[test]
    fn sqlite_analyzes_and_reindexes_tables_and_vacuums_the_database() {
        let one = tables(&["items"], Some("main"));
        assert_eq!(sql(Sqlite, MaintenanceOp::Analyze, &one), ["ANALYZE \"main\".\"items\""]);
        assert_eq!(sql(Sqlite, MaintenanceOp::Reindex, &one), ["REINDEX \"main\".\"items\""]);
        let database = MaintenanceTarget::Database("main".into());
        assert_eq!(sql(Sqlite, MaintenanceOp::Vacuum, &database), ["VACUUM \"main\""]);
        assert_eq!(sql(Sqlite, MaintenanceOp::Analyze, &database), ["ANALYZE \"main\""]);
        assert_eq!(sql(Sqlite, MaintenanceOp::Reindex, &database), ["REINDEX"]);
        // VACUUM rebuilds the file: it is not a table operation.
        assert_eq!(ops(Sqlite, MaintenanceScope::Table), [MaintenanceOp::Analyze, MaintenanceOp::Reindex]);
        assert_eq!(ops(Sqlite, MaintenanceScope::Database), [MaintenanceOp::Vacuum, MaintenanceOp::Analyze, MaintenanceOp::Reindex]);
        assert!(dialect_for(Sqlite).unwrap().maintenance_statements(MaintenanceOp::Vacuum, &one).is_err());
    }

    #[test]
    fn duckdb_analyzes_tables_and_vacuums_analyzes_and_checkpoints_the_database() {
        let one = tables(&["items"], Some("main"));
        assert_eq!(sql(Duckdb, MaintenanceOp::Analyze, &one), ["ANALYZE \"main\".\"items\""]);
        let database = MaintenanceTarget::Database("shop".into());
        assert_eq!(sql(Duckdb, MaintenanceOp::Vacuum, &database), ["VACUUM"]);
        assert_eq!(sql(Duckdb, MaintenanceOp::Analyze, &database), ["ANALYZE"]);
        assert_eq!(sql(Duckdb, MaintenanceOp::Checkpoint, &database), ["CHECKPOINT \"shop\""]);
        assert_eq!(ops(Duckdb, MaintenanceScope::Table), [MaintenanceOp::Analyze]);
        assert_eq!(ops(Duckdb, MaintenanceScope::Database), [MaintenanceOp::Vacuum, MaintenanceOp::Analyze, MaintenanceOp::Checkpoint]);
    }

    #[test]
    fn clickhouse_and_sql_server_hide_maintenance() {
        for kind in [Clickhouse, Mssql] {
            for scope in [MaintenanceScope::Table, MaintenanceScope::Schema, MaintenanceScope::Database] {
                assert!(ops(kind, scope).is_empty(), "{kind:?} {scope:?}");
            }
        }
        assert!(dialect_for(Mongodb).is_none());
    }

    #[test]
    fn names_are_quoted_and_an_empty_table_list_is_refused() {
        let hostile = tables(&["we\"ird; DROP TABLE x"], Some("a\"b"));
        assert_eq!(sql(Postgres, MaintenanceOp::Analyze, &hostile), ["ANALYZE \"a\"\"b\".\"we\"\"ird; DROP TABLE x\""]);
        assert_eq!(sql(Mysql, MaintenanceOp::Check, &tables(&["we`ird"], Some("d"))), ["CHECK TABLE `d`.`we``ird`"]);
        assert!(dialect_for(Postgres).unwrap().maintenance_statements(MaintenanceOp::Vacuum, &MaintenanceTarget::Tables(Vec::new())).is_err());
    }
}
