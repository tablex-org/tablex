//! BigQuery for the agent tools. A connection is one project, whose datasets are its schemas, and every statement is a job
//! that is billed by the bytes it reads: `explain_query` is BigQuery's dry run, which says how many before anything runs.
//! Statements are judged as every SQL database's are, plus what only BigQuery makes destructive or costly. A script (its
//! variables, `IF`, `LOOP`, `BEGIN .. END`) is refused: what it does is decided while it runs.

use crate::error::AgentError;
use crate::result::QueryResult;
use crate::spanner::{first_call, unread_hint, words, UNREAD_HINT};
use engine_driver_kit::sql::{classify, token_iter, tokens, where_changes_every_row, SqlLexOptions, SqlTokenKind};

pub(crate) const NO_PROCESSES: &str = "BigQuery is a service with no sessions: query `region-us`.INFORMATION_SCHEMA.JOBS (with the region of the data) with execute_query to see the jobs, and ask the user to stop one";
pub(crate) const NO_STATS: &str = "BigQuery reports its load in Cloud Monitoring and in the INFORMATION_SCHEMA.JOBS views of a region (query them with execute_query), not as the statistics other databases keep";
pub(crate) const NO_DEPENDENCIES: &str = "object_dependencies is not available on BigQuery connections: describe_table lists a table's keys, partitioning and clustering, and get_ddl shows a view's query";
pub(crate) const NO_TRANSACTION: &str = "a BigQuery transaction starts and ends inside one script, so there is no interactive one: each statement runs by itself (execute_batch without use_transaction runs them one by one, not atomically)";
pub(crate) const NO_PINNED_SESSION: &str = "a pinned session keeps USE and SET across calls and each BigQuery statement is a job of its own: call open_session without pinned";
pub(crate) const DIALECT: &str = "BigQuery, GoogleSQL";

const EVERY_ROW: &str = "the WHERE names no column: it may change every row of the table";
const MERGE: &str = "a condition of the MERGE names no column: it may change or delete every row of the table";
const PROCEDURE: &str = "CALL runs a procedure, whose statements are not checked";
const REPLACE: &str = "it replaces what is stored: the rows or the object there now are dropped";
const EXPORT: &str = "EXPORT writes data out of BigQuery";
const MODEL: &str = "CREATE MODEL trains a model, which is billed, or connects to one that queries send rows to";
const REMOTE_FUNCTION: &str = "a remote function sends what a query gives it to a service outside BigQuery";
const EXPIRES: &str = "an expiration deletes the table or its old partitions for good";
const CAPACITY: &str = "it changes what the project pays for, or how it is set up";

/// First words of the statements an agent may send. Everything else is a part of a script, session state, or unknown.
const STATEMENTS: [&str; 17] = [
    "SELECT", "WITH", "FROM", "GRAPH", "INSERT", "UPDATE", "DELETE", "MERGE", "TRUNCATE", "CREATE", "ALTER", "DROP", "UNDROP", "GRANT", "REVOKE", "LOAD",
    "EXPORT",
];
/// The pipe steps that write (`|> DROP`, `|> SET` and `|> RENAME` only change the columns of the query).
const PIPE_WRITES: [&str; 6] = ["INSERT", "CREATE", "EXPORT", "UPDATE", "DELETE", "MERGE"];
/// The options that make a table, or its partitions, end.
const EXPIRATIONS: [&str; 5] = [
    "EXPIRATION_TIMESTAMP",
    "PARTITION_EXPIRATION_DAYS",
    "DEFAULT_TABLE_EXPIRATION_DAYS",
    "DEFAULT_PARTITION_EXPIRATION_DAYS",
    "MAX_TIME_TRAVEL_HOURS",
];
/// Functions of `ML.` that work on what the query itself holds: no rows go to a model.
const LOCAL_ML: [&str; 23] = [
    "bucketize", "confusion_matrix", "evaluate", "feature_cross", "feature_info", "global_explain", "imputer", "label_encoder", "max_abs_scaler", "min_max_scaler",
    "multi_hot_encoder", "ngrams", "normalizer", "one_hot_encoder", "polynomial_expand", "quantile_bucketize", "robust_scaler", "roc_curve", "standard_scaler",
    "tf_idf", "training_info", "trial_info", "weights",
];

/// What a schema digest says before its tables; `layout`, how those that are partitioned or clustered are stored.
pub(crate) fn schema_note(layout: &[String]) -> String {
    let mut note = "-- GoogleSQL: `names`, \\' for a quote in a string. A schema is a dataset: write dataset.table. A query is billed by the bytes of the columns it reads \
                    (LIMIT does not lower it): name the columns, filter on the partition column, and ask explain_query first. Keys are not enforced.\n"
        .to_owned();
    for line in layout {
        note.push_str("-- ");
        note.push_str(line);
        note.push('\n');
    }
    note
}

