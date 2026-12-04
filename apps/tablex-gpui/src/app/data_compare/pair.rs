//! One compare made of what a worker thread is given: the two ends (a namespace and the way to open sessions on it), a pair of tables or a
//! pair of queries. The tab's Compare button, the many-tables run and the saved tasks all build their compare here.
//!
//! Blocking throughout: call it off the UI thread.

use std::collections::HashSet;
use std::sync::Arc;

use engine_driver_api::sql::TableColumn;

use super::super::data_transfer::order::RowOrder;
use super::super::data_transfer::reader::{PageFeed, Query};
use super::super::data_transfer::Namespace;
use super::super::structure_edit::apply::ApplyControl;
use super::core::script::ScriptTarget;
use super::core::{build_mapping, CompareError, Mapping, Tally};
use super::read::{side_query, sql_target, Access, TableInfo};
use super::run::{self, Done, Job, Mode, SideJob};
use super::view::Setup;
use crate::connections::ConnectionKind;
use crate::sql_table::SqlDialect;

/// What a worker needs of one side: where it is and how to open sessions on it.
#[derive(Clone)]
pub(in crate::app) struct End {
    pub(in crate::app) namespace: Namespace,
    pub(in crate::app) kind: ConnectionKind,
    pub(in crate::app) dialect: SqlDialect,
    /// The connection's name, for the labels.
    pub(in crate::app) connection_name: String,
    pub(in crate::app) access: Access,
}

impl End {
    pub(in crate::app) fn spec(&self) -> SideSpec<'_> {
        SideSpec { namespace: &self.namespace, kind: self.kind, dialect: self.dialect, connection_name: &self.connection_name }
    }
}

/// The part of an [`End`] the statements are written from.
#[derive(Clone, Copy)]
pub(in crate::app) struct SideSpec<'a> {
    pub(in crate::app) namespace: &'a Namespace,
    pub(in crate::app) kind: ConnectionKind,
    pub(in crate::app) dialect: SqlDialect,
    pub(in crate::app) connection_name: &'a str,
}

/// What is compared besides the tables: the key (empty: the source table's own), the columns left out and the float tolerance.
#[derive(Clone, Default)]
pub(in crate::app) struct Options {
    pub(in crate::app) key: Vec<String>,
    pub(in crate::app) excluded: HashSet<String>,
    pub(in crate::app) tolerance: f64,
}

/// The mapping and everything the walk and the script need of one pair of tables.
pub(in crate::app) struct Prepared {
    pub(in crate::app) mapping: Mapping,
    pub(in crate::app) setup: Setup,
    /// The tables the target table refers to (foreign keys).
    pub(in crate::app) parents: Vec<String>,
}

/// The mapping and the setup of two tables whose catalogs are read.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn build(
    source: SideSpec<'_>,
    source_table: &str,
    source_info: &TableInfo,
    target: SideSpec<'_>,
    target_table: &str,
    target_info: &TableInfo,
    options: &Options,
) -> Result<(Mapping, Setup), String> {
    let key = if options.key.is_empty() { source_info.key.clone() } else { options.key.clone() };
    let mapping = build_mapping(source.kind, &source_info.columns, target.kind, &target_info.columns, &key, &options.excluded, options.tolerance)?;
    let plan = &mapping.plan;
    let source_columns: Vec<&str> = plan.columns.iter().map(|column| column.source_name.as_str()).collect();
    let target_columns: Vec<&str> = plan.columns.iter().map(|column| column.name.as_str()).collect();
    let source_key: Vec<&str> = plan.key.iter().map(|at| plan.columns[*at].source_name.as_str()).collect();
    let target_key: Vec<&str> = plan.key.iter().map(|at| plan.columns[*at].name.as_str()).collect();
    let source_query = side_query(source.kind, source.dialect, source.namespace, source_table, source_info, &source_columns, &source_key)?;
    let target_query = side_query(target.kind, target.dialect, target.namespace, target_table, target_info, &target_columns, &target_key)?;
    let schema = Some(target.namespace.schema.as_str()).filter(|schema| !schema.is_empty());
    let table = crate::sql_table::qualified_table(target.dialect, schema, target_table).map_err(|error| error.to_string())?;
    let setup = Setup {
        source: source.namespace.clone(),
        source_table: source_table.to_owned(),
        source_query,
        target: target.namespace.clone(),
        target_table: target_table.to_owned(),
        target_query,
        no_rollback: target_info.no_rollback.clone(),
        script_target: ScriptTarget { sql: sql_target(target.kind, target.dialect), table, kind: target.kind },
        target_label: format!("{} \u{00B7} {} \u{00B7} {target_table}", target.connection_name, target.namespace.label()),
    };
    Ok((mapping, setup))
}

fn describe(catalog: &mut dyn super::read::Catalog, table: &str) -> Result<TableInfo, String> {
    catalog.describe(table)?.ok_or_else(|| t!("data_compare.table_gone").into_owned())
}

