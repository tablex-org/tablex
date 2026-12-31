//! Cloud Spanner for the agent tools. A connection is one database, in GoogleSQL or in Spanner's PostgreSQL dialect, which
//! the database reports when the session opens: the kind alone never says how a text reads, so a session whose dialect is
//! not told is not used. Statements are judged as every SQL database's are, plus what only Spanner makes destructive.
//! What Spanner does not have is refused with what to use instead.

use crate::error::AgentError;
use engine_driver_api::SqlDialectInfo;
use engine_driver_kit::sql::{classify, hints, token_iter, tokens, where_changes_every_row, SqlLexOptions, SqlToken, SqlTokenKind};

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

const EVERY_ROW: &str = "the WHERE names no column: it may change every row of the table";
const ROW_DELETION: &str = "a row deletion policy (TTL) deletes the rows it matches for good";
const PROCEDURE: &str = "CALL runs a system procedure, which acts on the service itself (ending a running query is one such)";
const EXPORT: &str = "EXPORT DATA writes rows out of this database";
const MODEL: &str = "CREATE MODEL connects the database to a model endpoint that queries send rows to";
const REMOTE_FUNCTION: &str = "a remote function sends what a query gives it to a service outside the database";

/// The hint the tools do not take, as a refusal of a clause says it.
pub(crate) const UNREAD_HINT: &str = "`@` hint other than `@{name=value, ...}` with words, numbers, plain strings and names in backticks (a name with a dot: `@{force_index=`schema.index`}`)";

/// Whether `text` is one `[engine.]name=value, ...` hint in braces, the value a word, a number, or a string or a name in
/// backticks with no quote, backslash or line break in it, and nothing but ASCII blanks between.
fn is_plain_hint(text: &str) -> bool {
    fn blank(text: &str) -> &str {
        text.trim_start_matches(|c: char| c.is_ascii_whitespace())
    }
    fn word(text: &str) -> Option<&str> {
        let rest = text.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
        (rest.len() < text.len()).then_some(rest)
    }
    fn value(text: &str) -> Option<&str> {
        let Some(quote) = text.chars().next().filter(|c| matches!(c, '\'' | '"' | '`')) else {
            return word(text);
        };
        let body = &text[1..];
        let end = body.find([quote, '\\', '\n', '\r'])?;
        (body[end..].starts_with(quote)).then(|| &body[end + 1..])
    }
    fn entry(text: &str) -> Option<&str> {
        let mut rest = word(blank(text))?;
        if let Some(name) = rest.strip_prefix('.') {
            rest = word(name)?;
        }
        value(blank(blank(rest).strip_prefix('=')?)).map(blank)
    }
    let Some(mut rest) = text.strip_prefix("@{").and_then(|text| text.strip_suffix('}')) else {
        return false;
    };
    loop {
        match entry(rest) {
            Some("") => return true,
            Some(next) => match next.strip_prefix(',') {
                Some(next) => rest = next,
                None => return false,
            },
            None => return false,
        }
    }
}

/// Whether `sql`, GoogleSQL, has a hint the tools do not take: braces that hold more than names and values, a blank or a
/// comment between `@` and `{`, a numbered hint (`@5`) or an `@name` where a statement begins. What a hint may hold is
/// wide, and a reading of it that differs from the server's hides the statement after it.
pub(crate) fn unread_hint(sql: &str, options: &SqlLexOptions) -> bool {
    if !options.googlesql {
        return false;
    }
    if !hints(sql, options).into_iter().all(|range| is_plain_hint(&sql[range])) {
        return true;
    }
    let tokens = tokens(sql, options).tokens;
    let mut begins = true;
    tokens.iter().enumerate().any(|(at, token)| {
        let text = &sql[token.range.clone()];
        let at_sign = token.kind == SqlTokenKind::Other && text == "@";
        let hint = at_sign && (begins || tokens.get(at + 1).is_some_and(|next| next.kind == SqlTokenKind::Number));
        begins = token.kind == SqlTokenKind::Semicolon
            || (begins && (text.eq_ignore_ascii_case("EXPLAIN") || text.eq_ignore_ascii_case("ANALYZE")));
        hint
    })
}

