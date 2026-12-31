//! BigQuery's GoogleSQL: quoting, what each statement of a text is, and how a read is cut into pages.
//!
//! The kit's lexer reads it, and judges what is dangerous and a `WHERE` that names no column, with the GoogleSQL rules the
//! Spanner driver uses. BigQuery also has procedural scripts, whose statements the `;` split leaves behind `BEGIN`,
//! `IF .. THEN` and the like: those are judged from each of their verbs.

use engine_driver_kit::api::SqlDialectInfo;
use engine_driver_kit::sql::{classify, tokens, where_changes_every_row, SqlLexOptions, SqlToken, SqlTokenKind};
use std::borrow::Cow;

const LEX: SqlLexOptions = SqlLexOptions::googlesql();
const UNCLOSED: &str = "a string, name or comment is not closed";
const EVERY_ROW_REASON: &str = "the WHERE names no column: it may change every row of the table";
const DYNAMIC_REASON: &str = "EXECUTE IMMEDIATE runs text that cannot be checked before it runs";
const CALL_REASON: &str = "CALL runs a procedure, whose statements cannot be checked before it runs";
const REPLACE_REASON: &str = "this replaces what is stored: the rows or the object there now are dropped";
const EXPORT_REASON: &str = "EXPORT DATA with overwrite replaces files that are already there";
const MERGE_REASON: &str = "a MERGE condition names no column: it may change or delete every row of the table";
/// First words of a procedural statement, which may hold another statement behind them.
const PROCEDURAL: [&str; 11] = ["BEGIN", "IF", "ELSEIF", "ELSE", "WHILE", "LOOP", "REPEAT", "FOR", "CASE", "WHEN", "EXCEPTION"];
/// The words that start a statement which can need a confirmation.
const VERBS: [&str; 13] =
    ["DROP", "TRUNCATE", "ALTER", "GRANT", "REVOKE", "UPDATE", "DELETE", "MERGE", "CREATE", "LOAD", "EXPORT", "CALL", "EXECUTE"];
/// The pipe operators that write (`|> DROP`, `|> SET` and `|> RENAME` only change the columns of the query).
const PIPE_WRITES: [&str; 6] = ["INSERT", "CREATE", "EXPORT", "UPDATE", "DELETE", "MERGE"];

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
    /// The text is one `BEGIN`, `COMMIT`, `ROLLBACK` or `SET TRANSACTION`, which would do nothing in a job of its own.
    pub lone_control: bool,
    /// A transaction is opened and no `COMMIT` or `ROLLBACK` follows it.
    pub unclosed: bool,
}

/// The tokens of one statement.
struct Scan<'a> {
    text: &'a str,
    tokens: Vec<SqlToken>,
}

