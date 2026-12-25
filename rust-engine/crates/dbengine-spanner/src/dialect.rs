//! The two dialects of a Spanner database (GoogleSQL and PostgreSQL): quoting, what each statement
//! of a text is, and how a read is cut into pages.
//!
//! The kit's lexer reads both. GoogleSQL has two things it does not know, which are blanked out of
//! the copy it reads ([`lexable`]; byte offsets stay): triple-quoted strings, inside which quotes
//! need no escape, and `@{..}` hints, which may stand before the first keyword.

use engine_driver_kit::api::SqlDialectInfo;
use engine_driver_kit::sql::{classify, tokens, Keyword, SqlLexOptions, SqlToken, SqlTokenKind};
use std::borrow::Cow;
use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialect {
    Google,
    Postgres,
}

impl Dialect {
    /// From the database resource's `databaseDialect` (absent for GoogleSQL databases).
    pub(crate) fn of(name: Option<&str>) -> Option<Self> {
        match name {
            None | Some("GOOGLE_STANDARD_SQL" | "DATABASE_DIALECT_UNSPECIFIED") => Some(Self::Google),
            Some("POSTGRESQL") => Some(Self::Postgres),
            Some(_) => None,
        }
    }

    /// From the database resource's `databaseDialect` field.
    pub(crate) fn read(field: &serde_json::Value) -> Option<Self> {
        match field {
            serde_json::Value::Null => Self::of(None),
            field => Self::of(Some(field.as_str()?)),
        }
    }

    pub(crate) fn info(self) -> SqlDialectInfo {
        let google = self == Self::Google;
        SqlDialectInfo {
            identifier_quote: if google { "`" } else { "\"" }.into(),
            string_literal_quote: "'".into(),
            supports_schemas: true,
            database_qualified_names: false,
            // PostgreSQL's `LIKE` takes text only; the host then writes `col::text`, which GoogleSQL lacks.
            like_requires_text_cast: !google,
            string_backslash_escapes: google,
            double_quote_identifiers: !google,
            bracket_identifiers: false,
        }
    }

    pub(crate) fn lex(self) -> SqlLexOptions {
        match self {
            Self::Postgres => SqlLexOptions::postgres(),
            Self::Google => {
                let mut options = SqlLexOptions::mysql();
                options.dash_comment_needs_space = false;
                options.executable_comments = false;
                options.line_comment_ends_at_cr = true;
                options.backslash_in_identifiers = true;
                options
            }
        }
    }

    /// The schema unqualified names are in.
    pub(crate) fn default_schema(self) -> &'static str {
        match self {
            Self::Google => "",
            Self::Postgres => "public",
        }
    }

    pub(crate) fn push_ident(self, out: &mut String, name: &str) {
        let quote = if self == Self::Google { '`' } else { '"' };
        out.push(quote);
        for c in name.chars() {
            match self {
                Self::Google if c == '`' || c == '\\' => out.push('\\'),
                Self::Postgres if c == '"' => out.push('"'),
                _ => {}
            }
            out.push(c);
        }
        out.push(quote);
    }

    /// `schema.table`, the default schema left out.
    pub(crate) fn qualified(self, schema: &str, table: &str) -> String {
        let mut out = String::new();
        if !schema.is_empty() && schema != self.default_schema() {
            self.push_ident(&mut out, schema);
            out.push('.');
        }
        self.push_ident(&mut out, table);
        out
    }

    /// The placeholder of parameter `number` (from 1), which `params` names `p{number}`.
    pub(crate) fn placeholder(self, number: usize) -> String {
        match self {
            Self::Google => format!("@p{number}"),
            Self::Postgres => format!("${number}"),
        }
    }
}

/// The end (exclusive) of the quoted run that opens at `start`, `quotes` quote bytes long; a
/// backslash escapes. `None`: it never closes.
fn close_of(bytes: &[u8], start: usize, quotes: usize) -> Option<usize> {
    let quote = bytes[start];
    let mut at = start + quotes;
    while at < bytes.len() {
        if bytes[at] == b'\\' {
            at += 2;
            continue;
        }
        if bytes[at..].len() >= quotes && bytes[at..at + quotes].iter().all(|byte| *byte == quote) {
            return Some(at + quotes);
        }
        at += 1;
    }
    None
}

