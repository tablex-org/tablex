//! Pure SQL text helpers: identifier quoting, what a text is (`analyze`), how it is split into
//! the statements sent one by one, the transaction a statement opens or ends, and server-side
//! paging. Nothing here touches the network.
//!
//! Oracle runs one statement per call and has no statement separator on the wire: a trailing `;`
//! is an error for SQL (ORA-00911) and part of the text for PL/SQL. So a text is split into
//! units the way SQL*Plus reads it: a line holding only `/` ends a unit, and a text without such a
//! line is split at `;` by the kit's classifier, except that an anonymous block (`BEGIN`,
//! `DECLARE`) or the creation of a stored unit (`CREATE [OR REPLACE] FUNCTION|PROCEDURE|PACKAGE|
//! TRIGGER|TYPE ...`) is one unit with its final `;` kept.
//!
//! The classifier is a lexer and does not know `q'[...]'` quoting: a `q'` string that holds a
//! single quote can end a statement early in the lexer's eyes (never later), which only makes
//! the text look riskier to the read-only and confirmation checks.

use engine_driver_kit::sql::{classify, token_iter, tokens, Classification, SqlLexOptions, SqlTokenKind};
use std::ops::Range;

pub(crate) const fn lex_options() -> SqlLexOptions {
    SqlLexOptions::oracle()
}

/// Appends `name` as a quoted identifier (`"` doubled).
pub(crate) fn push_ident(out: &mut String, name: &str) {
    out.push('"');
    for ch in name.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
}

/// `"schema"."object"`, leaving out the schema when it is absent.
pub(crate) fn push_qualified(out: &mut String, schema: Option<&str>, object: &str) {
    if let Some(schema) = schema.filter(|schema| !schema.is_empty()) {
        push_ident(out, schema);
        out.push('.');
    }
    push_ident(out, object);
}

/// One statement to send: its text (a range of the input, without the `;` or `/` that ended it
/// unless it is PL/SQL, whose final `;` belongs to it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unit {
    pub range: Range<usize>,
    pub plsql: bool,
}

/// What a text is, for every rule of the SQL contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Analysis {
    pub units: Vec<Unit>,
    /// Exactly one unit, and it is a pure read.
    pub pageable: bool,
    /// The first reason the user must confirm, if any.
    pub danger: Option<&'static str>,
    /// Why a read-only run refuses the text, if it does.
    pub read_only_refusal: Option<String>,
}

fn words<'a>(text: &'a str, lex: &'a SqlLexOptions) -> impl Iterator<Item = &'a str> {
    token_iter(text, lex)
        .take_while(|token| token.kind != SqlTokenKind::Semicolon)
        .filter(|token| token.kind == SqlTokenKind::Word)
        .map(move |token| &text[token.range])
}

/// The text is one PL/SQL unit: an anonymous block or the creation of a stored unit.
fn is_plsql(text: &str, lex: &SqlLexOptions) -> bool {
    let mut words = words(text, lex);
    match words.next().map(str::to_ascii_lowercase).as_deref() {
        Some("begin" | "declare") => true,
        Some("create") => {
            let mut next = words.map(str::to_ascii_lowercase);
            let kind = next.by_ref().find(|word| !matches!(word.as_str(), "or" | "replace" | "editionable" | "noneditionable" | "force"));
            matches!(
                kind.as_deref(),
                Some("function" | "procedure" | "package" | "trigger" | "type" | "library" | "java")
            )
        }
        _ => false,
    }
}

/// Splits `sql` at the lines that hold only `/`; each part with something in it is a chunk.
fn chunks(sql: &str, lex: &SqlLexOptions) -> Vec<Range<usize>> {
    if !sql.lines().any(|line| line.trim() == "/") {
        return std::iter::once(0..sql.len()).collect();
    }
    let scan = tokens(sql, lex);
    let mut parts = Vec::new();
    let mut from = 0;
    let mut offset = 0;
    for line in sql.split_inclusive('\n') {
        let end = offset + line.len();
        // A `/` inside a string or a comment is no token of its own.
        let terminator = line.trim() == "/"
            && scan
                .tokens
                .iter()
                .any(|token| token.range.start >= offset && token.range.end <= end && &sql[token.range.clone()] == "/");
        if terminator {
            parts.push(from..offset);
            from = end;
        }
        offset = end;
    }
    parts.push(from..sql.len());
    parts
        .into_iter()
        .filter(|range| token_iter(&sql[range.clone()], lex).next().is_some())
        .collect()
}