impl<'a> Scan<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, tokens: tokens(text, &LEX).tokens }
    }

    fn len(&self) -> usize {
        self.tokens.len()
    }

    fn part(&self, at: usize) -> &'a str {
        self.tokens.get(at).map_or("", |token| &self.text[token.range.clone()])
    }

    /// Whether the token at `at` is the unquoted word `word`.
    fn is(&self, at: usize, word: &str) -> bool {
        self.tokens.get(at).is_some_and(|token| token.kind == SqlTokenKind::Word) && self.part(at).eq_ignore_ascii_case(word)
    }

    fn one_of(&self, at: usize, words: &[&str]) -> bool {
        words.iter().any(|word| self.is(at, word))
    }

    /// The name at `at`, without backticks.
    fn name(&self, at: usize) -> Option<&'a str> {
        match self.tokens.get(at)?.kind {
            SqlTokenKind::Word => Some(self.part(at)),
            SqlTokenKind::Quoted if self.part(at).starts_with('`') => Some(self.part(at).trim_matches('`')),
            _ => None,
        }
    }

    /// Whether a statement may start at `at`: the start, after a label, or after a procedural word.
    fn starts_command(&self, at: usize) -> bool {
        at == 0 || self.part(at - 1) == ":" || self.one_of(at - 1, &["THEN", "ELSE", "DO", "LOOP", "REPEAT", "BEGIN"])
    }

    /// Whether the token at `at` follows a `|>`.
    fn piped(&self, at: usize) -> bool {
        at >= 2 && self.part(at - 2) == "|" && self.part(at - 1) == ">"
    }

    /// Whether `BEGIN [TRANSACTION]` (`Some(true)`) or `COMMIT`/`ROLLBACK [TRANSACTION]` (`Some(false)`) is at `at`. A
    /// `BEGIN` with anything else behind it opens a block.
    fn transaction(&self, at: usize) -> Option<bool> {
        let ends = at + 1 == self.len() || self.is(at + 1, "TRANSACTION");
        match () {
            () if !ends || !self.starts_command(at) => None,
            () if self.is(at, "BEGIN") => Some(true),
            () if self.one_of(at, &["COMMIT", "ROLLBACK"]) => Some(false),
            () => None,
        }
    }

    /// The names `DECLARE` makes here, and the arguments of a procedure.
    fn declared(&self, names: &mut Vec<String>) {
        for at in (0..self.len()).filter(|at| self.is(*at, "DECLARE")) {
            let mut next = at + 1;
            while let Some(name) = self.name(next) {
                names.push(name.to_ascii_lowercase());
                if self.part(next + 1) != "," {
                    break;
                }
                next += 2;
            }
        }
        if !(self.is(0, "CREATE") && (self.is(1, "PROCEDURE") || self.is(3, "PROCEDURE"))) {
            return;
        }
        let mut depth = 0_u32;
        for at in 0..self.len() {
            match self.tokens[at].kind {
                SqlTokenKind::Open => depth += 1,
                SqlTokenKind::Close if depth == 1 => return,
                SqlTokenKind::Close => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 1 && (self.tokens[at].kind == SqlTokenKind::Open || self.part(at) == ",") {
                let first = at + 1 + usize::from(self.one_of(at + 1, &["IN", "OUT", "INOUT"]));
                names.extend(self.name(first).map(str::to_ascii_lowercase));
            }
        }
    }

    /// The text with every variable of the script (`declared`, and every `@@system` one) written as `1`, so that a
    /// condition of variables alone is judged as naming no column.
    fn without_variables(&self, declared: &[String]) -> Cow<'a, str> {
        let mut out = String::new();
        let (mut copied, mut at) = (0, 0);
        while at < self.len() {
            let mut end = at;
            if self.part(at) == "@" {
                while self.part(end) == "@" {
                    end += 1;
                }
                while self.part(end + 1) == "." {
                    end += 2;
                }
            } else {
                let variable = self.name(at).is_some_and(|name| declared.iter().any(|known| name.eq_ignore_ascii_case(known)));
                let previous = at.checked_sub(1);
                // Not a column of a table, a function or a table's name.
                let other = previous.is_some_and(|previous| {
                    self.part(previous) == "." || self.one_of(previous, &["UPDATE", "DELETE", "FROM", "INTO", "MERGE", "TABLE", "JOIN", "USING", "AS"])
                }) || matches!(self.part(at + 1), "." | "(");
                if !variable || other {
                    at += 1;
                    continue;
                }
            }
            let last = end.min(self.len() - 1);
            out.push_str(&self.text[copied..self.tokens[at].range.start]);
            out.push('1');
            copied = self.tokens[last].range.end;
            at = last + 1;
        }
        match copied {
            0 => Cow::Borrowed(self.text),
            _ => {
                out.push_str(&self.text[copied..]);
                Cow::Owned(out)
            }
        }
    }

    /// Why this statement drops or overwrites something without being a `DROP` or a `DELETE`.
    fn replaces(&self) -> Option<&'static str> {
        match () {
            () if self.is(0, "CALL") && self.name(1).is_some() => Some(CALL_REASON),
            () if self.is(0, "EXECUTE") => Some(DYNAMIC_REASON),
            () if self.is(0, "CREATE") && self.is(1, "OR") && self.is(2, "REPLACE") => {
                let stored = (self.is(3, "TABLE") && !self.is(4, "FUNCTION"))
                    || self.one_of(3, &["SNAPSHOT", "EXTERNAL", "MATERIALIZED", "MODEL"]);
                stored.then_some(REPLACE_REASON)
            }
            () if self.is(0, "LOAD") && self.is(1, "DATA") && self.is(2, "OVERWRITE") => Some(REPLACE_REASON),
            () if self.is(0, "EXPORT") && self.is(1, "DATA") => {
                // Anything but a plain `false` may be true.
                let overwrite = (2..self.len()).any(|at| self.is(at, "overwrite") && self.part(at + 1) == "=" && !self.is(at + 2, "false"));
                overwrite.then_some(EXPORT_REASON)
            }
            () => None,
        }
    }

    /// The `DELETE` and `UPDATE` actions of a `MERGE` whose conditions choose no row by what it holds.
    fn merge(&self) -> Option<&'static str> {
        if !self.is(0, "MERGE") {
            return None;
        }
        // The positions of `ON`, `WHEN` and `THEN` outside parentheses and `CASE`.
        let (mut depth, mut cases) = (0_u32, 0_u32);
        let mut marks = Vec::new();
        for at in 0..self.len() {
            match self.tokens[at].kind {
                SqlTokenKind::Open => depth += 1,
                SqlTokenKind::Close => depth = depth.saturating_sub(1),
                _ if depth > 0 => {}
                _ if self.is(at, "CASE") => cases += 1,
                _ if self.is(at, "END") => cases = cases.saturating_sub(1),
                _ if cases == 0 && self.one_of(at, &["ON", "WHEN", "THEN"]) => marks.push(at),
                _ => {}
            }
        }
        let after = |from: usize, word: &str| marks.iter().copied().find(|at| *at > from && self.is(*at, word));
        let names_no_column = |from: usize, to: usize| {
            from < to && {
                let condition = &self.text[self.tokens[from].range.start..self.tokens[to - 1].range.end];
                where_changes_every_row(&format!("DELETE FROM t WHERE {condition}"), &LEX)
            }
        };
        let on = marks.iter().copied().find(|at| self.is(*at, "ON"))?;
        let matched = after(on, "WHEN").is_some_and(|when| names_no_column(on + 1, when));
        for when in marks.iter().copied().filter(|at| self.is(*at, "WHEN")) {
            let Some(then) = after(when, "THEN") else { break };
            let and = (when + 1..then).find(|at| self.is(*at, "AND"));
            let chooses_none = and.map(|and| names_no_column(and + 1, then));
            if self.is(then + 1, "DELETE") && chooses_none == Some(true) {
                return Some(MERGE_REASON);
            }
            if self.is(then + 1, "UPDATE") && matched && chooses_none != Some(false) {
                return Some(MERGE_REASON);
            }
        }
        None
    }
}

