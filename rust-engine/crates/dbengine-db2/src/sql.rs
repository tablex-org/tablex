//! Pure SQL text helpers: identifier quoting, what a text is (`analyze`), how it is split into the
//! statements sent one by one, the transaction a statement opens or ends, and server-side paging.
//! Nothing here touches the network.
//!
//! Db2 runs one statement per call, and a trailing `;` is not part of an SQL statement. A text is
//! split at `;` outside strings, comments, quoted names and compound blocks: a `BEGIN ... END`
//! block (an anonymous block, or the body of `CREATE PROCEDURE|FUNCTION|TRIGGER`) is one unit
//! with its inner `;` kept, found by counting `BEGIN` and `CASE` against `END` (`END IF`,
//! `END LOOP`, `END WHILE`, `END FOR` and `END REPEAT` close statements that are not counted).
//! A line holding only `@` ends a unit whatever the depth, for the scripts written for a client
//! that uses `@` as its terminator. `--#SET TERMINATOR` is not read.

use engine_driver_kit::sql::{classify, token_iter, tokens, SqlLexOptions, SqlTokenKind};
use std::ops::Range;

pub(crate) const fn lex_options() -> SqlLexOptions {
    SqlLexOptions::db2()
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

/// One statement to send: its text, a range of the input without the `;` that ended it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unit {
    pub range: Range<usize>,
    /// A `BEGIN ... END` block.
    pub compound: bool,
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

/// The lower-case words of `text` up to its first `;`.
fn words<'a>(text: &'a str, lex: &'a SqlLexOptions) -> impl Iterator<Item = String> + 'a {
    token_iter(text, lex)
        .take_while(|token| token.kind != SqlTokenKind::Semicolon)
        .filter(|token| token.kind == SqlTokenKind::Word)
        .map(move |token| text[token.range].to_ascii_lowercase())
}

/// Splits `sql` into the statements to send.
pub(crate) fn units(sql: &str, lex: &SqlLexOptions) -> Vec<Unit> {
    let scan = tokens(sql, lex);
    let mut found = Vec::new();
    let mut buffer = [0u8; 16];
    let mut first: Option<usize> = None;
    let mut last_end = 0;
    let mut depth = 0_usize;
    let mut compound = false;
    let mut previous_end = false;
    let finish = |found: &mut Vec<Unit>, first: &mut Option<usize>, last_end: usize, compound: &mut bool| {
        if let Some(from) = first.take() {
            found.push(Unit {
                range: from..last_end,
                compound: std::mem::take(compound),
            });
        }
    };
    for (index, token) in scan.tokens.iter().enumerate() {
        let next_word = |buffer: &mut [u8; 16]| {
            scan.tokens
                .get(index + 1)
                .filter(|next| next.kind == SqlTokenKind::Word)
                .map(|next| lower(&sql[next.range.clone()], buffer).to_owned())
        };
        match token.kind {
            SqlTokenKind::Semicolon if depth == 0 => {
                finish(&mut found, &mut first, last_end, &mut compound);
                continue;
            }
            SqlTokenKind::Other if &sql[token.range.clone()] == "@" && lone_on_line(sql, &token.range) => {
                finish(&mut found, &mut first, last_end, &mut compound);
                depth = 0;
                continue;
            }
            SqlTokenKind::Word => {
                let word = lower(&sql[token.range.clone()], &mut buffer).to_owned();
                match word.as_str() {
                    "begin" if !matches!(next_word(&mut buffer).as_deref(), Some("transaction" | "work")) => {
                        depth += 1;
                        compound = true;
                    }
                    "case" if !previous_end => depth += 1,
                    "end" if !matches!(
                        next_word(&mut buffer).as_deref(),
                        Some("if" | "loop" | "while" | "for" | "repeat")
                    ) =>
                    {
                        depth = depth.saturating_sub(1);
                    }
                    _ => {}
                }
                previous_end = word == "end";
            }
            _ => previous_end = false,
        }
        first.get_or_insert(token.range.start);
        last_end = token.range.end;
    }
    finish(&mut found, &mut first, last_end, &mut compound);
    found
}

/// The token is the only thing on its line.
fn lone_on_line(sql: &str, range: &Range<usize>) -> bool {
    let from = sql[..range.start].rfind('\n').map_or(0, |at| at + 1);
    let to = sql[range.end..].find('\n').map_or(sql.len(), |at| range.end + at);
    sql[from..to].trim().len() == 1
}

/// The data-changing statement a `SELECT` runs through `FINAL TABLE`, `NEW TABLE` or `OLD TABLE`
/// (`SELECT id FROM FINAL TABLE (INSERT INTO t ...)`): its verb, in lower case.
fn writes_inside(text: &str, lex: &SqlLexOptions) -> Option<String> {
    let scan = tokens(text, lex);
    let word = |index: usize| {
        scan.tokens
            .get(index)
            .filter(|token| token.kind == SqlTokenKind::Word)
            .map(|token| text[token.range.clone()].to_ascii_lowercase())
    };
    (0..scan.tokens.len()).find_map(|index| {
        let is_table_function = matches!(word(index).as_deref(), Some("final" | "new" | "old"))
            && word(index + 1).as_deref() == Some("table")
            && scan.tokens.get(index + 2).is_some_and(|token| token.kind == SqlTokenKind::Open);
        word(index + 3).filter(|verb| is_table_function && matches!(verb.as_str(), "insert" | "update" | "delete" | "merge"))
    })
}

pub(crate) fn analyze(sql: &str, lex: &SqlLexOptions) -> Analysis {
    let mut analysis = Analysis {
        units: units(sql, lex),
        pageable: false,
        danger: None,
        read_only_refusal: None,
    };
    let mut single_read = false;
    for unit in &analysis.units {
        if unit.compound {
            analysis
                .read_only_refusal
                .get_or_insert_with(|| "a read-only execution takes reads; a compound block can write".to_owned());
            single_read = false;
            continue;
        }
        let kit = classify(&sql[unit.range.clone()], lex);
        if analysis.danger.is_none() {
            analysis.danger = kit.danger.map(|danger| danger.reason);
        }
        if analysis.read_only_refusal.is_none() {
            analysis.read_only_refusal = kit.read_only_refusal().map(|refusal| refusal.to_string());
        }
        single_read = kit.pageable;
        // A read that changes data on the way is neither pageable (a page request would run it
        // again) nor allowed read-only; only an INSERT is not worth a confirmation.
        if let Some(verb) = writes_inside(&sql[unit.range.clone()], lex) {
            single_read = false;
            analysis.read_only_refusal.get_or_insert_with(|| {
                "a read-only execution takes reads; this statement changes data inside a SELECT".to_owned()
            });
            if verb != "insert" {
                analysis.danger.get_or_insert("a SELECT that updates, deletes or merges rows");
            }
        }
    }
    analysis.pageable = analysis.units.len() == 1 && single_read;
    analysis
}

/// What a statement does to the session's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxEffect {
    None,
    /// `BEGIN TRANSACTION`, `START TRANSACTION`: Db2 has no such statement (a unit of work starts
    /// with the first statement), so nothing is sent; the user manages the transaction from here.
    Begin,
    /// `SAVEPOINT`: the user manages the transaction from here.
    Opens,
    /// `COMMIT`: Db2 refuses it as a dynamic statement; the client has a command for it.
    Commit,
    /// `ROLLBACK` (not `ROLLBACK TO SAVEPOINT`), the same way.
    Rollback,
}

