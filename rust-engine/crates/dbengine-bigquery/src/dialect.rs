//! BigQuery's GoogleSQL: quoting, what each statement of a text is, and how a read is cut into pages.
//!
//! The kit's lexer reads it, and judges what is dangerous and a `WHERE` that names no column, with the GoogleSQL rules the
//! Spanner driver uses. BigQuery also has procedural scripts, whose statements the `;` split leaves behind `BEGIN`,
//! `IF .. THEN` and the like: those are judged from each of their verbs.

use engine_driver_kit::api::SqlDialectInfo;
use engine_driver_kit::sql::{classify, tokens, where_changes_every_row, SqlLexOptions, SqlTokenKind};

const LEX: SqlLexOptions = SqlLexOptions::googlesql();
const UNCLOSED: &str = "a string, name or comment is not closed";
const EVERY_ROW_REASON: &str = "the WHERE names no column: it may change every row of the table";
const DYNAMIC_REASON: &str = "EXECUTE IMMEDIATE runs text that cannot be checked before it runs";
/// First words of a procedural statement, which may hold another statement behind them.
const PROCEDURAL: [&str; 11] = ["BEGIN", "IF", "ELSEIF", "ELSE", "WHILE", "LOOP", "REPEAT", "FOR", "CASE", "WHEN", "EXCEPTION"];
/// The words that start a statement which can need a confirmation.
const VERBS: [&str; 8] = ["DROP", "TRUNCATE", "ALTER", "GRANT", "REVOKE", "UPDATE", "DELETE", "MERGE"];

pub(crate) fn info() -> SqlDialectInfo {
    SqlDialectInfo {
        identifier_quote: "`".into(),
        string_literal_quote: "'".into(),
        supports_schemas: true,
        database_qualified_names: false,
        like_requires_text_cast: false,
        string_backslash_escapes: true,
        double_quote_identifiers: false,
        bracket_identifiers: false,
    }
}