/// The call in `sql` that sends what a query gives it to a model (billed for it), or SQL to another database.
pub(crate) fn blocked_call(sql: &str, options: &SqlLexOptions) -> Option<String> {
    first_call(sql, options, |path| {
        let last = path.last().map_or("", String::as_str);
        let of = path.iter().rev().nth(1).map_or("", String::as_str);
        of == "ai" || (of == "ml" && !LOCAL_ML.contains(&last)) || (path.len() == 1 && last == "external_query")
    })
}

/// The step after a `|>` of `sql` that writes.
fn piped_write(sql: &str, options: &SqlLexOptions) -> Option<String> {
    let tokens = tokens(sql, options).tokens;
    let text = |at: usize| &sql[tokens[at].range.clone()];
    (2..tokens.len())
        .find(|at| text(at - 2) == "|" && text(at - 1) == ">" && PIPE_WRITES.iter().any(|word| text(*at).eq_ignore_ascii_case(word)))
        .map(|at| text(at).to_ascii_uppercase())
}

/// What in `sql` the tools do not take, whatever the access.
pub(crate) fn unread_clause(sql: &str, options: &SqlLexOptions) -> Option<String> {
    if unread_hint(sql, options) {
        return Some(UNREAD_HINT.to_owned());
    }
    piped_write(sql, options).map(|word| format!("`|> {word}` (a pipe step that writes: send the {word} statement itself)"))
}

/// Whether the one statement of `sql` is a query in the pipe syntax or of a graph, which the shared classifier has no word
/// for. (The driver runs a read only when BigQuery itself calls it a `SELECT`.)
pub(crate) fn reads(sql: &str, options: &SqlLexOptions) -> bool {
    classify(sql, options).statements.len() == 1
        && matches!(words(sql, options, 1).first().map(String::as_str), Some("FROM" | "GRAPH"))
        && piped_write(sql, options).is_none()
}

/// Why a statement of `sql` is dangerous on BigQuery beyond what every SQL database calls dangerous.
pub(crate) fn danger(sql: &str, options: &SqlLexOptions) -> Option<String> {
    classify(sql, options)
        .statements
        .iter()
        .find_map(|statement| statement_danger(&sql[statement.range.clone()], options))
        .map(str::to_owned)
}

