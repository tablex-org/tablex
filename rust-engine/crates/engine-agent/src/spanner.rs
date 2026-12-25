//! Cloud Spanner for the agent tools. A connection is one database, in GoogleSQL or in Spanner's PostgreSQL dialect, which
//! the database reports when the session opens: the kind alone never says how a text reads, so a session whose dialect is
//! not told is not used. Statements are judged as every SQL database's are, plus what only Spanner makes destructive.
//! What Spanner does not have is refused with what to use instead.

use crate::error::AgentError;
use engine_driver_api::SqlDialectInfo;
use engine_driver_kit::sql::{classify, token_iter, where_changes_every_row, SqlLexOptions, SqlTokenKind};

pub(crate) const NO_DIALECT: &str = "the Spanner driver did not say whether this database is GoogleSQL or PostgreSQL, and no statement is judged without knowing it: update the Spanner driver in Driver Manager";

pub(crate) const NO_PROCESSES: &str = "Spanner is a service with no sessions or running statements tablex can end: query SPANNER_SYS.OLDEST_ACTIVE_QUERIES with execute_query to see what runs";
pub(crate) const NO_STATS: &str = "Spanner reports sizes and load in Cloud Monitoring and in the SPANNER_SYS tables (query them with execute_query), not as the statistics other databases keep";

pub(crate) const NO_DEPENDENCIES: &str = "object_dependencies is not available on Spanner connections: describe_table lists a table's foreign keys and the parent it is interleaved in, and get_ddl shows a view's query";

pub(crate) const NO_TRANSACTION: &str = "Spanner aborts a transaction that is idle for about 10 seconds, so there is no interactive one: each statement runs by itself (execute_batch without use_transaction runs them one by one, not atomically)";
pub(crate) const NO_PINNED_SESSION: &str = "a pinned session keeps USE and SET across calls and Spanner has neither: call open_session without pinned";
pub(crate) const NO_ROUTINES: &str = "tablex lists no functions, procedures, triggers or events of Spanner: query information_schema.routines with execute_query to see the functions there are";
pub(crate) const DEFAULT_SCHEMA_NOTE: &str = "the default schema, which has no name: leave `schema` out or give \"\"";
/// What a failed commit that may have gone through says beside the driver's words.
pub(crate) const CHECK_FIRST: &str = "Read the data to see whether it was saved before you send it again";

/// The schema of a name written without one, in the dialect `options` reads: GoogleSQL's has no name.
pub(crate) fn default_schema(options: &SqlLexOptions) -> &'static str {
    if options.double_quote_is_identifier {
        "public"
    } else {
        ""
    }
}

/// The dialect's name, as a schema digest says it.
pub(crate) fn dialect_name(options: &SqlLexOptions) -> &'static str {
    if options.double_quote_is_identifier {
        "Spanner, PostgreSQL dialect"
    } else {
        "Spanner, GoogleSQL"
    }
}

/// What a schema digest says of the database before its tables: how to write for its dialect, and `interleaved`, the
/// tables stored inside a parent.
pub(crate) fn schema_note(options: Option<&SqlLexOptions>, interleaved: &[String]) -> String {
    let mut note = "-- One database, no transaction across statements; a read is billed by the data it reads, so filter on the primary key or an index.\n".to_owned();
    note.push_str(match options {
        Some(options) if options.double_quote_is_identifier => "-- PostgreSQL syntax: \"names\", '' for a quote in a string.\n",
        _ => "-- GoogleSQL syntax: `names`, \\' for a quote in a string; UPDATE and DELETE need a WHERE.\n",
    });
    for line in interleaved {
        note.push_str("-- ");
        note.push_str(line);
        note.push('\n');
    }
    note
}

/// A commit, or a schema change, that was sent and got no answer: the change may be there.
pub(crate) fn may_have_been_applied(error: &AgentError) -> bool {
    matches!(error, AgentError::Driver { code, .. } if code.ends_with(".commit_unknown"))
}

/// A write the call gave up waiting for after it was sent. A change of data that was not yet being committed is rolled back
/// (the driver would have said `commit_unknown` otherwise); a schema change goes on on the server.
pub(crate) fn cancelled_schema_change(timeout: Option<std::time::Duration>) -> AgentError {
    let why = timeout.map_or_else(|| "the call was cancelled".to_owned(), |timeout| format!("the {} s statement timeout ended the wait", timeout.as_secs()));
    AgentError::driver(
        "query.commit_unknown",
        format!("{why} after the schema change was sent: it may have been applied, or be running still on the server. Look with list_tables or get_ddl before you send it again"),
        false,
    )
}