const UNCLOSED: &str = "a string, name or comment is not closed";

/// The text as the lexer can read it (see the module): the same length, byte for byte.
pub(crate) fn lexable(sql: &str, dialect: Dialect) -> Result<Cow<'_, str>, &'static str> {
    if dialect == Dialect::Postgres {
        return match tokens(sql, &dialect.lex()).unterminated {
            true => Err(UNCLOSED),
            false => Ok(Cow::Borrowed(sql)),
        };
    }
    let bytes = sql.as_bytes();
    let mut blanks: Vec<Range<usize>> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let next = bytes.get(at + 1).copied();
        match bytes[at] {
            b'#' => at = line_end(bytes, at),
            b'-' if next == Some(b'-') => at = line_end(bytes, at),
            b'/' if next == Some(b'*') => {
                at = sql[at + 2..].find("*/").map(|end| at + 2 + end + 2).ok_or(UNCLOSED)?;
            }
            b'`' => at = close_of(bytes, at, 1).ok_or(UNCLOSED)?,
            quote @ (b'\'' | b'"') => {
                let triple = next == Some(quote) && bytes.get(at + 2) == Some(&quote);
                let end = close_of(bytes, at, if triple { 3 } else { 1 }).ok_or(UNCLOSED)?;
                if triple {
                    // What is left is one plain string of the same length.
                    blanks.push(at + 1..end - 1);
                }
                at = end;
            }
            b'@' if next == Some(b'{') => {
                let mut end = at + 2;
                loop {
                    match bytes.get(end) {
                        None => return Err("a `@{` hint is not closed"),
                        Some(b'}') => break,
                        Some(b'\'' | b'"' | b'`') => end = close_of(bytes, end, 1).ok_or(UNCLOSED)?,
                        Some(_) => end += 1,
                    }
                }
                blanks.push(at..end + 1);
                at = end + 1;
            }
            _ => at += 1,
        }
    }
    if blanks.is_empty() {
        return Ok(Cow::Borrowed(sql));
    }
    let mut masked = bytes.to_vec();
    for range in blanks {
        masked[range].fill(b' ');
    }
    // Whole literals and hints were blanked between ASCII delimiters, so the text is still UTF-8.
    String::from_utf8(masked).map(Cow::Owned).map_err(|_| UNCLOSED)
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..].iter().position(|byte| matches!(byte, b'\n' | b'\r')).map_or(bytes.len(), |end| from + end)
}

/// What Spanner does with one statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Class {
    /// Runs in a single-use read-only transaction, where the server refuses any write.
    Query,
    /// Runs in a read-write transaction.
    Dml,
    /// A schema change (`updateDdl`).
    Ddl,
    /// `EXPLAIN [ANALYZE]`: the statement after it, planned or profiled.
    Explain { profile: bool, statement: Box<Statement> },
    /// `BEGIN`, `COMMIT`, `SET TRANSACTION` ...: refused.
    Transaction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Statement {
    /// As written, without its `;`.
    pub sql: String,
    pub class: Class,
    /// Its first word, in capitals.
    pub verb: String,
    /// A query the driver may cut with `LIMIT .. OFFSET ..` of its own.
    pub takes_limit: bool,
}

#[derive(Debug)]
pub(crate) struct Script {
    pub statements: Vec<Statement>,
    /// Why the script needs the user's confirmation.
    pub danger: Option<&'static str>,
}

const RENAME_REASON: &str = "RENAME changes the name every query uses";
const EVERY_ROW_REASON: &str = "the WHERE is always true: every row of the table is changed";

/// A statement's tokens, to judge its `WHERE`.
struct Condition<'a> {
    /// As written, and the copy the lexer reads (the same offsets).
    sql: &'a str,
    masked: &'a str,
    dialect: Dialect,
}