fn statement_danger(statement: &str, options: &SqlLexOptions) -> Option<&'static str> {
    let words = words(statement, options, usize::MAX);
    let word = |at: usize| words.get(at).map_or("", String::as_str);
    let has = |wanted: &str| words.iter().any(|word| word == wanted);
    let writes = matches!(word(0), "UPDATE" | "DELETE" | "MERGE");
    if where_changes_every_row(statement, options) || (writes && system_variable(statement, options)) {
        return Some(EVERY_ROW);
    }
    match word(0) {
        "MERGE" if merge_condition_without_column(statement, options) => Some(MERGE),
        "CALL" => Some(PROCEDURE),
        "EXPORT" => Some(EXPORT),
        "LOAD" if has("OVERWRITE") => Some(REPLACE),
        "CREATE" | "ALTER" if matches!(word(1), "CAPACITY" | "RESERVATION" | "ASSIGNMENT" | "BI_CAPACITY" | "PROJECT" | "ORGANIZATION") => Some(CAPACITY),
        "ALTER" if EXPIRATIONS.iter().any(|option| has(option)) => Some(EXPIRES),
        "CREATE" => {
            let replaces = word(1) == "OR" && word(2) == "REPLACE";
            let object = if replaces { 3 } else { 1 };
            match word(object) {
                "MODEL" => Some(MODEL),
                "TABLE" | "SNAPSHOT" | "EXTERNAL" | "MATERIALIZED" if replaces => Some(REPLACE),
                _ if has("FUNCTION") && has("REMOTE") => Some(REMOTE_FUNCTION),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether `statement` reads a `@@system` variable: the same value for every row, whatever its name looks like.
fn system_variable(statement: &str, options: &SqlLexOptions) -> bool {
    let mut before = false;
    token_iter(statement, options).any(|token| {
        let sign = token.kind == SqlTokenKind::Other && &statement[token.range] == "@";
        std::mem::replace(&mut before, sign) && sign
    })
}

/// Whether one of the conditions of a `MERGE` (`ON ..`, `WHEN .. AND ..`) is the same for every row.
fn merge_condition_without_column(statement: &str, options: &SqlLexOptions) -> bool {
    let tokens = tokens(statement, options).tokens;
    let is = |at: usize, word: &str| tokens[at].kind == SqlTokenKind::Word && statement[tokens[at].range.clone()].eq_ignore_ascii_case(word);
    // Where a condition that is being read started, and what ends it.
    let (mut open, mut when) = (None, false);
    let (mut depth, mut cases) = (0_u32, 0_u32);
    for at in 0..tokens.len() {
        match tokens[at].kind {
            SqlTokenKind::Open => depth += 1,
            SqlTokenKind::Close => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            _ if is(at, "CASE") => cases += 1,
            _ if is(at, "END") => cases = cases.saturating_sub(1),
            _ if cases > 0 => {}
            _ if is(at, "ON") && open.is_none() && !when => open = Some(at + 1),
            _ if is(at, "WHEN") || is(at, "THEN") => {
                if let Some(from) = open.take().filter(|from| *from < at) {
                    let condition = &statement[tokens[from].range.start..tokens[at - 1].range.end];
                    if where_changes_every_row(&format!("DELETE FROM t WHERE {condition}"), options) {
                        return true;
                    }
                }
                when = is(at, "WHEN");
            }
            _ if when && open.is_none() && is(at, "AND") => open = Some(at + 1),
            _ => {}
        }
    }
    false
}

/// Why `statement` is refused before anyone is asked about it: it calls a model or another database, or it is no single
/// statement the tools can judge.
pub(crate) fn check(statement: &str, options: &SqlLexOptions) -> Result<(), AgentError> {
    if let Some(call) = blocked_call(statement, options) {
        return Err(AgentError::Unsupported(format!(
            "`{call}` sends what a query gives it to a model (which is billed for it) or to another database, so agents may not call it (the user can run the statement in tablex)"
        )));
    }
    let words = words(statement, options, 4);
    let word = |at: usize| words.get(at).map_or("", String::as_str);
    let first = word(0);
    if first == "EXPLAIN" {
        return Err(AgentError::Unsupported("BigQuery has no EXPLAIN: explain_query says how many bytes a statement would read, without running it".into()));
    }
    if first == "CREATE" && (word(1) == "PROCEDURE" || word(3) == "PROCEDURE") {
        return Err(AgentError::Unsupported("the body of a procedure is a script, which the tools do not judge: give the statement to the user to run in tablex".into()));
    }
    if first.is_empty() || first == "CALL" || STATEMENTS.contains(&first) {
        return Ok(());
    }
    Err(AgentError::Unsupported(format!(
        "`{}` is part of a BigQuery script (variables, IF, LOOP, BEGIN .. END, transactions), which agents may not run: send single statements, or give the script to the user to run in tablex",
        crate::sanitize::clean_name(first, 40)
    )))
}

/// The projects `sql` may name: the first part of every dotted name (a dataset or an alias in most of them, which is no
/// project's name). `None` when a name cannot be told.
pub(crate) fn projects(sql: &str, options: &SqlLexOptions) -> Option<Vec<String>> {
    let scan = tokens(sql, options);
    let tokens = &scan.tokens;
    let text = |at: usize| &sql[tokens[at].range.clone()];
    let mut projects = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        let quoted = tokens[at].kind == SqlTokenKind::Quoted && text(at).starts_with('`');
        if !quoted && tokens[at].kind != SqlTokenKind::Word {
            at += 1;
            continue;
        }
        let mut name = text(at).trim_matches('`').to_owned();
        if name.contains('\\') {
            return None;
        }
        // A project's name has dashes, which need no quotes: `my-project.dataset.table`.
        while !quoted && tokens.get(at + 2).is_some_and(|next| tokens[at].range.end + 1 == next.range.start && text(at + 1) == "-") {
            name.push('-');
            name.push_str(text(at + 2));
            at += 2;
        }
        let dotted = tokens.get(at + 1).is_some_and(|next| &sql[next.range.clone()] == ".");
        // `example.com:project` is one name.
        let start = name.find(':').map_or(0, |colon| colon + 1);
        match name[start..].find('.') {
            Some(dot) => projects.push(name[..start + dot].to_owned()),
            None if dotted => projects.push(name),
            None => {}
        }
        at += 1;
        // The parts after the first name what is in it.
        while tokens.get(at + 1).is_some() && text(at) == "." {
            at += 2;
        }
    }
    (!scan.unterminated).then_some(projects)
}

/// Says in words what the row of a dry run (`bytes`, `accuracy`, `statement_type`) means.
pub(crate) fn explain_estimate(result: &mut QueryResult) {
    let Some([bytes, accuracy, ..]) = result.rows.first().map(Vec::as_slice) else { return };
    let Ok(count) = bytes.parse::<u64>() else { return };
    let about = match accuracy.as_str() {
        "PRECISE" => "",
        "LOWER_BOUND" => "at least ",
        "UPPER_BOUND" => "at most ",
        _ => "about ",
    };
    let note = format!("nothing ran: the statement would read {about}{}. On-demand queries are billed by that number, with a minimum of 10 MB for each table", size(count));
    result.paging.notes.push(note);
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let (mut value, mut unit) = (bytes as f64 / 1024.0, 0);
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::AgentAccess;
    use crate::classify::classify_sql;
    use crate::policy::{check_statement, Need};
    use crate::ports::ConnectionKind;

    const LEX: SqlLexOptions = SqlLexOptions::googlesql();

    /// Read, plain write or dangerous write, as a tool sees one statement at `read_write`.
    fn verdict(sql: &str) -> &'static str {
        if check(sql, &LEX).is_err() {
            return "refused";
        }
        match check_statement(AgentAccess::ReadWrite, &classify_sql(sql, ConnectionKind::Bigquery, &LEX), true, "SQL statement") {
            Ok(Need::Nothing) => "read",
            Ok(Need::Approval { dangerous: None }) => "write",
            Ok(Need::Approval { dangerous: Some(_) }) => "dangerous",
            Err(_) => "refused",
        }
    }

    #[test]
    fn every_statement_is_judged_by_what_it_does() {
        let table = [
            ("read", "SELECT * FROM d.t"),
            ("read", "WITH a AS (SELECT 1) SELECT * FROM a"),
            ("read", "(SELECT 1) UNION ALL (SELECT 2)"),
            ("read", "FROM d.t |> WHERE a = 1 |> DROP b |> SET c = 2 |> RENAME c AS e"),
            ("read", "GRAPH d.g MATCH (n) RETURN n.id"),
            ("read", "SELECT 'DROP TABLE t; DELETE FROM t', r'\\', '''it's''' # ; DROP TABLE t"),
            ("read", "SELECT * FROM `my-project.d.t`"),
            ("read", "SELECT * FROM my-project.d.t"),
            ("read", "SELECT * FROM ML.EVALUATE(MODEL d.m)"),
            ("read", "SELECT @@dataset_id"),
            ("write", "INSERT d.t (a) VALUES (1)"),
            ("write", "INSERT INTO d.t (a) SELECT a FROM d.u"),
            ("write", "UPDATE d.t SET a = 1 WHERE id = 2"),
            ("write", "DELETE d.t WHERE id = 2"),
            ("write", "MERGE d.t USING d.u ON t.id = u.id WHEN MATCHED THEN UPDATE SET a = u.a WHEN NOT MATCHED THEN INSERT ROW"),
            ("write", "CREATE TABLE d.t (a INT64) PARTITION BY DATE(b)"),
            ("write", "CREATE TABLE d.t AS SELECT 1 AS a"),
            ("write", "CREATE OR REPLACE VIEW d.v AS SELECT 1 AS a"),
            ("write", "CREATE FUNCTION d.f(x INT64) AS (x + 1)"),
            ("dangerous", "CREATE OR REPLACE TABLE FUNCTION d.f(x INT64) AS (SELECT x)"),
            ("write", "CREATE SCHEMA d"),
            ("write", "ALTER TABLE d.t ADD COLUMN c INT64"),
            ("write", "LOAD DATA INTO d.t FROM FILES (format = 'CSV', uris = ['gs://b/f.csv'])"),
            ("dangerous", "DELETE d.t WHERE true"),
            ("dangerous", "DELETE FROM d.t WHERE 1 = 1"),
            ("dangerous", "UPDATE d.t SET a = 1 WHERE true"),
            ("dangerous", "DELETE d.t WHERE @@row_count >= 0"),
            ("dangerous", "TRUNCATE TABLE d.t"),
            ("dangerous", "DROP TABLE d.t"),
            ("dangerous", "DROP SCHEMA d CASCADE"),
            ("dangerous", "DROP ALL ROW ACCESS POLICIES ON d.t"),
            ("dangerous", "ALTER TABLE d.t DROP COLUMN a"),
            ("dangerous", "ALTER TABLE d.t SET OPTIONS (expiration_timestamp = TIMESTAMP '2020-01-01')"),
            ("dangerous", "ALTER SCHEMA d SET OPTIONS (default_table_expiration_days = 1)"),
            ("dangerous", "MERGE d.t USING d.u ON false WHEN NOT MATCHED BY SOURCE THEN DELETE WHEN NOT MATCHED THEN INSERT ROW"),
            ("dangerous", "MERGE d.t USING d.u ON t.id = u.id WHEN MATCHED AND true THEN DELETE"),
            ("dangerous", "MERGE d.t USING d.u ON true WHEN MATCHED THEN UPDATE SET a = 1"),
            ("dangerous", "CREATE OR REPLACE TABLE d.t AS SELECT 1 AS a"),
            ("dangerous", "CREATE OR REPLACE MATERIALIZED VIEW d.t AS SELECT 1 AS a"),
            ("dangerous", "CREATE MODEL d.m OPTIONS (model_type = 'linear_reg') AS SELECT 1 AS label"),
            ("dangerous", "CREATE FUNCTION d.f(x INT64) RETURNS INT64 REMOTE WITH CONNECTION `us.c` OPTIONS (endpoint = 'https://x')"),
            ("dangerous", "LOAD DATA OVERWRITE d.t FROM FILES (format = 'CSV', uris = ['gs://b/f.csv'])"),
            ("dangerous", "EXPORT DATA OPTIONS (uri = 'gs://b/*.csv', format = 'CSV') AS SELECT 1"),
            ("dangerous", "CREATE CAPACITY `p.region-us.c` OPTIONS (slot_count = 100, plan = 'ANNUAL')"),
            ("dangerous", "CALL d.p(1)"),
            ("refused", "SELECT 1; SELECT 2"),
            ("refused", "FROM d.t |> INSERT INTO d.u"),
            ("refused", "SELECT * FROM d.t |> CREATE TABLE d.u"),
            ("refused", "FROM d.t |> WHERE a = 1 |> EXPORT DATA OPTIONS (uri = 'gs://b/*')"),
            ("refused", "EXPLAIN SELECT 1"),
            ("refused", "DECLARE x INT64"),
            ("refused", "SET x = 1"),
            ("refused", "BEGIN TRANSACTION"),
            ("refused", "BEGIN DELETE d.t WHERE true; END"),
            ("refused", "IF true THEN DELETE d.t WHERE true; END IF"),
            ("refused", "a: LOOP SELECT 1; END LOOP"),
            ("refused", "EXECUTE IMMEDIATE 'DROP TABLE d.t'"),
            ("refused", "CREATE PROCEDURE d.p() BEGIN DROP TABLE d.t; END"),
            ("refused", "CREATE OR REPLACE PROCEDURE d.p() BEGIN SELECT 1; END"),
            ("refused", "SELECT * FROM ML.PREDICT(MODEL d.m, TABLE d.t)"),
            ("refused", "SELECT * FROM `ML`.GENERATE_TEXT(MODEL d.m, TABLE d.t)"),
            ("refused", "SELECT AI.GENERATE('x').result"),
            ("refused", "SELECT * FROM EXTERNAL_QUERY('us.c', 'SELECT 1')"),
        ];
        for (expected, sql) in table {
            assert_eq!(verdict(sql), expected, "{sql}");
        }
    }

    #[test]
    fn the_projects_a_statement_names_are_found_quoted_or_not() {
        let named = |sql: &str| projects(sql, &LEX);
        for (sql, found) in [
            ("DELETE t WHERE a = 1", vec![]),
            ("DELETE my-prod-1.d.t WHERE t.a = 1", vec!["my-prod-1", "t"]),
            ("DELETE `my-prod`.d.t WHERE a = 'x.y.z'", vec!["my-prod"]),
            ("DELETE `my-prod.d.t` WHERE a = 1", vec!["my-prod"]),
            ("DELETE `example.com:app.d.t` WHERE a - b.c = 1", vec!["example.com:app", "b"]),
            ("CREATE SCHEMA `my-prod.d`", vec!["my-prod"]),
        ] {
            assert_eq!(named(sql), Some(found.into_iter().map(str::to_owned).collect()), "{sql}");
        }
        assert_eq!(named(r"DELETE `my\x2dprod.d.t` WHERE a = 1"), None);
    }

    #[test]
    fn a_dry_run_is_told_in_words() {
        for (bytes, shown) in [(0, "0 bytes"), (1023, "1023 bytes"), (1024, "1.0 KB"), (1_288_490_189, "1.2 GB"), (u64::MAX, "16384.0 PB")] {
            assert_eq!(size(bytes), shown);
        }
    }
}