const EVERY_ROW: &str = "the WHERE is always true: every row of the table is changed";
const ROW_DELETION: &str = "a row deletion policy (TTL) deletes the rows it matches for good";
const PROCEDURE: &str = "CALL runs a system procedure of the service (cancel_query ends a running query)";
const EXPORT: &str = "EXPORT DATA writes rows out of this database";
const MODEL: &str = "CREATE MODEL connects the database to a model endpoint that queries send rows to";
const REMOTE_FUNCTION: &str = "a remote function sends what a query gives it to a service outside the database";

/// The lexer of the dialect a session reported; `None` when what it reported is neither of the two.
pub(crate) fn lex_options(dialect: &SqlDialectInfo) -> Option<SqlLexOptions> {
    match (dialect.identifier_quote.as_str(), dialect.string_backslash_escapes, dialect.double_quote_identifiers) {
        ("`", true, false) => Some(SqlLexOptions::googlesql()),
        ("\"", false, true) => Some(SqlLexOptions::postgres()),
        _ => None,
    }
}

/// The first `count` words of `statement`, in capitals (hints and comments are no words).
fn words(statement: &str, options: &SqlLexOptions, count: usize) -> Vec<String> {
    token_iter(statement, options)
        .filter(|token| token.kind == SqlTokenKind::Word)
        .take(count)
        .map(|token| statement[token.range].to_ascii_uppercase())
        .collect()
}

/// Why a statement of `sql` is dangerous on Spanner beyond what every SQL database calls dangerous.
pub(crate) fn danger(sql: &str, options: &SqlLexOptions) -> Option<String> {
    classify(sql, options)
        .statements
        .iter()
        .find_map(|statement| statement_danger(&sql[statement.range.clone()], options))
        .map(str::to_owned)
}

fn statement_danger(statement: &str, options: &SqlLexOptions) -> Option<&'static str> {
    if where_changes_every_row(statement, options) {
        return Some(EVERY_ROW);
    }
    let words = words(statement, options, usize::MAX);
    let has = |run: &[&str]| words.windows(run.len()).any(|window| window.iter().zip(run).all(|(word, part)| word == part));
    let starts = |run: &[&str]| words.len() >= run.len() && words.iter().zip(run).all(|(word, part)| word == part);
    match words.first().map(String::as_str) {
        // Spanner has no procedures of a user: what there is to call acts on the service.
        Some("CALL") => Some(PROCEDURE),
        Some("EXPORT") => Some(EXPORT),
        Some("CREATE") if starts(&["CREATE", "MODEL"]) || starts(&["CREATE", "OR", "REPLACE", "MODEL"]) => Some(MODEL),
        Some("CREATE") if has(&["FUNCTION"]) && has(&["REMOTE"]) => Some(REMOTE_FUNCTION),
        // Added to a table that is there, the policy removes its old rows.
        Some("ALTER") if has(&["ROW", "DELETION", "POLICY"]) || has(&["ADD", "TTL", "INTERVAL"]) => Some(ROW_DELETION),
        _ => None,
    }
}