/// The name a token spells, quotes off, when the dialect reads it as a name.
fn name_of<'a>(sql: &'a str, token: &SqlToken, options: &SqlLexOptions) -> Option<&'a str> {
    let text = &sql[token.range.clone()];
    match token.kind {
        SqlTokenKind::Word => Some(text),
        SqlTokenKind::Quoted if text.starts_with('`') || (options.double_quote_is_identifier && text.starts_with('"')) => {
            Some(&text[1..text.len().max(2) - 1])
        }
        _ => None,
    }
}

/// The call in `sql` that sends what a query gives it to a model, which is billed for it: GoogleSQL's `ML.PREDICT` and
/// `AI.*`, and the PostgreSQL dialect's `spanner.ml_predict_row`, whose first argument names any endpoint. A name written
/// with escapes is taken for one, as nothing says what it spells.
pub(crate) fn model_call(sql: &str, options: &SqlLexOptions) -> Option<String> {
    first_call(sql, options, |parts| {
        parts.windows(2).any(|pair| pair[0] == "ml" && pair[1] == "predict")
            || parts.iter().rev().skip(1).any(|part| part == "ai")
            || parts.last().is_some_and(|part| part == "ml_predict_row")
    })
}

/// The first call in `sql` whose name, as its lowercase parts, is one of `wanted`, or is written with escapes.
pub(crate) fn first_call(sql: &str, options: &SqlLexOptions, wanted: impl Fn(&[String]) -> bool) -> Option<String> {
    let tokens = tokens(sql, options).tokens;
    let symbol = |at: usize, symbol: &str| tokens.get(at).is_some_and(|token| token.kind == SqlTokenKind::Other && &sql[token.range.clone()] == symbol);
    let upper = |token: &SqlToken| sql[token.range.clone()].to_ascii_uppercase();
    // Whether the statement that `at` is in creates an index: there `ON` names the table, elsewhere it starts a condition.
    let indexes = |at: usize| {
        let start = tokens[..at].iter().rposition(|token| token.kind == SqlTokenKind::Semicolon).map_or(0, |end| end + 1);
        let mut words = tokens[start..at].iter().filter(|token| token.kind == SqlTokenKind::Word).map(upper);
        words.next().as_deref() == Some("CREATE")
            && words.find(|word| !matches!(word.as_str(), "UNIQUE" | "NULL_FILTERED" | "SEARCH" | "VECTOR")).as_deref() == Some("INDEX")
    };
    for (open, _) in tokens.iter().enumerate().filter(|(_, token)| token.kind == SqlTokenKind::Open) {
        // The path `a.b.c` before the `(`.
        let (mut start, mut path) = (open, Vec::new());
        while let Some(name) = start.checked_sub(1).and_then(|at| name_of(sql, &tokens[at], options)) {
            start -= 1;
            path.push(name);
            if !(start > 0 && symbol(start - 1, ".")) {
                break;
            }
            start -= 1;
        }
        if path.is_empty() {
            continue;
        }
        path.reverse();
        let shown = crate::sanitize::clean_name(&path.join("."), crate::sanitize::MAX_NAME_CHARS);
        let escaped = path.iter().any(|name| name.contains('\\'))
            || (start >= 2 && symbol(start - 1, "&") && sql[tokens[start - 2].range.clone()].eq_ignore_ascii_case("U"));
        if escaped {
            return Some(shown);
        }
        // A table of a schema called `ai` or `ml`, before its column list, is no call.
        let before = start.checked_sub(1).map(|at| upper(&tokens[at])).unwrap_or_default();
        if matches!(before.as_str(), "INTO" | "INSERT" | "UPDATE" | "IGNORE" | "TABLE" | "VIEW" | "REFERENCES" | "EXISTS") || (before == "ON" && indexes(start)) {
            continue;
        }
        let parts: Vec<String> = path.iter().flat_map(|name| name.split('.')).map(|part| part.trim().to_ascii_lowercase()).collect();
        if wanted(&parts) {
            return Some(shown);
        }
    }
    None
}

/// The lexer of the dialect a session reported; `None` when what it reported is neither of the two.
pub(crate) fn lex_options(dialect: &SqlDialectInfo) -> Option<SqlLexOptions> {
    match (dialect.identifier_quote.as_str(), dialect.string_backslash_escapes, dialect.double_quote_identifiers) {
        ("`", true, false) => Some(SqlLexOptions::googlesql()),
        ("\"", false, true) => Some(SqlLexOptions::postgres()),
        _ => None,
    }
}

