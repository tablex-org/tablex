//! The generated rows as a [`RowSource`] (so the import's `run` loads them: batches, transactions, progress, cancel, report), the
//! text of the problems, the INSERT the review shows, and the reads of the table's surroundings (parent keys, enum labels).

use std::sync::Arc;

use crate::app::data_import::run::{RowSource, SourceFailure};
use crate::app::data_import::{DriverWriter, TargetTable};
use crate::app::results::copy::{sql_literal, SqlTarget};
use crate::connections::ConnectionKind;
use crate::import::source::{Read, Row};
use crate::mock_data::generators::{GenError, Problem};
use crate::mock_data::rows::RowMaker;
use crate::sql_table::{qualified_table, BinaryLiteral, SqlDialect};

pub(super) struct MockSource {
    maker: RowMaker,
    remaining: u64,
    number: u64,
}

impl MockSource {
    pub(super) fn new(maker: RowMaker, rows: u64) -> Self {
        Self { maker, remaining: rows, number: 0 }
    }
}

impl RowSource for MockSource {
    fn next_row(&mut self) -> Result<Read, SourceFailure> {
        if self.remaining == 0 {
            return Ok(Read::End);
        }
        self.remaining -= 1;
        self.number += 1;
        match self.maker.next_row() {
            Ok(cells) => Ok(Read::Row(Row { number: self.number, line: 0, cells, extra: Vec::new() })),
            Err(error) => Err(SourceFailure::Failed(problem_text(&error))),
        }
    }
}

/// What is wrong, in words.
pub(super) fn problem_text(error: &GenError) -> String {
    let column = &error.column;
    match &error.problem {
        Problem::Range => t!("mock_data.problem_range", column = column).into_owned(),
        Problem::Number => t!("mock_data.problem_number", column = column).into_owned(),
        Problem::Date => t!("mock_data.problem_date", column = column).into_owned(),
        Problem::EmptyList => t!("mock_data.problem_empty_list", column = column).into_owned(),
        Problem::Exhausted => t!("mock_data.problem_exhausted", column = column).into_owned(),
        Problem::NoParent(parent) => t!("mock_data.problem_no_parent", column = column, parent = parent).into_owned(),
    }
}

/// The INSERT of `rows` for the review, in the dialect of the connection. `columns` are `(name, type)`.
pub(super) fn insert_sql(kind: ConnectionKind, schema: &str, table: &str, columns: &[(String, String)], rows: &[Vec<Option<String>>]) -> Result<String, String> {
    let target = SqlTarget { dialect: SqlDialect::for_kind(kind), binary: BinaryLiteral::for_kind(kind) };
    let name = qualified_table(target.dialect, Some(schema), table).map_err(|error| error.to_string())?;
    let names = columns.iter().map(|(name, _)| target.quote(name)).collect::<Result<Vec<_>, _>>()?.join(", ");
    let literals_of = |row: &Vec<Option<String>>| {
        columns.iter().zip(row).map(|((_, data_type), cell)| sql_literal(cell.as_deref(), data_type, target)).collect::<Result<Vec<_>, String>>()
    };
    // Oracle takes one row per `VALUES` (a list of rows only from 23ai): `INSERT ALL` writes them in one statement.
    if kind == ConnectionKind::Oracle {
        let rows = rows.iter().map(|row| Ok(format!("  INTO {name} ({names}) VALUES ({})", literals_of(row)?.join(", ")))).collect::<Result<Vec<_>, String>>()?;
        return Ok(format!("INSERT ALL\n{}\nSELECT 1 FROM DUAL;", rows.join("\n")));
    }
    // Firebird's `VALUES` takes one row: one statement for each.
    if kind == ConnectionKind::Firebird {
        let statements = rows.iter().map(|row| Ok(format!("INSERT INTO {name} ({names}) VALUES ({});", literals_of(row)?.join(", ")))).collect::<Result<Vec<_>, String>>()?;
        return Ok(statements.join("\n"));
    }
    let values = rows.iter().map(|row| Ok(format!("  ({})", literals_of(row)?.join(", ")))).collect::<Result<Vec<_>, String>>()?.join(",\n");
    Ok(format!("INSERT INTO {name} ({names}) VALUES\n{values};"))
}

/// What the table's surroundings say.
#[derive(Debug, Clone, Default)]
pub(in crate::app) struct Lookups {
    /// PostgreSQL enum labels by type name.
    pub(in crate::app) enums: std::collections::HashMap<String, Vec<String>>,
    /// The distinct keys of each foreign key's parent, in the order of the table's foreign keys (`None`: the read failed).
    pub(in crate::app) keys: Vec<Option<Arc<Vec<Vec<String>>>>>,
}