pub(crate) fn analyze(sql: &str, lex: &SqlLexOptions) -> Analysis {
    let mut analysis = Analysis {
        units: Vec::new(),
        pageable: false,
        danger: None,
        read_only_refusal: None,
    };
    let mut single_read = false;
    let mut statements = 0_usize;
    for chunk in chunks(sql, lex) {
        let text = &sql[chunk.clone()];
        if is_plsql(text, lex) {
            statements += 1;
            analysis.units.push(Unit {
                range: trim(sql, chunk),
                plsql: true,
            });
            analysis
                .read_only_refusal
                .get_or_insert_with(|| "a read-only execution takes reads; PL/SQL can write".to_owned());
            continue;
        }
        let kit: Classification = classify(text, lex);
        if analysis.danger.is_none() {
            analysis.danger = kit.danger.map(|danger| danger.reason);
        }
        if analysis.read_only_refusal.is_none() {
            analysis.read_only_refusal = kit.read_only_refusal().map(|refusal| refusal.to_string());
        }
        statements += kit.statements.len();
        single_read = kit.pageable;
        for statement in &kit.statements {
            let range = chunk.start + statement.range.start..chunk.start + statement.range.end;
            analysis.units.push(Unit {
                range: trim(sql, range),
                plsql: false,
            });
        }
    }
    analysis.pageable = statements == 1 && single_read && analysis.units.len() == 1;
    analysis
}

/// `range` without the white space around it (the closing `;` is dropped by [`unit_text`] for
/// SQL and kept for PL/SQL).
fn trim(sql: &str, range: Range<usize>) -> Range<usize> {
    let text = &sql[range.clone()];
    let start = range.start + (text.len() - text.trim_start().len());
    let end = range.end - (text.len() - text.trim_end().len());
    start..end.max(start)
}

/// The text to send for `unit`: SQL loses its closing `;`, PL/SQL keeps it.
pub(crate) fn unit_text<'a>(sql: &'a str, unit: &Unit) -> &'a str {
    let text = &sql[unit.range.clone()];
    if unit.plsql {
        text
    } else {
        text.trim_end_matches(|ch: char| ch == ';' || ch.is_whitespace())
    }
}

/// What a statement does to the session's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxEffect {
    None,
    /// `SET TRANSACTION`, `SAVEPOINT`: the user manages the transaction from here.
    Opens,
    /// `COMMIT`, `ROLLBACK` and the DDL that commits implicitly.
    Ends,
}

pub(crate) fn tx_effect(text: &str, lex: &SqlLexOptions) -> TxEffect {
    let mut words = words(text, lex).map(str::to_ascii_lowercase);
    match words.next().as_deref() {
        Some("set") if words.next().as_deref() == Some("transaction") => TxEffect::Opens,
        Some("savepoint") => TxEffect::Opens,
        Some("commit") => TxEffect::Ends,
        Some("rollback") => {
            if words.any(|word| word == "to") {
                TxEffect::None
            } else {
                TxEffect::Ends
            }
        }
        // `ALTER SESSION` / `ALTER SYSTEM` do not commit; every other ALTER is DDL.
        Some("alter") if matches!(words.next().as_deref(), Some("session" | "system")) => TxEffect::None,
        Some(
            "create" | "drop" | "alter" | "truncate" | "grant" | "revoke" | "comment" | "rename" | "audit"
            | "noaudit" | "analyze" | "flashback" | "purge",
        ) => TxEffect::Ends,
        _ => TxEffect::None,
    }
}

fn lower<'a>(word: &str, buffer: &'a mut [u8; 16]) -> &'a str {
    let bytes = word.as_bytes();
    if bytes.len() > buffer.len() {
        return "";
    }
    for (slot, byte) in buffer.iter_mut().zip(bytes) {
        *slot = byte.to_ascii_lowercase();
    }
    std::str::from_utf8(&buffer[..bytes.len()]).unwrap_or("")
}