/// Why the driver would refuse `statement`, said before anyone is asked about it: it plans a query (or, without running it,
/// a change in a transaction a read does not open) and profiles a query only.
pub(crate) fn check(statement: &str, options: &SqlLexOptions) -> Result<(), AgentError> {
    let words = words(statement, options, 3);
    let mut words = words.iter().map(String::as_str);
    if words.next() != Some("EXPLAIN") {
        return Ok(());
    }
    let mut verb = words.next();
    let analyze = verb == Some("ANALYZE");
    if analyze {
        verb = words.next();
    }
    // `SELECT`, a `WITH` of queries, the pipe syntax's `FROM` and a graph query.
    if matches!(verb, Some("SELECT" | "WITH" | "FROM" | "GRAPH")) {
        return Ok(());
    }
    Err(AgentError::Unsupported(if analyze {
        "EXPLAIN ANALYZE runs the statement, and Spanner profiles queries only: run a change by itself with execute_query".into()
    } else {
        "Spanner plans a query only here (a change is planned inside a read-write transaction, which a read does not open): explain the SELECT with the same WHERE instead".into()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::AgentAccess;
    use crate::classify::{classify_sql, Classified, StatementClass};
    use crate::policy::{check_statement, Need};
    use crate::ports::ConnectionKind;

    fn dialects() -> [SqlLexOptions; 2] {
        [SqlLexOptions::googlesql(), SqlLexOptions::postgres()]
    }

    fn judged(sql: &str, options: &SqlLexOptions) -> Classified {
        classify_sql(sql, ConnectionKind::Spanner, options)
    }

    /// Read, plain write or dangerous write, as the policy sees one statement at `read_write`.
    fn verdict(sql: &str, options: &SqlLexOptions) -> &'static str {
        match check_statement(AgentAccess::ReadWrite, &judged(sql, options), true, "SQL statement") {
            Ok(Need::Nothing) => "read",
            Ok(Need::Approval { dangerous: None }) => "write",
            Ok(Need::Approval { dangerous: Some(_) }) => "dangerous",
            Err(_) => "refused",
        }
    }

    #[test]
    fn both_dialects_judge_the_same_statements_alike() {
        let table = [
            ("read", "SELECT * FROM t"),
            ("read", "SELECT * FROM t WHERE true"),
            ("read", "WITH a AS (SELECT 1) SELECT * FROM a"),
            ("read", "SELECT 'DROP TABLE t; DELETE FROM t' AS s"),
            ("read", "SELECT 1 -- ; DROP TABLE t"),
            ("read", "SELECT /* ; DROP TABLE t */ 1"),
            ("read", "EXPLAIN SELECT 1"),
            ("read", "EXPLAIN ANALYZE SELECT 1"),
            ("write", "INSERT INTO t (a) VALUES (1)"),
            ("write", "UPDATE t SET a = 1 WHERE id = 2"),
            ("write", "DELETE FROM t WHERE id = 2"),
            ("write", "CREATE TABLE t (a INT64) PRIMARY KEY (a)"),
            ("write", "CREATE INDEX i ON t (a)"),
            ("write", "CREATE CHANGE STREAM s FOR ALL"),
            ("write", "ALTER TABLE t ADD COLUMN c INT64"),
            ("write", "CREATE SCHEMA s"),
            ("write", "ANALYZE"),
            ("dangerous", "DELETE FROM t"),
            ("dangerous", "UPDATE t SET a = 1"),
            ("dangerous", "DELETE FROM t WHERE true"),
            ("dangerous", "DELETE FROM t WHERE 1=1"),
            ("dangerous", "DELETE FROM t WHERE (true)"),
            ("dangerous", "DELETE FROM t WHERE NOT false"),
            ("dangerous", "UPDATE t SET a = 1 WHERE id = 2 OR true"),
            ("dangerous", "EXPLAIN ANALYZE DELETE FROM t WHERE true"),
            ("dangerous", "EXPLAIN ANALYZE DELETE FROM t"),
            ("dangerous", "CALL cancel_query('1')"),
            ("dangerous", "DROP TABLE t"),
            ("dangerous", "DROP CHANGE STREAM s"),
            ("dangerous", "ALTER DATABASE d SET OPTIONS (version_retention_period = '7d')"),
            ("dangerous", "ALTER TABLE t DROP COLUMN c"),
            ("dangerous", "ALTER CHANGE STREAM s SET FOR ALL"),
            ("dangerous", "ALTER TABLE t ADD ROW DELETION POLICY (OLDER_THAN(c, INTERVAL 1 DAY))"),
            ("dangerous", "ALTER TABLE t ADD TTL INTERVAL '1 days' ON c"),
            ("dangerous", "RENAME TABLE a TO b"),
            ("dangerous", "GRANT SELECT ON TABLE t TO ROLE r"),
            ("dangerous", "REVOKE SELECT ON TABLE t FROM ROLE r"),
            ("dangerous", "CREATE ROLE r"),
            ("dangerous", "CREATE OR REPLACE MODEL m REMOTE OPTIONS (endpoint = 'x')"),
            ("dangerous", "EXPORT DATA OPTIONS (uri = 'x') AS SELECT * FROM t"),
            ("dangerous", "CREATE FUNCTION f(a STRING) RETURNS STRING LANGUAGE REMOTE OPTIONS (endpoint = 'x')"),
            ("refused", "SELECT 1; DROP TABLE t"),
            ("refused", "SELECT 1; DELETE FROM t WHERE true"),
            ("refused", "BEGIN"),
            ("refused", "COMMIT"),
            ("refused", "SET TRANSACTION READ WRITE"),
            ("refused", ""),
        ];
        for options in dialects() {
            for (expected, sql) in table {
                assert_eq!(verdict(sql, &options), expected, "{sql}");
            }
        }
    }

    #[test]
    fn each_dialect_is_read_its_own_way() {
        let [google, pg] = dialects();
        for (expected, sql) in [
            ("read", "SELECT '''it's; DROP TABLE t''' AS a"),
            ("read", "SELECT \"\"\"say \"hi\"; DROP TABLE t\"\"\""),
            ("read", "SELECT r'a\\';b'"),
            ("read", "SELECT b'a\\';b'"),
            ("read", "SELECT 'a\\';b'"),
            ("read", "SELECT `a;b` FROM t # ; DROP TABLE t"),
            ("read", "SELECT * FROM `t\\`; DROP TABLE u; `"),
            ("read", "@{USE_ADDITIONAL_PARALLELISM=TRUE} SELECT 1"),
            ("refused", "SELECT '''a''' ; DROP TABLE t"),
            ("refused", "SELECT 1 # x\r; DROP TABLE t"),
            ("dangerous", "@{PDML_MAX_PARALLELISM=1} DELETE FROM t WHERE true"),
            ("dangerous", "@{a='}'} DELETE FROM t"),
            // Characters GoogleSQL reads as a space.
            ("dangerous", "DELETE FROM t WHERE true\u{a0}"),
            ("dangerous", "DROP\u{3000}TABLE t"),
            ("dangerous", "UPDATE t SET a = 1 WHERE a = 2 OR\u{b}true"),
            ("dangerous", "DELETE FROM t # WHERE a = 1"),
            ("dangerous", "DELETE FROM t WHERE true THEN RETURN *"),
            ("dangerous", "DELETE FROM t WHERE \"x\" = \"x\""),
            ("write", "INSERT OR UPDATE INTO t (a) VALUES (1) THEN RETURN a"),
            ("write", "UPDATE t SET a = '''x''' WHERE id = 1 THEN RETURN a"),
        ] {
            assert_eq!(verdict(sql, &google), expected, "{sql}");
        }
        for (expected, sql) in [
            ("read", "SELECT $$a; DROP TABLE t$$"),
            ("read", "SELECT 'it''s; DROP TABLE t'"),
            ("read", "SELECT E'a\\';b'"),
            ("read", "SELECT \"a;b\" FROM t"),
            // No backslash escapes: the string ends at the second quote.
            ("refused", "SELECT 'a\\'; DROP TABLE t"),
            ("refused", "SELECT 1 # ; DROP TABLE t"),
            ("dangerous", "DELETE FROM t WHERE true RETURNING *"),
            ("write", "DELETE FROM t WHERE \"a\" = \"a\""),
            ("write", "INSERT INTO t (a) VALUES (1) RETURNING a"),
            ("write", "UPDATE t SET a = 1 WHERE id = 1 RETURNING a"),
        ] {
            assert_eq!(verdict(sql, &pg), expected, "{sql}");
        }
    }

    #[test]
    fn a_schema_change_is_told_from_a_data_change() {
        for options in dialects() {
            for sql in ["ALTER DATABASE d SET OPTIONS (a = 1)", "GRANT SELECT ON TABLE t TO ROLE r", "CREATE CHANGE STREAM s FOR ALL", "DROP TABLE t", "ANALYZE"] {
                assert!(judged(sql, &options).schema, "{sql}");
            }
            for sql in ["INSERT INTO t (a) VALUES (1)", "DELETE FROM t WHERE true", "CALL cancel_query('1')"] {
                assert!(!judged(sql, &options).schema, "{sql}");
            }
            assert_eq!(judged("SELECT spanner.ml_predict_row('{}', '{}')", &options).blocked_function.as_deref(), Some("ml_predict_row"));
            assert_eq!(judged("SELECT 1", &options).class, StatementClass::Read);
        }
    }

    #[test]
    fn a_change_is_not_planned_or_profiled() {
        for options in dialects() {
            for sql in ["EXPLAIN DELETE FROM t WHERE a = 1", "EXPLAIN ANALYZE UPDATE t SET a = 1 WHERE a = 1", "explain insert into t (a) values (1)", "EXPLAIN DROP TABLE t", "EXPLAIN ANALYZE CALL p()"] {
                assert!(check(sql, &options).is_err(), "{sql}");
            }
            for sql in ["EXPLAIN SELECT 1", "EXPLAIN ANALYZE WITH a AS (SELECT 1) SELECT * FROM a", "DELETE FROM t WHERE a = 1", "SELECT 'EXPLAIN DELETE'"] {
                assert!(check(sql, &options).is_ok(), "{sql}");
            }
        }
    }

    #[test]
    fn only_a_reported_dialect_says_how_a_text_reads() {
        let info = |quote: &str, backslash, double| SqlDialectInfo {
            identifier_quote: quote.into(),
            string_literal_quote: "'".into(),
            supports_schemas: true,
            database_qualified_names: false,
            like_requires_text_cast: false,
            string_backslash_escapes: backslash,
            double_quote_identifiers: double,
            bracket_identifiers: false,
        };
        assert_eq!(lex_options(&info("`", true, false)), Some(SqlLexOptions::googlesql()));
        assert_eq!(lex_options(&info("\"", false, true)), Some(SqlLexOptions::postgres()));
        for unknown in [info("", false, false), info("`", false, false), info("\"", true, true), info("[", false, false)] {
            assert_eq!(lex_options(&unknown), None, "{unknown:?}");
        }
    }
}