/// The first `count` words of `statement`, in capitals (hints and comments are no words).
pub(crate) fn words(statement: &str, options: &SqlLexOptions, count: usize) -> Vec<String> {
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

/// Why `statement` is refused before anyone is asked about it: it calls a model, it has a hint the tools do not take, or
/// the driver would not run it (it plans a query (or, without running it, a change in a transaction a read does not open)
/// and profiles a query only).
pub(crate) fn check(statement: &str, options: &SqlLexOptions) -> Result<(), AgentError> {
    if let Some(call) = model_call(statement, options) {
        return Err(AgentError::Unsupported(format!(
            "`{call}` sends what a query gives it to a model, which is billed for it, so agents may not call it (the user can run the statement in tablex)"
        )));
    }
    if unread_hint(statement, options) {
        return Err(AgentError::Unsupported(format!("a {UNREAD_HINT} is not taken from agents: send the statement without it")));
    }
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
            ("dangerous", "DELETE FROM t WHERE 1 < 2"),
            ("dangerous", "DELETE FROM t WHERE TRUE IS TRUE"),
            ("dangerous", "DELETE FROM t WHERE id = 1 OR 't'"),
            ("dangerous", "DELETE FROM t WHERE EXISTS (SELECT 1)"),
            ("write", "DELETE FROM t WHERE id IS NOT NULL"),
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
            assert_eq!(judged("SELECT spanner.ml_predict_row('{}', '{}')", &options).blocked_function.as_deref(), Some("spanner.ml_predict_row"));
            assert_eq!(judged("SELECT 1", &options).class, StatementClass::Read);
        }
    }

    #[test]
    fn a_hint_that_is_more_than_names_and_values_is_refused() {
        let [google, pg] = dialects();
        // Each of these deletes every row on the server, and none of them needs a flag to be refused.
        for sql in [
            "@ {INSERT.x=1} DELETE FROM t WHERE true",
            "@ /* c */ {x.y=1} DELETE FROM t WHERE true",
            "@ -- c\n {x.y=1} DELETE FROM t WHERE true",
            "@\u{a0}{x.y=1} DELETE FROM t WHERE true",
            "@{x.y='''a'} DELETE FROM t WHERE id = 1 -- '''} DELETE FROM t WHERE true",
            "@{x.y=1 /* ' */} DELETE FROM t WHERE true /* '} DELETE FROM t WHERE id = 1 -- */",
            "@{x.y=1 -- '}\n} DELETE FROM t WHERE true",
            "@{x.y=r'a\\'}'} DELETE FROM t WHERE true",
            "@{x.y=b'''}'''} DELETE FROM t WHERE true",
            "@{x.y=@p} DELETE FROM t WHERE true",
            "@{x.y=(1)} DELETE FROM t WHERE true",
            "@{x.y=1+1} DELETE FROM t WHERE true",
            "@{x.y={a:1}} DELETE FROM t WHERE true",
            "@5 DELETE FROM t WHERE true",
            "@ 5 SELECT 1",
            "SELECT * FROM t @5",
            "@p DELETE FROM t WHERE true",
            "EXPLAIN @p SELECT 1",
            "SELECT 1; @p DELETE FROM t WHERE true",
            "DELETE FROM t @ {force_index=_BASE_TABLE} WHERE id = 1",
            "SELECT * FROM t @{a=1,}",
            "@{} SELECT 1",
            "SELECT * FROM t@{FORCE_INDEX=sch.byb}",
            "SELECT * FROM t@{FORCE_INDEX=`a\\`b`}",
            "SELECT * FROM t@{FORCE_INDEX=`a``b`}",
        ] {
            let classified = judged(sql, &google);
            assert_eq!(classified.unsupported_clause.as_deref(), Some(UNREAD_HINT), "{sql}: {classified:?}");
            assert_eq!(verdict(sql, &google), "refused", "{sql}");
            assert!(check(sql, &google).is_err(), "{sql}");
        }
        for (expected, sql) in [
            ("read", "@{USE_ADDITIONAL_PARALLELISM=TRUE} SELECT 1"),
            ("read", "@{ spanner.a = 1 , b='x y', c=\"}\" } SELECT 1"),
            ("read", "SELECT * FROM t@{FORCE_INDEX=i} WHERE id = 1"),
            ("read", "SELECT * FROM sch.u@{FORCE_INDEX=`sch.byb`} WHERE id = 1"),
            ("read", "SELECT @p, @ q FROM t WHERE a = @p"),
            ("write", "@{PDML_MAX_PARALLELISM=8} DELETE FROM t WHERE id = 1"),
            ("write", "DELETE FROM t@{force_index=_BASE_TABLE} WHERE id = 1"),
            ("dangerous", "@{pdml_max_parallelism=1} DELETE FROM t WHERE true"),
            ("dangerous", "DELETE FROM t @{a=1} WHERE true"),
            ("dangerous", "@{x.y=`a}`} DELETE FROM t WHERE true"),
        ] {
            assert_eq!(verdict(sql, &google), expected, "{sql}");
            assert!(check(sql, &google).is_ok(), "{sql}");
        }
        // The PostgreSQL dialect has no such hint: `@` is its absolute value.
        assert_eq!(verdict("SELECT @ a FROM t", &pg), "read");
    }

    #[test]
    fn a_call_that_sends_rows_to_a_model_is_refused_however_it_is_written() {
        let [google, pg] = dialects();
        for sql in [
            "SELECT * FROM ML.PREDICT(MODEL m, TABLE t)",
            "SELECT * FROM ML . PREDICT (MODEL m, TABLE t)",
            "SELECT * FROM ml.predict\u{a0}(MODEL m, TABLE t)",
            "SELECT * FROM SAFE.ML.PREDICT(MODEL m, TABLE t)",
            "SELECT * FROM `ML`.`PREDICT`(MODEL m, TABLE t)",
            "SELECT * FROM `ML.PREDICT`(MODEL m, TABLE t)",
            "SELECT * FROM ML./* c */PREDICT/* d */(MODEL m, TABLE t)",
            "SELECT * FROM ML.PREDICT@{remote_udf_max_rows_per_rpc=1}(MODEL m, TABLE t)",
            "SELECT AI.IF('x')",
            "SELECT ai . classify (name, ['a']) FROM t",
            "SELECT `AI`.SCORE(name) FROM t",
            "SELECT AI.IF\u{3000}(name) FROM t",
            "SELECT '''a''', AI.GENERATE(name) FROM t",
            "FROM t |> CALL AI.GENERATE_TABLE(MODEL m)",
            "SELECT * FROM t WHERE AI.IF(name)",
            "SELECT * FROM a JOIN b ON AI.IF(a.name)",
            "SELECT * FROM `M\\x4c`.PREDICT(MODEL m, TABLE t)",
            "EXPLAIN SELECT AI.IF('x')",
            "CREATE VIEW v SQL SECURITY INVOKER AS SELECT * FROM a JOIN b y ON AI.IF(y.s)",
            "CREATE MATERIALIZED VIEW v AS SELECT * FROM a JOIN b ON AI.IF(b.s)",
            "UPDATE t SET a = AI.GENERATE(b) WHERE id = 1",
        ] {
            assert!(judged(sql, &google).blocked_function.is_some(), "{sql}");
            assert_eq!(verdict(sql, &google), "refused", "{sql}");
            let message = check(sql, &google).unwrap_err().to_string();
            assert!(message.contains("to a model"), "{sql}: {message}");
        }
        for sql in [
            "SELECT spanner.ml_predict_row('{}', '{}')",
            "SELECT SPANNER . \"ml_predict_row\" ('{}', '{}')",
            "SELECT spanner.U&\"ml\\005Fpredict_row\"('{}', '{}')",
        ] {
            assert_eq!(verdict(sql, &pg), "refused", "{sql}");
        }
        for sql in [
            "SELECT 'AI.IF(x)' FROM t -- ML.PREDICT(",
            "SELECT ai.name, ml.predict FROM t AS ai",
            "SELECT * FROM t WHERE ai IN (1) AND predict(a) > 0",
            "INSERT INTO ai.t (a) VALUES (1)",
            "CREATE TABLE ai.t (a INT64) PRIMARY KEY (a)",
            "CREATE INDEX i ON ai.t (a)",
            "CREATE UNIQUE NULL_FILTERED INDEX i ON ai.t (a)",
            "CREATE SEARCH INDEX i ON ai.t (a)",
        ] {
            assert_eq!(judged(sql, &google).blocked_function, None, "{sql}");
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