impl Condition<'_> {
    fn is(&self, token: &SqlToken, word: &str) -> bool {
        token.kind == SqlTokenKind::Word && self.masked[token.range.clone()].eq_ignore_ascii_case(word)
    }

    /// Where the first `word` outside parentheses is.
    fn position(&self, tokens: &[SqlToken], words: &[&str]) -> Option<usize> {
        let mut depth = 0_u32;
        tokens.iter().position(|token| {
            match token.kind {
                SqlTokenKind::Open => depth += 1,
                SqlTokenKind::Close => depth = depth.saturating_sub(1),
                _ => return depth == 0 && words.iter().any(|word| self.is(token, word)),
            }
            false
        })
    }

    fn split<'t>(&self, mut tokens: &'t [SqlToken], word: &str) -> Vec<&'t [SqlToken]> {
        let mut parts = Vec::new();
        while let Some(at) = self.position(tokens, &[word]) {
            parts.push(&tokens[..at]);
            tokens = &tokens[at + 1..];
        }
        parts.push(tokens);
        parts
    }

    /// A number, a string or a boolean, as written.
    fn literal(&self, token: &SqlToken) -> Option<&str> {
        let text = &self.sql[token.range.clone()];
        let is_literal = match token.kind {
            SqlTokenKind::Number => true,
            SqlTokenKind::Word => text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false"),
            // `"..."` is a string in GoogleSQL only; backticks are names.
            SqlTokenKind::Quoted => text.starts_with('\'') || (self.dialect == Dialect::Google && text.starts_with('"')),
            _ => false,
        };
        is_literal.then_some(text)
    }

    /// Whether `tokens` is true whatever a row holds, as far as the words say.
    fn always_true(&self, tokens: &[SqlToken]) -> bool {
        let any = self.split(tokens, "OR");
        if any.len() > 1 {
            return any.into_iter().any(|part| self.always_true(part));
        }
        let all = self.split(tokens, "AND");
        if all.len() > 1 {
            return all.into_iter().all(|part| self.always_true(part));
        }
        match tokens {
            [token] => self.is(token, "TRUE"),
            [not, rest @ ..] if self.is(not, "NOT") => match rest {
                [value] => self.is(value, "FALSE"),
                [open, value, close] => open.kind == SqlTokenKind::Open && close.kind == SqlTokenKind::Close && self.is(value, "FALSE"),
                _ => false,
            },
            [first, inner @ .., last] if first.kind == SqlTokenKind::Open && last.kind == SqlTokenKind::Close => {
                self.always_true(inner)
            }
            [left, equals, right] if &self.masked[equals.range.clone()] == "=" => {
                self.literal(left).zip(self.literal(right)).is_some_and(|(left, right)| left.eq_ignore_ascii_case(right) && (left == right || left.len() >= 4))
            }
            _ => false,
        }
    }

    /// Whether the statement's own `WHERE` (not a subquery's) is always true.
    fn changes_every_row(&self) -> bool {
        let tokens = tokens(self.masked, &self.dialect.lex()).tokens;
        let Some(start) = self.position(&tokens, &["WHERE"]) else {
            return false;
        };
        let clause = &tokens[start + 1..];
        let mut end = self.position(clause, &["RETURNING", "ASSERT_ROWS_MODIFIED"]).unwrap_or(clause.len());
        // `THEN RETURN`, not the `THEN` of a `CASE`.
        if let Some(at) = self.position(clause, &["RETURN"]) {
            if at > 0 && self.is(&clause[at - 1], "THEN") {
                end = end.min(at - 1);
            }
        }
        self.always_true(&clause[..end])
    }
}

