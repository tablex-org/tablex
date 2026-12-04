use engine_driver_kit::sql::{classify, Keyword, SqlLexOptions};

use crate::{ExplainDialect, ExplainError, ExplainMode, ExplainStatement, PlanFormat};

/// Wrap `statement` in the dialect's EXPLAIN syntax.
///
/// The text is lexed with the driver kit's classifier using `lex`
/// ([`ExplainDialect::default_lex_options`], adjusted for the session's `sql_mode`),
/// so a `;` inside a literal, comment, dollar quote or MySQL executable comment
/// (`/*! ... */`) is seen exactly as the server sees it; anything but a single
/// statement is refused. Surrounding whitespace and a trailing `;` are dropped;
/// comments inside the statement's span are kept.
///
/// `read_only` is the caller's verdict on the statement: `Analyze` executes it, so
/// it is refused unless the caller says it is read-only.
///
/// | dialect | `Estimate` | `Analyze` |
/// |---|---|---|
/// | PostgreSQL | `EXPLAIN (FORMAT JSON) s` | `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) s` |
/// | MySQL | `EXPLAIN FORMAT=JSON s` | `EXPLAIN ANALYZE s` (tree text, 8.0.18+) |
/// | MariaDB | `EXPLAIN FORMAT=JSON s` | `ANALYZE FORMAT=JSON s` |
/// | SQLite | `EXPLAIN QUERY PLAN s` | refused |
/// | ClickHouse | `EXPLAIN json = 1, actions = 1, indexes = 1 s` | refused |
/// | DuckDB | `EXPLAIN (FORMAT JSON) s` | `EXPLAIN ANALYZE (FORMAT JSON) s` |
/// | Oracle | `EXPLAIN PLAN SET STATEMENT_ID = '…' FOR s;` then a `SELECT` of the `PLAN_TABLE` rows | refused |
pub fn explain_sql(
    dialect: ExplainDialect,
    mode: ExplainMode,
    statement: &str,
    read_only: bool,
    lex: &SqlLexOptions,
) -> Result<ExplainStatement, ExplainError> {
    let classified = classify(statement, lex);
    if classified.is_empty() {
        return Err(ExplainError::EmptyStatement);
    }
    let single = classified.single().ok_or(ExplainError::MultipleStatements)?;
    if matches!(single.keyword, Some(Keyword::Explain | Keyword::Describe | Keyword::Analyze)) {
        let word = single.keyword_range.as_ref().map_or("", |r| &statement[r.clone()]);
        return Err(ExplainError::AlreadyExplain(word.to_ascii_uppercase()));
    }
    if mode == ExplainMode::Analyze {
        if !dialect.supports_analyze() {
            return Err(ExplainError::AnalyzeUnsupported(dialect));
        }
        if !read_only {
            return Err(ExplainError::AnalyzeRequiresReadOnly);
        }
    }

    let body = statement[single.range.clone()].trim();
    if dialect == ExplainDialect::Oracle {
        return Ok(ExplainStatement { sql: oracle_script(body), format: PlanFormat::Rows });
    }
    let (prefix, format) = match (dialect, mode) {
        (ExplainDialect::Postgres, ExplainMode::Estimate) => ("EXPLAIN (FORMAT JSON)", PlanFormat::Json),
        (ExplainDialect::Postgres, ExplainMode::Analyze) => {
            ("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)", PlanFormat::Json)
        }
        (ExplainDialect::MySql, ExplainMode::Estimate) | (ExplainDialect::MariaDb, ExplainMode::Estimate) => {
            ("EXPLAIN FORMAT=JSON", PlanFormat::Json)
        }
        (ExplainDialect::MySql, ExplainMode::Analyze) => ("EXPLAIN ANALYZE", PlanFormat::Tree),
        (ExplainDialect::MariaDb, ExplainMode::Analyze) => ("ANALYZE FORMAT=JSON", PlanFormat::Json),
        (ExplainDialect::Sqlite, _) => ("EXPLAIN QUERY PLAN", PlanFormat::Rows),
        (ExplainDialect::ClickHouse, _) => ("EXPLAIN json = 1, actions = 1, indexes = 1", PlanFormat::Json),
        (ExplainDialect::DuckDb, ExplainMode::Estimate) => ("EXPLAIN (FORMAT JSON)", PlanFormat::Json),
        (ExplainDialect::DuckDb, ExplainMode::Analyze) => ("EXPLAIN ANALYZE (FORMAT JSON)", PlanFormat::Json),
        (ExplainDialect::Oracle, _) => unreachable!("built above"),
    };
    Ok(ExplainStatement { sql: format!("{prefix} {body}"), format })
}

/// The id the plan's rows are filed under (`PLAN_TABLE` is private to the session since 12c).
pub(crate) const ORACLE_STATEMENT_ID: &str = "tablex_plan";

/// Two statements for the driver's script run, whose page is the rows of the last one: the plan of `body` is written to
/// `PLAN_TABLE` (nothing is executed), then its newest rows are read back. `plan_id` picks the last plan of the id, so rows
/// of earlier explains in the session are not mixed in and nothing has to be deleted.
fn oracle_script(body: &str) -> String {
    format!(
        "EXPLAIN PLAN SET STATEMENT_ID = '{ORACLE_STATEMENT_ID}' FOR {body};\n\
         SELECT id, parent_id, operation, options, object_owner, object_name, cost, cardinality, bytes, \
         access_predicates, filter_predicates FROM plan_table \
         WHERE statement_id = '{ORACLE_STATEMENT_ID}' \
         AND plan_id = (SELECT MAX(plan_id) FROM plan_table WHERE statement_id = '{ORACLE_STATEMENT_ID}') ORDER BY id"
    )
}