/// Reads the catalogs of both tables and builds their compare. The catalogs may be kept by the caller for many pairs.
pub(in crate::app) fn prepare(
    source: &End,
    source_catalog: &mut dyn super::read::Catalog,
    source_table: &str,
    target: &End,
    target_catalog: &mut dyn super::read::Catalog,
    target_table: &str,
    options: &Options,
) -> Result<Prepared, String> {
    let (source_info, target_info) = (describe(source_catalog, source_table)?, describe(target_catalog, target_table)?);
    let (mapping, setup) = build(source.spec(), source_table, &source_info, target.spec(), target_table, &target_info, options)?;
    Ok(Prepared { mapping, setup, parents: target_info.parents })
}

/// The job that walks `setup`'s two statements.
pub(in crate::app) fn job(source: &End, target: &End, prepared: &Prepared, mode: Mode, control: Arc<ApplyControl>, keep: usize) -> Job {
    let setup = &prepared.setup;
    Job {
        plan: prepared.mapping.plan.clone(),
        source: SideJob { source: source.access.clone().feed(&source.namespace, &setup.source_table), query: setup.source_query.clone() },
        target: SideJob { source: target.access.clone().feed(&target.namespace, &setup.target_table), query: setup.target_query.clone() },
        mode,
        control,
        spill_dir: super::core::spill::default_parent(),
        keep,
    }
}

/// A pair of tables from nothing: catalogs, mapping, walk. What a task and the tab's table of many do for each pair.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn compare_tables(
    source: &End,
    source_table: &str,
    target: &End,
    target_table: &str,
    options: &Options,
    mode: Mode,
    control: &Arc<ApplyControl>,
    keep: usize,
    progress: &(dyn Fn(&Tally) + Sync),
) -> Result<(Prepared, Done), CompareError> {
    let mut source_catalog = source.access.clone().catalog(&source.namespace).map_err(CompareError::Failed)?;
    let mut target_catalog = target.access.clone().catalog(&target.namespace).map_err(CompareError::Failed)?;
    let prepared = prepare(source, &mut *source_catalog, source_table, target, &mut *target_catalog, target_table, options).map_err(CompareError::Failed)?;
    drop((source_catalog, target_catalog));
    let done = run::run(job(source, target, &prepared, mode, Arc::clone(control), keep), progress)?;
    Ok((prepared, done))
}

// ---- two queries -------------------------------------------------------------------------------------------------

/// The text of a query as it can sit inside parentheses: no closing `;`, and a line end before the `)` so a `--` comment at its end
/// cannot swallow it.
fn inner(sql: &str) -> Result<&str, String> {
    let sql = sql.trim().trim_end_matches(';').trim();
    if sql.is_empty() {
        return Err(t!("data_compare.err_query_empty").into_owned());
    }
    Ok(sql)
}

/// The statement that reads `columns` of the query `sql` in the order of `key`: the query as a derived table, so whatever it says of its
/// own order or its own columns stays inside.
pub(in crate::app) fn query_statement(side: SideSpec<'_>, sql: &str, columns: &[&str], key: &[&str]) -> Result<Query, String> {
    let target = sql_target(side.kind, side.dialect);
    let quote = |names: &[&str]| names.iter().map(|name| target.quote(name)).collect::<Result<Vec<_>, _>>().map(|names| names.join(", "));
    let text = format!("SELECT {} FROM (\n{}\n) tablex_compare ORDER BY {}", quote(columns)?, inner(sql)?, quote(key)?);
    let database = Some(side.namespace.database.clone()).filter(|database| !database.is_empty());
    let mut query = Query::new(database, text);
    // The key is the user's word that it identifies a row: pages by offset in its order (a repeated key is then found and named).
    query.order = RowOrder::UniqueKey;
    Ok(query)
}

/// The columns a query returns (name and type as the driver reports them), from a read of its first row.
pub(in crate::app) fn query_columns(end: &End, sql: &str, control: &Arc<ApplyControl>) -> Result<Vec<TableColumn>, String> {
    let sql = inner(sql)?;
    let mut feed = end.access.clone().feed(&end.namespace, sql).open(control)?;
    let database = Some(end.namespace.database.clone()).filter(|database| !database.is_empty());
    let page = feed.fetch(&Query::new(database, sql.to_owned()), 0, 1).map_err(|error| error.to_string());
    feed.end_table();
    let columns = page?.columns;
    let mut seen = HashSet::new();
    let mut found = Vec::with_capacity(columns.len());
    for column in columns {
        if !seen.insert(column.name.to_lowercase()) {
            return Err(t!("data_compare.err_query_duplicate_column", column = column.name).into_owned());
        }
        found.push(TableColumn { name: column.name, data_type: column.data_type, nullable: true, ..TableColumn::default() });
    }
    if found.is_empty() {
        return Err(t!("data_compare.err_query_no_columns").into_owned());
    }
    Ok(found)
}