pub(crate) fn push_ident(out: &mut String, name: &str) {
    out.push('`');
    for c in name.chars() {
        if c == '`' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('`');
}

/// `` `a`.`b`.`c` ``.
pub(crate) fn qualified(parts: &[&str]) -> String {
    let mut out = String::new();
    for part in parts {
        if !out.is_empty() {
            out.push('.');
        }
        push_ident(&mut out, part);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Statement {
    /// As written, without its `;`.
    pub sql: String,
    /// It only reads: it may be sent again, and a read-only run takes it.
    pub reads: bool,
    /// A query the driver may cut with `LIMIT .. OFFSET ..` of its own.
    pub takes_limit: bool,
}

impl Statement {
    /// The text with the driver's own page cut out of the whole result.
    pub(crate) fn limited(&self, limit: u64, offset: u64) -> String {
        // On a line of its own: the statement may end in a `--` comment.
        match offset {
            0 => format!("{}\nLIMIT {limit}", self.sql),
            offset => format!("{}\nLIMIT {limit} OFFSET {offset}", self.sql),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Script {
    pub statements: Vec<Statement>,
    /// Why the script needs the user's confirmation.
    pub danger: Option<&'static str>,
}

/// Why a statement that stands behind procedural words needs a confirmation.
fn hidden_danger(text: &str) -> Option<&'static str> {
    let found = tokens(text, &LEX).tokens;
    let word = |at: usize| (found[at].kind == SqlTokenKind::Word).then(|| text[found[at].range.clone()].to_ascii_uppercase());
    let first = (0..found.len()).find_map(word)?;
    // `label: LOOP ..`.
    let labelled = found.get(1).is_some_and(|token| &text[token.range.clone()] == ":");
    let procedural = labelled || PROCEDURAL.contains(&first.as_str());
    if !procedural && first != "EXECUTE" {
        return None;
    }
    (0..found.len()).find_map(|at| {
        let word = word(at)?;
        if word == "EXECUTE" {
            return Some(DYNAMIC_REASON);
        }
        if !VERBS.contains(&word.as_str()) {
            return None;
        }
        let rest = &text[found[at].range.start..];
        classify(rest, &LEX)
            .danger
            .map(|danger| danger.reason)
            .or_else(|| where_changes_every_row(rest, &LEX).then_some(EVERY_ROW_REASON))
    })
}

/// Whether `LIMIT .. OFFSET ..` can be appended to the query `sql`: a `SELECT` or `WITH` with no clause of its own that
/// would clash, and no pipe operator.
fn takes_limit(sql: &str) -> bool {
    let scan = tokens(sql, &LEX);
    let mut depth = 0_u32;
    let mut pipe = false;
    let mut first = None;
    for token in &scan.tokens {
        let text = &sql[token.range.clone()];
        match token.kind {
            SqlTokenKind::Open => depth += 1,
            SqlTokenKind::Close => depth = depth.saturating_sub(1),
            SqlTokenKind::Word => {
                first.get_or_insert_with(|| text.to_ascii_uppercase());
                if depth == 0 && ["LIMIT", "OFFSET", "FETCH", "FOR"].iter().any(|word| text.eq_ignore_ascii_case(word)) {
                    return false;
                }
            }
            SqlTokenKind::Other if pipe && text == ">" => return false,
            _ => {}
        }
        pipe = token.kind == SqlTokenKind::Other && text == "|";
    }
    matches!(first.as_deref(), Some("SELECT" | "WITH"))
}

/// The statements of `sql`. What is sent is what was judged: only ASCII blanks are cut from a statement, which the lexer
/// skips (`str::trim` would cut more, and leave the server with a `true` where the judged text had a word of its own).
pub(crate) fn split(sql: &str) -> Result<Script, &'static str> {
    if tokens(sql, &LEX).unterminated {
        return Err(UNCLOSED);
    }
    let classification = classify(sql, &LEX);
    let mut danger = classification.danger.map(|danger| danger.reason);
    let mut statements = Vec::new();
    for parsed in &classification.statements {
        let text = &sql[parsed.range.clone()];
        let first = tokens(text, &LEX)
            .tokens
            .into_iter()
            .find(|token| token.kind == SqlTokenKind::Word)
            .map(|token| text[token.range].to_ascii_uppercase());
        // Pipe syntax and graph queries are reads the classifier has no keyword for.
        let reads = !parsed.controls_transaction
            && (parsed.read_only || matches!(first.as_deref(), None | Some("FROM" | "GRAPH")));
        if where_changes_every_row(text, &LEX) {
            danger = danger.or(Some(EVERY_ROW_REASON));
        }
        danger = danger.or_else(|| hidden_danger(text));
        let sent = text.trim_ascii();
        statements.push(Statement { sql: sent.to_owned(), reads, takes_limit: reads && takes_limit(sent) });
    }
    Ok(Script { statements, danger })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reads(sql: &str) -> Vec<bool> {
        split(sql).unwrap().statements.into_iter().map(|statement| statement.reads).collect()
    }

    fn danger(sql: &str) -> Option<&'static str> {
        split(sql).unwrap().danger
    }

    #[test]
    fn only_a_read_is_taken_for_one() {
        assert_eq!(reads("SELECT 1; WITH a AS (SELECT 1) SELECT * FROM a; FROM t |> WHERE a; (SELECT 1); GRAPH g MATCH (n) RETURN n"), [true; 5]);
        for write in [
            "INSERT t (a) VALUES (1)",
            "UPDATE t SET a = 1 WHERE b = 2",
            "DELETE t WHERE a = 1",
            "MERGE t USING u ON false WHEN NOT MATCHED THEN INSERT ROW",
            "CREATE TABLE d.t (a INT64)",
            "CALL d.p()",
            "DECLARE x INT64",
            "SET x = 1",
            "BEGIN",
            "COMMIT TRANSACTION",
            "IF true THEN SELECT 1",
            "EXECUTE IMMEDIATE 'SELECT 1'",
            "EXPORT DATA OPTIONS (uri = 'gs://b/*') AS SELECT 1",
            "LOAD DATA INTO d.t FROM FILES (uris = ['gs://b/f'])",
            "ASSERT (SELECT true)",
        ] {
            assert_eq!(reads(write), [false], "{write}");
        }
        assert!(split("SELECT 'a; DROP TABLE t").is_err());
        assert_eq!(split("SELECT r'a\\';b', '''it's; x''' -- ; DROP TABLE t").unwrap().statements.len(), 1);
    }

    #[test]
    fn dangerous_statements_ask_first_wherever_they_stand() {
        for sql in [
            "DROP TABLE d.t",
            "TRUNCATE TABLE d.t",
            "ALTER TABLE d.t ADD COLUMN c INT64",
            "SELECT 1; drop schema d",
            "DELETE FROM d.t WHERE true",
            "DELETE d.t WHERE 1 = 1",
            "UPDATE d.t SET a = 1 WHERE TRUE",
            "BEGIN DROP TABLE d.t; END",
            "BEGIN TRANSACTION; DELETE FROM d.t WHERE true; COMMIT TRANSACTION",
            "IF x > 0 THEN DELETE FROM d.t WHERE true; END IF",
            "IF x > 0 THEN SELECT 1; ELSE TRUNCATE TABLE d.t; END IF",
            "WHILE true DO UPDATE d.t SET a = 1 WHERE true; END WHILE",
            "outer: LOOP DROP TABLE d.t; END LOOP",
            "EXECUTE IMMEDIATE 'DROP TABLE d.t'",
            "BEGIN EXECUTE IMMEDIATE sql; END",
        ] {
            assert!(danger(sql).is_some(), "{sql}");
        }
        for sql in [
            "CREATE TABLE d.t (a INT64)",
            "DELETE FROM d.t WHERE a = 1",
            "IF x > 0 THEN DELETE FROM d.t WHERE a = 1; END IF",
            "BEGIN TRANSACTION; UPDATE d.t SET a = 1 WHERE b = 2; COMMIT TRANSACTION",
            "SELECT 'DROP TABLE t', `execute` FROM d.t",
            "SELECT CASE WHEN a THEN 'delete' END FROM d.t",
        ] {
            assert_eq!(danger(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_read_takes_a_limit_unless_it_has_a_clause_that_would_clash() {
        let takes = |sql: &str| split(sql).unwrap().statements[0].takes_limit;
        for sql in ["SELECT * FROM t", "WITH a AS (SELECT 1) SELECT * FROM a ORDER BY 1", "SELECT (SELECT x FROM u LIMIT 1) FROM t"] {
            assert!(takes(sql), "{sql}");
        }
        for sql in ["SELECT * FROM t LIMIT 5", "SELECT * FROM t FOR SYSTEM_TIME AS OF x", "FROM t |> SELECT a", "SELECT * FROM t |> WHERE a", "DELETE FROM t WHERE a"] {
            assert!(!takes(sql), "{sql}");
        }
        assert_eq!(split("SELECT * FROM t -- all;").unwrap().statements[0].limited(11, 20), "SELECT * FROM t -- all;\nLIMIT 11 OFFSET 20");
        assert_eq!(qualified(&["example.com:app", "d", "Order`s\\"]), "`example.com:app`.`d`.`Order\\`s\\\\`");
    }
}