pub(crate) fn tx_effect(text: &str, lex: &SqlLexOptions) -> TxEffect {
    let mut words = words(text, lex);
    match words.next().as_deref() {
        Some("begin" | "start") if matches!(words.next().as_deref(), Some("transaction" | "work")) => TxEffect::Begin,
        Some("savepoint") => TxEffect::Opens,
        Some("commit") => TxEffect::Commit,
        Some("rollback") => {
            if words.any(|word| word == "to") {
                TxEffect::None
            } else {
                TxEffect::Rollback
            }
        }
        _ => TxEffect::None,
    }
}

/// `statement` (one pure read) with `OFFSET n ROWS FETCH FIRST limit+1 ROWS ONLY` appended, so the
/// server skips the rows of earlier pages and the caller can tell by the extra row whether the
/// result continues. `None` when the statement cannot take it, which is when it has no top-level
/// `ORDER BY` (the page would not be stable), or its own `OFFSET`/`FETCH`/`LIMIT`, a `FOR` clause
/// (`FOR UPDATE`, `FOR READ ONLY`) or an isolation clause (`WITH UR`): the caller then pages
/// client-side.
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
                        "offset" | "fetch" | "for" | "limit" | "into" | "optimize" => return None,
                        "with" if !first => return None,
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
        "{statement}\nOFFSET {offset} ROWS FETCH FIRST {} ROWS ONLY",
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
            .map(|unit| (sql[unit.range.clone()].to_owned(), unit.compound))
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
            texts("SELECT 1 FROM sysibm.sysdummy1; DELETE FROM t WHERE id = 1;"),
            [("SELECT 1 FROM sysibm.sysdummy1".to_owned(), false), ("DELETE FROM t WHERE id = 1".to_owned(), false)]
        );
        assert_eq!(texts("SELECT 'a;b' FROM t"), [("SELECT 'a;b' FROM t".to_owned(), false)]);
        assert_eq!(texts("-- only a comment;\n ;; "), []);
    }

    #[test]
    fn a_compound_block_is_one_unit_that_keeps_its_inner_semicolons() {
        let block = "BEGIN\n  INSERT INTO t VALUES (1);\n  IF 1 = 1 THEN SET x = 1; END IF;\n  FOR r AS SELECT a FROM t DO SET y = r.a; END FOR;\nEND";
        assert_eq!(texts(&format!("{block}; SELECT 1 FROM t")), [(block.to_owned(), true), ("SELECT 1 FROM t".to_owned(), false)]);
        let procedure = "CREATE OR REPLACE PROCEDURE p () LANGUAGE SQL BEGIN DECLARE x INT; SET x = CASE WHEN 1 = 1 THEN 1 ELSE 2 END; CASE x WHEN 1 THEN SET x = 2; END CASE; END";
        assert_eq!(texts(&format!("{procedure};")), [(procedure.to_owned(), true)]);
        let trigger = "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW BEGIN ATOMIC INSERT INTO l VALUES (1); END";
        assert_eq!(texts(trigger), [(trigger.to_owned(), true)]);
        assert!(!analyze(block, &LEX).pageable);
        assert!(analyze(block, &LEX).read_only_refusal.is_some());
        // A CASE expression inside a plain statement balances itself.
        assert_eq!(texts("SELECT CASE WHEN a = 1 THEN 2 END FROM t; SELECT 2 FROM t").len(), 2);
        // `BEGIN TRANSACTION` is no block.
        assert_eq!(texts("BEGIN TRANSACTION; INSERT INTO t VALUES (1)").len(), 2);
    }

    #[test]
    fn an_at_line_ends_a_unit() {
        let text = "BEGIN SELECT 1 FROM t; END\n@\nSELECT 1 FROM t\n@\n";
        assert_eq!(texts(text), [("BEGIN SELECT 1 FROM t; END".to_owned(), true), ("SELECT 1 FROM t".to_owned(), false)]);
        // An `@` that is not alone on its line is an operator or part of a name.
        assert_eq!(texts("SELECT 'a\n@\nb' FROM t").len(), 1);
    }

    #[test]
    fn only_a_single_read_is_pageable_and_danger_needs_confirmation() {
        assert!(analyze("SELECT * FROM t", &LEX).pageable);
        assert!(analyze("WITH x AS (SELECT 1 n FROM sysibm.sysdummy1) SELECT n FROM x;", &LEX).pageable);
        assert!(analyze("VALUES 1", &LEX).pageable);
        assert!(!analyze("SELECT 1 FROM t; SELECT 2 FROM t", &LEX).pageable);
        assert!(!analyze("DELETE FROM t WHERE id = 1", &LEX).pageable);
        assert!(analyze("DELETE FROM t", &LEX).danger.is_some());
        assert!(analyze("DROP TABLE t", &LEX).danger.is_some());
        assert!(analyze("DELETE FROM t WHERE id = 1", &LEX).danger.is_none());
        assert!(analyze("SELECT * FROM t", &LEX).read_only_refusal.is_none());
        assert!(analyze("UPDATE t SET a = 1 WHERE b = 2", &LEX).read_only_refusal.is_some());
        assert!(analyze("COMMIT", &LEX).read_only_refusal.is_some());
    }

    #[test]
    fn a_select_that_changes_data_is_no_read() {
        let insert = "SELECT id FROM FINAL TABLE (INSERT INTO t (id) VALUES (1))";
        let analysis = analyze(insert, &LEX);
        assert!(!analysis.pageable && analysis.read_only_refusal.is_some() && analysis.danger.is_none());
        let delete = "select * from old table (delete from t)";
        assert!(analyze(delete, &LEX).danger.is_some());
        // The words alone, or `FINAL TABLE` of a plain table name, are reads.
        assert!(analyze("SELECT 'final table (insert' FROM t", &LEX).pageable);
        assert!(analyze("SELECT final FROM t WHERE x IN (SELECT 1 FROM t)", &LEX).pageable);
    }

    #[test]
    fn transaction_effects() {
        let effect = |text: &str| tx_effect(text, &LEX);
        assert_eq!(effect("BEGIN TRANSACTION"), TxEffect::Begin);
        assert_eq!(effect("start transaction"), TxEffect::Begin);
        assert_eq!(effect("begin work"), TxEffect::Begin);
        assert_eq!(effect("BEGIN INSERT INTO t VALUES (1); END"), TxEffect::None);
        assert_eq!(effect("savepoint a on rollback retain cursors"), TxEffect::Opens);
        assert_eq!(effect("COMMIT"), TxEffect::Commit);
        assert_eq!(effect("ROLLBACK"), TxEffect::Rollback);
        assert_eq!(effect("ROLLBACK TO SAVEPOINT a"), TxEffect::None);
        assert_eq!(effect("CREATE TABLE t (a INT)"), TxEffect::None);
        assert_eq!(effect("SET CURRENT SCHEMA = x"), TxEffect::None);
        assert_eq!(effect("  /* c */ commit work"), TxEffect::Commit);
    }

    #[test]
    fn offset_fetch_is_appended_after_a_top_level_order_by_only() {
        let paged = |sql: &str| with_offset_fetch(sql, &LEX, 10, 5);
        assert_eq!(
            paged("SELECT * FROM t ORDER BY id").as_deref(),
            Some("SELECT * FROM t ORDER BY id\nOFFSET 10 ROWS FETCH FIRST 6 ROWS ONLY")
        );
        assert!(paged("WITH x AS (SELECT 1 a FROM t) SELECT a FROM x ORDER BY a").is_some());
        assert!(paged("SELECT * FROM t").is_none());
        assert!(paged("SELECT * FROM (SELECT * FROM t ORDER BY id)").is_none());
        assert!(paged("SELECT * FROM t ORDER BY id FETCH FIRST 3 ROWS ONLY").is_none());
        assert!(paged("SELECT * FROM t ORDER BY id FOR READ ONLY").is_none());
        assert!(paged("SELECT * FROM t ORDER BY id WITH UR").is_none());
        assert!(paged("DELETE FROM t").is_none());
    }
}