/// The mapping and setup of two queries whose columns are known; `key` names columns of the source.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn build_queries(
    source: SideSpec<'_>,
    source_sql: &str,
    source_columns: &[TableColumn],
    target: SideSpec<'_>,
    target_sql: &str,
    target_columns: &[TableColumn],
    options: &Options,
) -> Result<(Mapping, Setup), String> {
    let mapping = build_mapping(source.kind, source_columns, target.kind, target_columns, &options.key, &options.excluded, options.tolerance)?;
    let plan = &mapping.plan;
    let source_names: Vec<&str> = plan.columns.iter().map(|column| column.source_name.as_str()).collect();
    let target_names: Vec<&str> = plan.columns.iter().map(|column| column.name.as_str()).collect();
    let source_key: Vec<&str> = plan.key.iter().map(|at| plan.columns[*at].source_name.as_str()).collect();
    let target_key: Vec<&str> = plan.key.iter().map(|at| plan.columns[*at].name.as_str()).collect();
    let source_query = query_statement(source, source_sql, &source_names, &source_key)?;
    let target_query = query_statement(target, target_sql, &target_names, &target_key)?;
    let label = t!("data_compare.query_label").into_owned();
    let setup = Setup {
        source: source.namespace.clone(),
        source_table: label.clone(),
        source_query,
        target: target.namespace.clone(),
        target_table: label.clone(),
        target_query,
        no_rollback: None,
        // Never written to: a compare of queries makes no script.
        script_target: ScriptTarget { sql: sql_target(target.kind, target.dialect), table: String::new(), kind: target.kind },
        target_label: format!("{} \u{00B7} {} \u{00B7} {label}", target.connection_name, target.namespace.label()),
    };
    Ok((mapping, setup))
}

/// Two queries from nothing: their columns are read, then walked. What a task does.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn compare_queries(
    source: &End,
    source_sql: &str,
    target: &End,
    target_sql: &str,
    options: &Options,
    mode: Mode,
    control: &Arc<ApplyControl>,
    keep: usize,
    progress: &(dyn Fn(&Tally) + Sync),
) -> Result<(Prepared, Done), CompareError> {
    let source_columns = query_columns(source, source_sql, control).map_err(CompareError::Failed)?;
    let target_columns = query_columns(target, target_sql, control).map_err(CompareError::Failed)?;
    let (mapping, setup) = build_queries(source.spec(), source_sql, &source_columns, target.spec(), target_sql, &target_columns, options).map_err(CompareError::Failed)?;
    let prepared = Prepared { mapping, setup, parents: Vec::new() };
    let done = run::run(job(source, target, &prepared, mode, Arc::clone(control), keep), progress)?;
    Ok((prepared, done))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(kind: ConnectionKind, dialect: SqlDialect, namespace: &Namespace) -> SideSpec<'_> {
        SideSpec { namespace, kind, dialect, connection_name: "c" }
    }

    #[test]
    fn a_query_is_read_as_a_derived_table_in_the_order_of_the_key() {
        let ns = Namespace { connection: "c".into(), database: "shop".into(), schema: "public".into() };
        let query = query_statement(side(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns), "SELECT id, name FROM t WHERE a = 1; ", &["id", "name"], &["id"]).unwrap();
        assert_eq!(query.sql, "SELECT \"id\", \"name\" FROM (\nSELECT id, name FROM t WHERE a = 1\n) tablex_compare ORDER BY \"id\"");
        assert_eq!((query.database.as_deref(), query.keyset.is_none(), query.order == RowOrder::UniqueKey), (Some("shop"), true, true));
        // A comment at the end of the query cannot swallow the closing parenthesis.
        let commented = query_statement(side(ConnectionKind::Mysql, SqlDialect::MYSQL, &ns), "SELECT 1 AS id -- one", &["id"], &["id"]).unwrap();
        assert!(commented.sql.contains("-- one\n) tablex_compare ORDER BY `id`"), "{}", commented.sql);
        assert!(query_statement(side(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns), " ; ", &["id"], &["id"]).is_err());
    }

    #[test]
    fn two_queries_map_by_the_names_of_their_result_columns() {
        let ns = Namespace { connection: "c".into(), database: "d".into(), schema: String::new() };
        let column = |name: &str, data_type: &str| TableColumn { name: name.into(), data_type: data_type.into(), nullable: true, ..TableColumn::default() };
        let source = [column("id", "int8"), column("name", "text"), column("only_here", "text")];
        let target = [column("ID", "int4"), column("name", "varchar")];
        let options = Options { key: vec!["id".into()], ..Options::default() };
        let (mapping, setup) = build_queries(side(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns), "SELECT * FROM a", &source, side(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns), "SELECT * FROM b", &target, &options).unwrap();
        assert_eq!(mapping.plan.columns.iter().map(|column| column.source_name.as_str()).collect::<Vec<_>>(), ["id", "name"]);
        assert_eq!(mapping.only_source, ["only_here"]);
        assert!(setup.source_query.sql.contains("ORDER BY \"id\"") && setup.target_query.sql.contains("SELECT \"ID\", \"name\" FROM (") && setup.target_query.sql.ends_with("ORDER BY \"ID\""), "{}", setup.target_query.sql);
        let missing = Options { key: vec!["nope".into()], ..Options::default() };
        assert!(build_queries(side(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns), "SELECT 1", &source, side(ConnectionKind::Postgres, SqlDialect::POSTGRES, &ns), "SELECT 1", &target, &missing).is_err());
    }
}