/// Why the statement that starts `text` needs a confirmation.
fn own_danger(text: &str, declared: &[String]) -> Option<&'static str> {
    let scan = Scan::new(text);
    let judged = scan.without_variables(declared);
    classify(text, &LEX)
        .danger
        .map(|danger| danger.reason)
        .or_else(|| where_changes_every_row(&judged, &LEX).then_some(EVERY_ROW_REASON))
        .or_else(|| Scan::new(&judged).merge())
        .or_else(|| scan.replaces())
}

/// Why the statement, or one that stands inside it (behind procedural words, in a procedure's body, after `|>`), needs a
/// confirmation.
fn statement_danger(text: &str, declared: &[String]) -> Option<&'static str> {
    if let Some(reason) = own_danger(text, declared) {
        return Some(reason);
    }
    let scan = Scan::new(text);
    // `label: LOOP ..`.
    let procedural = scan.part(1) == ":" || scan.one_of(0, &PROCEDURAL);
    // The first statement of a body is behind the `BEGIN` of the `CREATE` itself.
    let mut body = false;
    let procedure = scan.is(0, "CREATE") && (scan.is(1, "PROCEDURE") || scan.is(3, "PROCEDURE"));
    (1..scan.len()).find_map(|at| {
        body |= procedure && scan.is(at, "BEGIN");
        // `THEN DELETE` and `THEN UPDATE SET` are the actions of a `MERGE`, judged with it.
        let action = (scan.is(at, "DELETE") && (at + 1 == scan.len() || scan.is(at + 1, "WHEN")))
            || (scan.is(at, "UPDATE") && scan.is(at + 1, "SET"));
        let verb = match scan.piped(at) {
            // Behind `|>` most of these words change the columns of a query.
            true => scan.one_of(at, &PIPE_WRITES),
            false => (procedural || body) && scan.one_of(at, &VERBS),
        };
        if !verb || action {
            return None;
        }
        own_danger(&text[scan.tokens[at].range.start..], declared)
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
    let texts: Vec<&str> = classification.statements.iter().map(|parsed| &sql[parsed.range.clone()]).collect();
    let mut declared = Vec::new();
    for text in &texts {
        Scan::new(text).declared(&mut declared);
    }
    let mut danger = None;
    let mut open = false;
    let mut statements = Vec::new();
    for (parsed, text) in classification.statements.iter().zip(&texts) {
        let scan = Scan::new(text);
        let pipe_writes = (0..scan.len()).any(|at| scan.piped(at) && scan.one_of(at, &PIPE_WRITES));
        // Pipe syntax and graph queries are reads the classifier has no keyword for.
        let first = (0..scan.len()).find(|at| scan.tokens[*at].kind == SqlTokenKind::Word);
        let reads = !parsed.controls_transaction
            && !pipe_writes
            && (parsed.read_only || first.is_none_or(|at| scan.one_of(at, &["FROM", "GRAPH"])));
        for opens in (0..scan.len()).filter_map(|at| scan.transaction(at)) {
            open = opens;
        }
        danger = danger.or_else(|| statement_danger(text, &declared));
        let sent = text.trim_ascii();
        statements.push(Statement { sql: sent.to_owned(), reads, takes_limit: reads && takes_limit(sent) });
    }
    let lone_control = match texts.as_slice() {
        [only] => {
            let scan = Scan::new(only);
            scan.transaction(0).is_some() || (scan.is(0, "SET") && scan.is(1, "TRANSACTION"))
        }
        _ => false,
    };
    Ok(Script { statements, danger, lone_control, unclosed: open })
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

    #[test]
    fn what_replaces_stored_rows_or_runs_unseen_text_asks_first() {
        for sql in [
            "CREATE OR REPLACE TABLE d.t (a INT64)",
            "create or replace table d.t as select 1",
            "CREATE OR REPLACE SNAPSHOT TABLE d.s CLONE d.t",
            "CREATE OR REPLACE EXTERNAL TABLE d.t OPTIONS (uris = ['gs://b/f'])",
            "CREATE OR REPLACE MATERIALIZED VIEW d.v AS SELECT 1",
            "LOAD DATA OVERWRITE d.t FROM FILES (uris = ['gs://b/f'])",
            "EXPORT DATA OPTIONS (uri = 'gs://b/*', overwrite = true) AS SELECT 1",
            "EXPORT DATA OPTIONS (uri = 'gs://b/*', overwrite=flag) AS SELECT 1",
            "CALL d.p()",
            "CALL `p.d.p`(1)",
            "SELECT 1; CALL d.p()",
            "IF x THEN CALL d.p(); END IF",
            "BEGIN CREATE OR REPLACE TABLE d.t (a INT64); END",
            "IF x THEN LOAD DATA OVERWRITE d.t FROM FILES (uris = ['gs://b/f']); END IF",
            "BEGIN EXPORT DATA OPTIONS (overwrite = true) AS SELECT 1; END",
            "FROM d.t |> EXPORT DATA OPTIONS (overwrite = true)",
            "FROM d.t |> CREATE OR REPLACE TABLE d.u",
            "CREATE PROCEDURE d.p() BEGIN DROP TABLE d.t; END",
            "CREATE OR REPLACE PROCEDURE d.p(x INT64) BEGIN DELETE FROM d.t WHERE true; END",
            "CREATE PROCEDURE d.p(x BOOL) BEGIN DELETE FROM d.t WHERE x; END",
            "CREATE PROCEDURE d.p() BEGIN TRUNCATE TABLE d.t; SELECT 1; END",
        ] {
            assert!(danger(sql).is_some(), "{sql}");
        }
        for sql in [
            "CREATE TABLE IF NOT EXISTS d.t (a INT64)",
            "CREATE OR REPLACE VIEW d.v AS SELECT 1",
            "CREATE OR REPLACE FUNCTION d.f() AS (1)",
            "CREATE OR REPLACE TABLE FUNCTION d.f() AS SELECT 1",
            "CREATE OR REPLACE TEMP TABLE t AS SELECT 1",
            "LOAD DATA INTO d.t FROM FILES (uris = ['gs://b/f'])",
            "EXPORT DATA OPTIONS (uri = 'gs://b/*', overwrite = false) AS SELECT 1",
            "EXPORT DATA OPTIONS (uri = 'gs://b/*') AS SELECT 1",
            "SELECT call FROM d.t",
            "CREATE PROCEDURE d.p() BEGIN SELECT 1; END",
        ] {
            assert_eq!(danger(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_condition_of_variables_names_no_column() {
        for sql in [
            "DECLARE flag BOOL DEFAULT TRUE; DELETE FROM d.t WHERE flag",
            "DECLARE a, b INT64; UPDATE d.t SET x = 1 WHERE a = b",
            "DECLARE `n` INT64; DELETE d.t WHERE N > 0",
            "DELETE FROM d.t WHERE @@row_count IS NULL",
            "DECLARE go BOOL; IF go THEN DELETE FROM d.t WHERE go; END IF",
            "MERGE d.t USING d.s ON false WHEN NOT MATCHED BY SOURCE THEN UPDATE SET a = 1",
            "MERGE d.t USING d.s ON 1 = 1 WHEN MATCHED THEN UPDATE SET a = 1",
            "MERGE d.t USING d.s ON t.id = s.id WHEN MATCHED AND true THEN DELETE",
            "DECLARE go BOOL; MERGE d.t USING d.s ON t.id = s.id WHEN MATCHED AND go THEN DELETE",
            "DECLARE go BOOL; MERGE d.t AS t USING d.s AS s ON go WHEN MATCHED AND go THEN UPDATE SET a = 1",
            "MERGE d.t USING d.s ON false WHEN NOT MATCHED BY SOURCE THEN DELETE",
            "IF x THEN MERGE d.t USING d.s ON true WHEN MATCHED THEN UPDATE SET a = 1; END IF",
        ] {
            assert!(danger(sql).is_some(), "{sql}");
        }
        for sql in [
            "DECLARE low INT64; DELETE FROM d.t WHERE id < low",
            "DECLARE id INT64; DELETE FROM d.t WHERE d.t.id = 1",
            "DECLARE flag BOOL; UPDATE flag SET a = 1 WHERE b = 2",
            "MERGE d.t USING d.s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = s.a WHEN NOT MATCHED THEN INSERT ROW",
            "MERGE d.t USING d.s ON t.id = s.id WHEN MATCHED AND s.gone THEN DELETE",
            "MERGE d.t USING d.s ON false WHEN NOT MATCHED BY SOURCE AND t.day = '2024-01-01' THEN DELETE WHEN NOT MATCHED THEN INSERT ROW",
            "MERGE d.t USING d.s ON CASE WHEN t.a THEN t.id ELSE 0 END = s.id WHEN MATCHED THEN UPDATE SET a = 1",
            "IF x THEN MERGE d.t USING d.s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1; END IF",
        ] {
            assert_eq!(danger(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_pipe_that_writes_is_not_a_read() {
        for sql in [
            "FROM d.t |> INSERT INTO d.u",
            "SELECT 1 |> CREATE TABLE d.u",
            "FROM d.t |> WHERE a |> EXPORT DATA OPTIONS (uri = 'gs://b/*')",
        ] {
            assert_eq!(reads(sql), [false], "{sql}");
        }
        for sql in ["FROM d.t |> DROP a", "FROM d.t |> SET a = 1 |> RENAME a AS b", "FROM d.t |> CALL d.f()", "SELECT a | b > 0 FROM t"] {
            assert_eq!(reads(sql), [true], "{sql}");
            assert_eq!(danger(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_transaction_is_closed_in_its_own_script() {
        for sql in ["BEGIN", "BEGIN TRANSACTION", "COMMIT", "COMMIT TRANSACTION;", "ROLLBACK", "SET TRANSACTION ISOLATION LEVEL x"] {
            assert!(split(sql).unwrap().lone_control, "{sql}");
        }
        for sql in [
            "BEGIN TRANSACTION; UPDATE d.t SET a = 1 WHERE b = 2",
            "BEGIN; DELETE FROM d.t WHERE a = 1",
            "BEGIN BEGIN TRANSACTION; SELECT 1; END",
            "BEGIN TRANSACTION; COMMIT; BEGIN TRANSACTION",
        ] {
            let script = split(sql).unwrap();
            assert!(script.unclosed && !script.lone_control, "{sql}");
        }
        for sql in [
            "BEGIN TRANSACTION; UPDATE d.t SET a = 1 WHERE b = 2; COMMIT TRANSACTION",
            "BEGIN; SELECT 1; ROLLBACK",
            "BEGIN SELECT 1; END",
            "BEGIN\n SELECT 1;\nEND",
            "BEGIN TRANSACTION; IF x THEN ROLLBACK TRANSACTION; END IF",
            "BEGIN BEGIN TRANSACTION; COMMIT TRANSACTION; EXCEPTION WHEN ERROR THEN ROLLBACK TRANSACTION; END",
            "SELECT commit, begin FROM d.t; SELECT CASE WHEN a THEN commit END FROM d.t",
        ] {
            let script = split(sql).unwrap();
            assert!(!script.unclosed && !script.lone_control, "{sql}");
        }
    }
}