/// Parent keys read for a foreign key, at most.
pub(in crate::app) const KEY_SAMPLE: u64 = 10_000;

/// One foreign key to read the parent keys of: the parent table (`schema.table` or `table`) and the referenced columns.
#[derive(Debug, Clone)]
pub(in crate::app) struct KeyQuery {
    pub(in crate::app) parent: String,
    pub(in crate::app) columns: Vec<String>,
}

/// Blocking: the keys and enum labels, on `writer`'s session. A read that fails leaves its answer out (the wizard says so).
pub(in crate::app) fn read_lookups(writer: &mut DriverWriter, kind: ConnectionKind, own_schema: &str, queries: &[KeyQuery], enums: bool) -> Lookups {
    let dialect = SqlDialect::for_kind(kind);
    let mut lookups = Lookups::default();
    if enums {
        let sql = "SELECT t.typname, e.enumlabel FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid JOIN pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') ORDER BY t.typname, e.enumsortorder";
        for row in writer.query_rows(sql, 100_000).unwrap_or_default() {
            if let [Some(name), Some(label)] = &row[..] {
                lookups.enums.entry(name.clone()).or_default().push(label.clone());
            }
        }
    }
    for query in queries {
        let (schema, table) = match query.parent.split_once('.') {
            Some((schema, table)) => (schema, table),
            None => (own_schema, query.parent.as_str()),
        };
        let keys = qualified_table(dialect, Some(schema), table).ok().and_then(|parent| {
            let columns = query.columns.iter().map(|column| dialect.checked_quote(column)).collect::<Result<Vec<_>, _>>().ok()?.join(", ");
            // The driver pages the read: the limit is its own, so no dialect spells it here (`LIMIT`, `TOP`).
            writer.query_rows(&format!("SELECT DISTINCT {columns} FROM {parent}"), KEY_SAMPLE)
        });
        lookups.keys.push(keys.map(|rows| Arc::new(rows.into_iter().filter_map(|row| row.into_iter().collect::<Option<Vec<String>>>()).collect())));
    }
    lookups
}

/// The name of a PostgreSQL type without its schema or quotes, to find its enum labels.
pub(in crate::app) fn bare_type_name(data_type: &str) -> &str {
    data_type.rsplit('.').next().unwrap_or(data_type).trim_matches('"')
}

/// Where the rows go.
pub(in crate::app) fn target_of(origin: &crate::app::structure_edit::apply::TableOrigin) -> TargetTable {
    TargetTable { database: origin.database.clone(), schema: origin.schema.clone(), object: origin.object.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_review_writes_an_insert_in_the_dialect_of_the_connection() {
        let columns = vec![("id".to_owned(), "int".to_owned()), ("name".to_owned(), "text".to_owned())];
        let rows = vec![vec![Some("1".to_owned()), Some("O'Neil".to_owned())], vec![Some("2".to_owned()), None]];
        let postgres = insert_sql(ConnectionKind::Postgres, "public", "people", &columns, &rows).unwrap();
        assert_eq!(postgres, "INSERT INTO \"public\".\"people\" (\"id\", \"name\") VALUES\n  (1, 'O''Neil'),\n  (2, NULL);");
        let mysql = insert_sql(ConnectionKind::Mysql, "", "people", &columns, &rows).unwrap();
        assert!(mysql.starts_with("INSERT INTO `people` (`id`, `name`) VALUES\n"), "{mysql}");
        let oracle = insert_sql(ConnectionKind::Oracle, "SHOP", "PEOPLE", &columns, &rows).unwrap();
        assert_eq!(
            oracle,
            "INSERT ALL\n  INTO \"SHOP\".\"PEOPLE\" (\"id\", \"name\") VALUES (1, 'O''Neil')\n  INTO \"SHOP\".\"PEOPLE\" (\"id\", \"name\") VALUES (2, NULL)\nSELECT 1 FROM DUAL;"
        );
        let mssql = insert_sql(ConnectionKind::Mssql, "dbo", "people", &columns, &rows).unwrap();
        assert!(mssql.starts_with("INSERT INTO ") && mssql.contains("dbo") && mssql.contains("people"), "{mssql}");
    }

    #[test]
    fn a_postgres_type_name_loses_its_schema_and_quotes() {
        assert_eq!(bare_type_name("public.mood"), "mood");
        assert_eq!(bare_type_name("\"Mood\""), "Mood");
        assert_eq!(bare_type_name("mood"), "mood");
    }
}