pub(crate) fn split(sql: &str, dialect: Dialect) -> Result<Script, &'static str> {
    let options = dialect.lex();
    let masked = lexable(sql, dialect)?;
    let classification = classify(&masked, &options);
    let mut danger = classification.danger.map(|danger| danger.reason);
    let mut statements = Vec::new();
    for parsed in &classification.statements {
        let range = parsed.range.clone();
        let masked = &masked[range.clone()];
        let mut words = tokens(masked, &options)
            .tokens
            .into_iter()
            .filter(|token| token.kind == SqlTokenKind::Word)
            .map(|token| token.range);
        let Some(first) = words.next() else {
            statements.push(statement(sql[range].trim(), masked.trim(), Class::Query, dialect));
            continue;
        };
        let word = masked[first.clone()].to_ascii_uppercase();
        if word == "EXPLAIN" {
            let second = words.next().filter(|second| masked[second.clone()].eq_ignore_ascii_case("ANALYZE"));
            let after = second.as_ref().map_or(first.end, |second| second.end);
            let inner = split(&sql[range.start + after..range.end], dialect)?;
            let mut inner = inner.statements.into_iter();
            let (Some(inner), None) = (inner.next(), inner.next()) else {
                return Err("EXPLAIN takes one statement");
            };
            let class = Class::Explain { profile: second.is_some(), statement: Box::new(inner) };
            statements.push(Statement { sql: sql[range].trim().to_owned(), verb: word, class, takes_limit: false });
            continue;
        }
        let class = match word.as_str() {
            _ if parsed.controls_transaction => Class::Transaction,
            "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "MERGE" | "CALL" => Class::Dml,
            "CREATE" | "DROP" | "ALTER" | "GRANT" | "REVOKE" | "ANALYZE" | "TRUNCATE" | "COMMENT" => Class::Ddl,
            "RENAME" => {
                danger = danger.or(Some(RENAME_REASON));
                Class::Ddl
            }
            // A `WITH` whose statement or CTEs write; a locking clause also lands here, which only
            // costs a read-write transaction.
            "WITH" if !parsed.read_only && parsed.keyword == Some(Keyword::With) => Class::Dml,
            _ => Class::Query,
        };
        let condition = Condition { sql: &sql[range.clone()], masked, dialect };
        if matches!(word.as_str(), "UPDATE" | "DELETE") && condition.changes_every_row() {
            danger = danger.or(Some(EVERY_ROW_REASON));
        }
        statements.push(Statement { verb: word, ..statement(sql[range].trim(), masked.trim(), class, dialect) });
    }
    Ok(Script { statements, danger })
}