/// `statement` (one pure read) with `OFFSET n ROWS FETCH NEXT limit+1 ROWS ONLY` appended, so
/// the server skips the rows of earlier pages and the caller can tell by the extra row whether
/// the result continues. `None` when the statement cannot take it, which is when it has no
/// top-level `ORDER BY` (the page would not be stable), or its own `OFFSET`/`FETCH` or a `FOR`
/// clause (`FOR UPDATE`): the caller then pages client-side.
pub(crate) fn with_offset_fetch(statement: &str, lex: &SqlLexOptions, offset: u64, limit: u64) -> Option<String> {
    let mut depth = 0_i32;
    let mut first = true;
    let mut order_by = false;
    let mut previous_was_order = false;
    let mut buffer = [0u8; 16];
    for token in token_iter(statement, lex) {
        let was_order = std::mem::take(&mut previous_was_order);
        match token.kind {
            SqlTokenKind::Open => depth += 1,
            SqlTokenKind::Close => depth -= 1,
            SqlTokenKind::Word => {
                let word = lower(&statement[token.range], &mut buffer);
                if first && !matches!(word, "select" | "with") {
                    return None;
                }
                if depth == 0 {
                    match word {
                        "order" => previous_was_order = true,
                        "by" if was_order => order_by = true,
                        "offset" | "fetch" | "for" | "limit" | "into" => return None,
                        _ => {}
                    }
                }
            }
            SqlTokenKind::Semicolon => return None,
            _ => {}
        }
        first = false;
    }
    if !order_by {
        return None;
    }
    // A newline first: the statement may end in a `-- comment`.
    Some(format!(
        "{statement}\nOFFSET {offset} ROWS FETCH NEXT {} ROWS ONLY",
        limit.saturating_add(1)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEX: SqlLexOptions = lex_options();

    fn texts(sql: &str) -> Vec<(String, bool)> {
        analyze(sql, &LEX)
            .units
            .iter()
            .map(|unit| (unit_text(sql, unit).to_owned(), unit.plsql))
            .collect()
    }

    #[test]
    fn identifiers_double_their_quote() {
        let mut out = String::new();
        push_qualified(&mut out, Some("S\"x"), "t");
        assert_eq!(out, "\"S\"\"x\".\"t\"");
    }

    #[test]
    fn a_script_is_split_at_semicolons_without_them() {
        assert_eq!(
            texts("SELECT 1 FROM dual; DELETE FROM t WHERE id = 1;"),
            [("SELECT 1 FROM dual".to_owned(), false), ("DELETE FROM t WHERE id = 1".to_owned(), false)]
        );
        assert_eq!(texts("SELECT 'a;b' FROM dual"), [("SELECT 'a;b' FROM dual".to_owned(), false)]);
    }

    #[test]
    fn plsql_is_one_unit_that_keeps_its_semicolon() {
        let block = "BEGIN\n  NULL;\n  COMMIT;\nEND;";
        assert_eq!(texts(block), [(block.to_owned(), true)]);
        let function = "CREATE OR REPLACE FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END;";
        assert_eq!(texts(function), [(function.to_owned(), true)]);
        assert_eq!(
            texts("CREATE TABLE t (a NUMBER);"),
            [("CREATE TABLE t (a NUMBER)".to_owned(), false)]
        );
        assert!(!analyze(block, &LEX).pageable);
        assert!(analyze(block, &LEX).read_only_refusal.is_some());
    }

    #[test]
    fn a_slash_line_ends_a_unit() {
        let text = "BEGIN NULL; END;\n/\nSELECT 1 FROM dual\n/\n";
        assert_eq!(
            texts(text),
            [("BEGIN NULL; END;".to_owned(), true), ("SELECT 1 FROM dual".to_owned(), false)]
        );
        // Only a lone `/` outside a string or comment ends a unit.
        assert_eq!(texts("SELECT 'a\n/\nb' FROM dual").len(), 1);
    }

    #[test]
    fn only_a_single_read_is_pageable_and_danger_needs_confirmation() {
        assert!(analyze("SELECT * FROM t", &LEX).pageable);
        assert!(analyze("WITH x AS (SELECT 1 n FROM dual) SELECT n FROM x;", &LEX).pageable);
        assert!(!analyze("SELECT 1 FROM dual; SELECT 2 FROM dual", &LEX).pageable);
        assert!(!analyze("DELETE FROM t WHERE id = 1", &LEX).pageable);
        assert!(analyze("DELETE FROM t", &LEX).danger.is_some());
        assert!(analyze("DROP TABLE t", &LEX).danger.is_some());
        assert!(analyze("DELETE FROM t WHERE id = 1", &LEX).danger.is_none());
        assert!(analyze("SELECT * FROM t", &LEX).read_only_refusal.is_none());
        assert!(analyze("UPDATE t SET a = 1 WHERE b = 2", &LEX).read_only_refusal.is_some());
        assert!(analyze("COMMIT", &LEX).read_only_refusal.is_some());
    }

    #[test]
    fn transaction_effects() {
        let effect = |text: &str| tx_effect(text, &LEX);
        assert_eq!(effect("SET TRANSACTION READ WRITE"), TxEffect::Opens);
        assert_eq!(effect("savepoint a"), TxEffect::Opens);
        assert_eq!(effect("COMMIT"), TxEffect::Ends);
        assert_eq!(effect("ROLLBACK"), TxEffect::Ends);
        assert_eq!(effect("ROLLBACK TO SAVEPOINT a"), TxEffect::None);
        assert_eq!(effect("CREATE TABLE t (a NUMBER)"), TxEffect::Ends);
        assert_eq!(effect("INSERT INTO t VALUES (1)"), TxEffect::None);
        assert_eq!(effect("SET ROLE ALL"), TxEffect::None);
        assert_eq!(effect("ALTER TABLE t ADD (b NUMBER)"), TxEffect::Ends);
        assert_eq!(effect("ALTER SESSION SET NLS_DATE_FORMAT = 'YYYY'"), TxEffect::None);
        assert_eq!(effect("  /* c */ alter\n-- x\n SYSTEM FLUSH SHARED_POOL"), TxEffect::None);
    }

    #[test]
    fn offset_fetch_is_appended_after_a_top_level_order_by_only() {
        let paged = |sql: &str| with_offset_fetch(sql, &LEX, 10, 5);
        assert_eq!(
            paged("SELECT * FROM t ORDER BY id").as_deref(),
            Some("SELECT * FROM t ORDER BY id\nOFFSET 10 ROWS FETCH NEXT 6 ROWS ONLY")
        );
        assert!(paged("SELECT * FROM t").is_none());
        assert!(paged("SELECT * FROM (SELECT * FROM t ORDER BY id)").is_none());
        assert!(paged("SELECT * FROM t ORDER BY id FETCH FIRST 3 ROWS ONLY").is_none());
        assert!(paged("SELECT * FROM t ORDER BY id FOR UPDATE").is_none());
        assert!(paged("DELETE FROM t").is_none());
    }
}