/// Whether `LIMIT .. OFFSET ..` can be appended to the query `masked`: a `SELECT` or `WITH` with no
/// clause of its own that would clash, and no pipe operator.
fn takes_limit(masked: &str, dialect: Dialect) -> bool {
    let scan = tokens(masked, &dialect.lex());
    let mut depth = 0_u32;
    let mut pipe = false;
    let mut first = None;
    for token in &scan.tokens {
        let text = &masked[token.range.clone()];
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

fn statement(sql: &str, masked: &str, class: Class, dialect: Dialect) -> Statement {
    let takes_limit = class == Class::Query && takes_limit(masked, dialect);
    Statement { sql: sql.to_owned(), verb: String::new(), class, takes_limit }
}

impl Statement {
    /// Whether it only reads: what a read-only run allows.
    pub(crate) fn reads_only(&self) -> bool {
        match &self.class {
            Class::Query => true,
            Class::Explain { statement, .. } => statement.class == Class::Query,
            _ => false,
        }
    }

    /// The text with the driver's own page cut out of the whole result.
    pub(crate) fn limited(&self, limit: u64, offset: u64) -> String {
        // On a line of its own: the statement may end in a `--` comment.
        match offset {
            0 => format!("{}\nLIMIT {limit}", self.sql),
            offset => format!("{}\nLIMIT {limit} OFFSET {offset}", self.sql),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classes(sql: &str) -> Vec<Class> {
        split(sql, Dialect::Google).unwrap().statements.into_iter().map(|statement| statement.class).collect()
    }

    #[test]
    fn statements_are_told_apart() {
        assert_eq!(classes("SELECT 1; FROM t |> WHERE a; (SELECT 1); GRAPH g MATCH (n) RETURN n"), vec![Class::Query; 4]);
        assert_eq!(classes("insert into t (a) values (1); UPDATE t SET a=1 WHERE true; delete from t where true"), vec![Class::Dml; 3]);
        assert_eq!(classes("CREATE TABLE t (a INT64) PRIMARY KEY (a); analyze; RENAME TABLE a TO b"), vec![Class::Ddl; 3]);
        assert_eq!(classes("BEGIN; COMMIT; rollback; SET TRANSACTION READ ONLY"), vec![Class::Transaction; 4]);
        assert_eq!(classes("WITH a AS (SELECT 1) SELECT * FROM a"), vec![Class::Query]);
        assert_eq!(classes("@{USE_ADDITIONAL_PARALLELISM=TRUE} SELECT 1"), vec![Class::Query]);
        assert_eq!(classes("@{pdml_max_parallelism=1} DELETE FROM t WHERE true"), vec![Class::Dml]);
        let script = split("EXPLAIN ANALYZE SELECT 1", Dialect::Postgres).unwrap();
        let Class::Explain { profile: true, statement } = &script.statements[0].class else { panic!("{script:?}") };
        assert_eq!((statement.sql.as_str(), statement.class.clone()), ("SELECT 1", Class::Query));
        assert!(!split("EXPLAIN DELETE FROM t WHERE true", Dialect::Google).unwrap().statements[0].reads_only());
    }

    #[test]
    fn a_semicolon_inside_any_string_form_does_not_cut_the_statement() {
        for sql in [
            "SELECT '''it's; DROP TABLE t''' AS a",
            "SELECT \"\"\"say \"hi\"; DROP TABLE t\"\"\"",
            "SELECT r'a\\';b'",
            "SELECT `a;b` FROM t # ; DROP TABLE t",
            "SELECT 1 -- ; DROP TABLE t",
            "SELECT /* ; DROP TABLE t */ 1",
            "SELECT '''x\\''' ; y''' AS z",
        ] {
            let script = split(sql, Dialect::Google).unwrap();
            assert_eq!(script.statements.len(), 1, "{sql}: {script:?}");
            assert_eq!(script.statements[0].sql, sql);
            assert_eq!(script.danger, None, "{sql}");
        }
        for sql in ["SELECT '''abc'; DROP TABLE t", "SELECT 'a; DROP TABLE t", "SELECT /* 1; DROP TABLE t"] {
            assert!(split(sql, Dialect::Google).is_err(), "{sql}");
        }
        assert!(split("SELECT $$a;b$$, E'x\\';y'", Dialect::Postgres).unwrap().statements.len() == 1);
        assert!(split("SELECT 'a; DROP TABLE t", Dialect::Postgres).is_err());
    }

    #[test]
    fn dangerous_statements_ask_first() {
        for sql in ["DROP TABLE t", "ALTER TABLE t ADD COLUMN c INT64", "SELECT 1; drop index i", "DELETE FROM t", "RENAME TABLE a TO b"] {
            assert!(split(sql, Dialect::Google).unwrap().danger.is_some(), "{sql}");
        }
        for sql in ["CREATE TABLE t (a INT64) PRIMARY KEY (a)", "DELETE FROM t WHERE a = 1", "SELECT 'DROP TABLE t'"] {
            assert_eq!(split(sql, Dialect::Google).unwrap().danger, None, "{sql}");
        }
    }

    #[test]
    fn a_read_takes_a_limit_unless_it_has_a_clause_that_would_clash() {
        let takes = |sql: &str| split(sql, Dialect::Google).unwrap().statements[0].takes_limit;
        for sql in ["SELECT * FROM t", "WITH a AS (SELECT 1) SELECT * FROM a ORDER BY 1", "SELECT (SELECT x FROM u LIMIT 1) FROM t", "SELECT 'LIMIT 3'"] {
            assert!(takes(sql), "{sql}");
        }
        for sql in [
            "SELECT * FROM t LIMIT 5",
            "SELECT * FROM t FOR UPDATE",
            "FROM t |> SELECT a",
            "SELECT * FROM t |> WHERE a",
            "(SELECT 1)x LIMIT 1",
        ] {
            assert!(!takes(sql), "{sql}");
        }
        let script = split("SELECT * FROM t -- all", Dialect::Google).unwrap();
        assert_eq!(script.statements[0].limited(11, 20), "SELECT * FROM t -- all\nLIMIT 11 OFFSET 20");
    }

    #[test]
    fn names_are_quoted_as_each_dialect_reads_them() {
        assert_eq!(Dialect::Google.qualified("app", "Order`s\\"), "`app`.`Order\\`s\\\\`");
        assert_eq!(Dialect::Google.qualified("", "T"), "`T`");
        assert_eq!(Dialect::Postgres.qualified("public", "a\"b"), "\"a\"\"b\"");
        assert_eq!(Dialect::of(None), Some(Dialect::Google));
        assert_eq!(Dialect::of(Some("POSTGRESQL")), Some(Dialect::Postgres));
        assert_eq!(Dialect::of(Some("SOMETHING_NEW")), None);
        let google = Dialect::Google.info();
        assert!(google.identifier_quote == "`" && google.string_backslash_escapes && !google.double_quote_identifiers);
        let postgres = Dialect::Postgres.info();
        assert!(postgres.identifier_quote == "\"" && !postgres.string_backslash_escapes && postgres.double_quote_identifiers);
    }

    #[test]
    fn a_where_that_is_always_true_asks_first() {
        let danger = |sql: &str, dialect| split(sql, dialect).unwrap().danger;
        for sql in [
            "DELETE FROM t WHERE true",
            "delete from t where TRUE",
            "DELETE FROM t WHERE 1=1",
            "DELETE FROM t WHERE ((1 = 1))",
            "DELETE FROM t WHERE 'x' = 'x'",
            "DELETE FROM t WHERE NOT FALSE",
            "DELETE FROM t WHERE a = 1 OR TRUE",
            "DELETE FROM t WHERE TRUE OR a = 2 AND b = 3",
            "DELETE FROM t WHERE TRUE AND 1 = 1",
            "DELETE FROM t WHERE (a = 1 OR true) AND true",
            "UPDATE t SET a = 1 WHERE TRUE",
            "UPDATE t SET a = 1 WHERE true -- every row",
            "UPDATE t SET a = 1 WHERE 1 = 1 THEN RETURN a",
            "SELECT 1; DELETE FROM t WHERE true",
        ] {
            assert!(danger(sql, Dialect::Google).is_some(), "{sql}");
            assert!(danger(sql, Dialect::Postgres).is_some() || sql.contains("THEN RETURN"), "{sql}");
        }
        assert!(danger("DELETE FROM t WHERE true RETURNING *", Dialect::Postgres).is_some());
        assert!(danger("DELETE FROM t WHERE \"x\" = \"x\"", Dialect::Google).is_some(), "a GoogleSQL string");
        for (sql, dialect) in [
            ("DELETE FROM t WHERE a = 1", Dialect::Google),
            ("DELETE FROM t WHERE TRUE AND a = 1", Dialect::Google),
            ("DELETE FROM t WHERE false OR a = 1", Dialect::Google),
            ("DELETE FROM t WHERE 1 = 2", Dialect::Google),
            ("DELETE FROM t WHERE a = a", Dialect::Google),
            ("DELETE FROM t WHERE `a` = `a`", Dialect::Google),
            ("DELETE FROM t WHERE \"a\" = \"a\"", Dialect::Postgres),
            ("DELETE FROM t WHERE '''a''' = '''b'''", Dialect::Google),
            ("DELETE FROM t WHERE x BETWEEN 1 AND 2", Dialect::Google),
            ("DELETE FROM t WHERE b = true", Dialect::Google),
            ("UPDATE t SET a = (SELECT b FROM u WHERE true) WHERE id = 1", Dialect::Google),
            ("SELECT * FROM t WHERE true", Dialect::Google),
            ("INSERT INTO t (a) SELECT a FROM u WHERE true", Dialect::Google),
        ] {
            assert_eq!(danger(sql, dialect), None, "{sql}");
        }
    }

    #[test]
    fn an_escaped_backtick_in_a_name_does_not_end_it() {
        for sql in ["SELECT 1 AS `a\\`;b`", "SELECT * FROM `t\\`; DROP TABLE u; `"] {
            let script = split(sql, Dialect::Google).unwrap();
            assert_eq!((script.statements.len(), script.danger), (1, None), "{sql}: {script:?}");
        }
    }

    #[test]
    fn a_dialect_the_server_names_by_a_number_is_not_taken_for_googlesql() {
        assert_eq!(Dialect::read(&serde_json::Value::Null), Some(Dialect::Google));
        assert_eq!(Dialect::read(&serde_json::json!("POSTGRESQL")), Some(Dialect::Postgres));
        assert_eq!(Dialect::read(&serde_json::json!(7)), None);
    }
}
