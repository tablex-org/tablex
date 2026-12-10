//! Pure SQL text helpers: identifier quoting, what a text is (`analyze`), how it is split into the
//! statements sent one by one, the transaction a statement opens or ends, and server-side paging.
//! Nothing here touches the network.
//!
//! Firebird runs one statement per call, and a trailing `;` is not part of an SQL statement. A text
//! is split the way a Firebird script is read:
//!
//! * `;` ends a statement outside strings, comments and quoted names;
//! * `SET TERM <new> <old>` (an isql command, not SQL: it is not sent) changes the terminator, as in
//!   `SET TERM ^ ; ... ^ SET TERM ; ^`; with another terminator only that ends a statement, whatever
//!   the statement holds;
//! * a PSQL statement (`EXECUTE BLOCK`, `CREATE|ALTER|RECREATE|CREATE OR ALTER` `PROCEDURE|FUNCTION|
//!   TRIGGER|PACKAGE [BODY]`) is one unit with its inner `;` kept even without `SET TERM`, which isql
//!   would need: after its `AS`, `;` (the `DECLARE` section, the statements) does not end it until the
//!   `END` that closes its `BEGIN`; `BEGIN` and `CASE` count against `END`. A routine with no `AS`
//!   (an external one) ends at its `;`.

use engine_driver_kit::sql::{classify, token_iter, tokens, SqlLexOptions, SqlTokenKind};
use rsfbclient_core::{TrDataAccessMode, TrIsolationLevel, TrLockResolution, TrRecordVersion, TransactionConfiguration};
use std::ops::Range;

pub(crate) const fn lex_options() -> SqlLexOptions {
    SqlLexOptions::firebird()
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

/// `"name"` as a string.
pub(crate) fn quoted(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    push_ident(&mut out, name);
    out
}

/// One statement to send: its text, a range of the input without the terminator that ended it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unit {
    pub range: Range<usize>,
    /// A PSQL block: it has a `BEGIN ... END`.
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

fn word_text<'a>(sql: &'a str, tokens: &[engine_driver_kit::sql::SqlToken], index: usize) -> Option<&'a str> {
    tokens
        .get(index)
        .filter(|token| token.kind == SqlTokenKind::Word)
        .map(|token| &sql[token.range.clone()])
}

fn is(word: Option<&str>, expected: &str) -> bool {
    word.is_some_and(|word| word.eq_ignore_ascii_case(expected))
}

/// The statement that starts at token `index` is a PSQL one.
fn starts_psql(sql: &str, tokens: &[engine_driver_kit::sql::SqlToken], index: usize) -> bool {
    let word = |offset: usize| word_text(sql, tokens, index + offset);
    if is(word(0), "execute") {
        return is(word(1), "block");
    }
    let mut at = 0;
    if is(word(0), "create") && is(word(1), "or") && is(word(2), "alter") {
        at = 3;
    } else if is(word(0), "create") || is(word(0), "alter") || is(word(0), "recreate") {
        at = 1;
    }
    at > 0 && ["procedure", "function", "trigger", "package"].iter().any(|kind| is(word(at), kind))
}

/// Does the terminator `term` start at the token `start` of the text?
fn terminator_at(sql: &str, start: usize, term: &str) -> bool {
    sql[start..].starts_with(term)
}

/// Splits `sql` into the statements to send.
pub(crate) fn units(sql: &str, lex: &SqlLexOptions) -> Vec<Unit> {
    let scan = tokens(sql, lex);
    let toks = &scan.tokens;
    let mut found = Vec::new();
    let mut terminator = String::from(";");
    let mut first: Option<usize> = None;
    let mut last_end = 0;
    let (mut depth, mut parens) = (0_usize, 0_i32);
    let (mut psql, mut seen_as, mut seen_begin) = (false, false, false);
    let mut index = 0;
    // A token that starts before this byte belongs to a terminator already taken.
    let mut skip_until = 0;
    let finish = |found: &mut Vec<Unit>, first: &mut Option<usize>, last_end: usize, compound: bool| {
        if let Some(from) = first.take() {
            found.push(Unit { range: from..last_end, compound });
        }
    };
    while index < toks.len() {
        let token = &toks[index];
        index += 1;
        if token.range.start < skip_until {
            continue;
        }
        let word = (token.kind == SqlTokenKind::Word).then(|| sql[token.range.clone()].to_ascii_lowercase());
        // `SET TERM <new> <old>`: a command of the script, not a statement.
        if first.is_none() && word.as_deref() == Some("set") && is(word_text(sql, toks, index), "term") {
            let after = toks[index].range.end;
            let rest = sql[after..].trim_start();
            let new: String = rest.chars().take_while(|ch| !ch.is_whitespace()).collect();
            if !new.is_empty() {
                let new_end = after + (sql[after..].len() - rest.len()) + new.len();
                let old = std::mem::replace(&mut terminator, new);
                // The old terminator ends the command (and with it a `;` glued to the new one).
                let mut at = index;
                while at < toks.len() && !(toks[at].range.start >= new_end && terminator_at(sql, toks[at].range.start, &old)) {
                    at += 1;
                }
                skip_until = toks.get(at).map_or(sql.len(), |token| token.range.start + old.len());
                index = at.min(toks.len());
                continue;
            }
        }
        let ends = if terminator == ";" {
            token.kind == SqlTokenKind::Semicolon && parens == 0 && !(psql && seen_as && !(seen_begin && depth == 0))
        } else {
            terminator_at(sql, token.range.start, &terminator)
        };
        if ends {
            skip_until = token.range.start + terminator.len();
            finish(&mut found, &mut first, last_end, seen_begin);
            (depth, parens, psql, seen_as, seen_begin) = (0, 0, false, false, false);
            continue;
        }
        if first.is_none() {
            // The unit starts here (this token is its first word).
            psql = terminator == ";" && starts_psql(sql, toks, index - 1);
        }
        if psql {
            match token.kind {
                SqlTokenKind::Open => parens += 1,
                SqlTokenKind::Close => parens -= 1,
                _ => {}
            }
            match word.as_deref() {
                Some("as") if parens == 0 && depth == 0 => seen_as = true,
                Some("begin") if seen_as => {
                    depth += 1;
                    seen_begin = true;
                }
                Some("case") if seen_begin => depth += 1,
                Some("end") if seen_begin => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        first.get_or_insert(token.range.start);
        last_end = token.range.end;
    }
    finish(&mut found, &mut first, last_end, seen_begin);
    found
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
                .get_or_insert_with(|| "a read-only execution takes reads; a PSQL block can write".to_owned());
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
    }
    analysis.pageable = analysis.units.len() == 1 && single_read;
    analysis
}

/// What a statement does to the session's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxEffect {
    None,
    /// `SET TRANSACTION ...`, `START TRANSACTION`, `BEGIN TRANSACTION`: the user manages the
    /// transaction from here. The first is an isql command and the other two are not Firebird SQL,
    /// so none is sent; the client opens the transaction with the options of the text.
    Begin,
    /// `SAVEPOINT`: the user manages the transaction from here.
    Opens,
    /// `COMMIT [WORK]`: not a statement of dynamic SQL; the client has a command for it.
    Commit,
    /// `COMMIT [WORK] RETAIN [SNAPSHOT]`: commits and keeps the transaction.
    CommitRetain,
    /// `ROLLBACK [WORK]` (not `ROLLBACK TO`), the same way.
    Rollback,
    /// `ROLLBACK [WORK] RETAIN [SNAPSHOT]`.
    RollbackRetain,
}

/// The lower-case words of `text` up to its first `;`.
fn words(text: &str, lex: &SqlLexOptions) -> Vec<String> {
    token_iter(text, lex)
        .take_while(|token| token.kind != SqlTokenKind::Semicolon)
        .filter(|token| token.kind == SqlTokenKind::Word)
        .map(|token| text[token.range].to_ascii_lowercase())
        .collect()
}

pub(crate) fn tx_effect(text: &str, lex: &SqlLexOptions) -> TxEffect {
    let words = words(text, lex);
    let word = |index: usize| words.get(index).map(String::as_str);
    let retain = words.iter().any(|word| word == "retain");
    match word(0) {
        Some("set") if word(1) == Some("transaction") => TxEffect::Begin,
        Some("begin" | "start") if matches!(word(1), Some("transaction" | "work")) => TxEffect::Begin,
        Some("savepoint") => TxEffect::Opens,
        Some("commit") if retain => TxEffect::CommitRetain,
        Some("commit") => TxEffect::Commit,
        Some("rollback") if word(1) == Some("to") || word(2) == Some("to") => TxEffect::None,
        Some("rollback") if retain => TxEffect::RollbackRetain,
        Some("rollback") => TxEffect::Rollback,
        _ => TxEffect::None,
    }
}

/// The options of `SET TRANSACTION` as the client opens a transaction with them: `READ ONLY|READ
/// WRITE`, `WAIT|NO WAIT [LOCK TIMEOUT n]`, `SNAPSHOT`, `SNAPSHOT TABLE STABILITY` and `READ
/// COMMITTED [[NO] RECORD_VERSION]` (with an optional `ISOLATION LEVEL`). What the client cannot
/// open (`NAME`, `RESERVING`, `NO AUTO UNDO`, ...) is an error that names it. The statement need not
/// be `SET TRANSACTION`: `START TRANSACTION` and `BEGIN TRANSACTION` open the default one.
pub(crate) fn transaction_options(text: &str, lex: &SqlLexOptions, default: TransactionConfiguration) -> Result<TransactionConfiguration, String> {
    let words = words(text, lex);
    let mut config = default;
    if words.first().map(String::as_str) != Some("set") {
        return Ok(config);
    }
    let mut at = 2;
    while at < words.len() {
        let word = words[at].as_str();
        let next = words.get(at + 1).map(String::as_str);
        match (word, next) {
            ("read", Some("only")) => (config.data_access, at) = (TrDataAccessMode::ReadOnly, at + 2),
            ("read", Some("write")) => (config.data_access, at) = (TrDataAccessMode::ReadWrite, at + 2),
            ("no", Some("wait")) => (config.lock_resolution, at) = (TrLockResolution::NoWait, at + 2),
            ("wait", _) => {
                config.lock_resolution = TrLockResolution::Wait(None);
                at += 1;
                if words.get(at).map(String::as_str) == Some("lock") && words.get(at + 1).map(String::as_str) == Some("timeout") {
                    // The number is not a word: the options after it are read from the text again.
                    let seconds = text
                        .to_ascii_lowercase()
                        .split("timeout")
                        .nth(1)
                        .and_then(|rest| rest.split_whitespace().next().map(|number| number.trim_end_matches(';').to_owned()))
                        .and_then(|number| number.parse::<u32>().ok())
                        .ok_or("`LOCK TIMEOUT` needs a number of seconds")?;
                    config.lock_resolution = TrLockResolution::Wait(Some(seconds));
                    at += 2;
                }
            }
            ("isolation", Some("level")) => at += 2,
            ("snapshot", Some("table")) => {
                config.isolation = TrIsolationLevel::Consistency;
                at += 3; // SNAPSHOT TABLE STABILITY
            }
            ("snapshot", _) => (config.isolation, at) = (TrIsolationLevel::Concurrency, at + 1),
            ("read", Some("committed")) => {
                let mut version = TrRecordVersion::RecordVersion;
                at += 2;
                loop {
                    match words.get(at).map(String::as_str) {
                        Some("no") if words.get(at + 1).map(String::as_str) == Some("record_version") => {
                            version = TrRecordVersion::NoRecordVersion;
                            at += 2;
                        }
                        Some("record_version") => at += 1,
                        _ => break,
                    }
                }
                config.isolation = TrIsolationLevel::ReadCommited(version);
            }
            (other, _) => {
                return Err(format!(
                    "`{}` is not an option of SET TRANSACTION this client opens (READ ONLY, READ WRITE, WAIT, NO WAIT, LOCK TIMEOUT, SNAPSHOT, SNAPSHOT TABLE STABILITY, READ COMMITTED)",
                    other.to_ascii_uppercase()
                ))
            }
        }
    }
    Ok(config)
}

/// `statement` (one pure read) with `OFFSET n ROWS FETCH FIRST limit+1 ROWS ONLY` appended, so the
/// server skips the rows of earlier pages and the caller can tell by the extra row whether the
/// result continues. `None` when the statement cannot take it, which is when it has no top-level
/// `ORDER BY` (the page would not be stable), or its own `FIRST`/`SKIP`/`ROWS`/`OFFSET`/`FETCH`, a
/// `FOR UPDATE` or `WITH LOCK` clause, or an `OPTIMIZE FOR` clause: the caller then pages client-side.
pub(crate) fn with_offset_fetch(statement: &str, lex: &SqlLexOptions, offset: u64, limit: u64) -> Option<String> {
    let mut depth = 0_i32;
    let mut first = true;
    let mut order_by = false;
    let mut previous_was_order = false;
    for token in token_iter(statement, lex) {
        let was_order = std::mem::take(&mut previous_was_order);
        match token.kind {
            SqlTokenKind::Open => depth += 1,
            SqlTokenKind::Close => depth -= 1,
            SqlTokenKind::Word => {
                let word = statement[token.range].to_ascii_lowercase();
                if first && !matches!(word.as_str(), "select" | "with") {
                    return None;
                }
                if depth == 0 {
                    match word.as_str() {
                        "order" => previous_was_order = true,
                        "by" if was_order => order_by = true,
                        "first" | "skip" | "rows" | "offset" | "fetch" | "for" | "into" | "optimize" => return None,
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

    fn plain(sql: &str) -> Vec<String> {
        texts(sql).into_iter().map(|(text, _)| text).collect()
    }

    #[test]
    fn identifiers_double_their_quote() {
        assert_eq!(quoted("S\"x"), "\"S\"\"x\"");
    }

    #[test]
    fn a_script_is_split_at_semicolons_without_them() {
        assert_eq!(
            texts("SELECT 1 FROM rdb$database; DELETE FROM t WHERE id = 1;"),
            [("SELECT 1 FROM rdb$database".to_owned(), false), ("DELETE FROM t WHERE id = 1".to_owned(), false)]
        );
        assert_eq!(plain("SELECT 'a;b', \"c;d\" FROM t"), ["SELECT 'a;b', \"c;d\" FROM t"]);
        assert_eq!(plain("SELECT 'it''s;' FROM t; SELECT 2 FROM t"), ["SELECT 'it''s;' FROM t", "SELECT 2 FROM t"]);
        assert_eq!(texts("-- only a comment;\n ;; "), []);
    }

    #[test]
    fn an_execute_block_is_one_unit_that_keeps_its_inner_semicolons() {
        let block = "EXECUTE BLOCK RETURNS (a INT) AS\n  DECLARE VARIABLE i INT = 0;\nBEGIN\n  WHILE (i < 3) DO BEGIN i = i + 1; a = CASE WHEN i = 2 THEN 20 ELSE i END; SUSPEND; END\nEND";
        assert_eq!(texts(&format!("{block}; SELECT 1 FROM rdb$database")), [(block.to_owned(), true), ("SELECT 1 FROM rdb$database".to_owned(), false)]);
        assert_eq!(texts(&format!("{block};")), [(block.to_owned(), true)]);
        assert_eq!(texts(block), [(block.to_owned(), true)]);
        // A block with a sub-routine in its DECLARE section.
        let nested = "execute block as declare function f returns int as begin return 1; end begin if (f() = 1) then insert into t values (1); end";
        assert_eq!(plain(nested), [nested]);
        assert!(!analyze(block, &LEX).pageable);
        assert!(analyze(block, &LEX).read_only_refusal.is_some());
    }

    #[test]
    fn a_routine_or_trigger_is_one_unit_and_an_external_one_ends_at_its_semicolon() {
        let procedure = "CREATE OR ALTER PROCEDURE p (a INT = 5) RETURNS (b INT) AS\nDECLARE VARIABLE x INT;\nBEGIN x = a; b = CAST(x AS INT); SUSPEND; END";
        assert_eq!(texts(&format!("{procedure};\nSELECT 1 FROM t")), [(procedure.to_owned(), true), ("SELECT 1 FROM t".to_owned(), false)]);
        let trigger = "create trigger g for t active before insert as begin new.id = coalesce(new.id, 1); end";
        assert_eq!(plain(&format!("{trigger}; {trigger}")), [trigger, trigger]);
        let package = "CREATE PACKAGE BODY pk AS BEGIN FUNCTION f RETURNS INT AS BEGIN RETURN 1; END PROCEDURE q AS BEGIN END END";
        assert_eq!(plain(package), [package]);
        let external = "CREATE PROCEDURE ext (a INT) EXTERNAL NAME 'x!y' ENGINE UDR; SELECT 1 FROM t";
        assert_eq!(plain(external), ["CREATE PROCEDURE ext (a INT) EXTERNAL NAME 'x!y' ENGINE UDR", "SELECT 1 FROM t"]);
        // A view is no PSQL: its CASE does not hold the next `;`.
        assert_eq!(plain("CREATE VIEW v AS SELECT CASE WHEN a = 1 THEN 2 END x FROM t; SELECT 2 FROM t").len(), 2);
    }

    #[test]
    fn set_term_changes_the_terminator_and_is_not_sent() {
        let script = "SET TERM ^ ;\nCREATE PROCEDURE p AS BEGIN EXIT; END^\nSELECT 'a;b' FROM t ^\nSET TERM ; ^\nSELECT 2 FROM t;";
        assert_eq!(
            plain(script),
            ["CREATE PROCEDURE p AS BEGIN EXIT; END", "SELECT 'a;b' FROM t", "SELECT 2 FROM t"]
        );
        // With another terminator a `;` ends nothing, even in a plain statement.
        assert_eq!(plain("SET TERM !! ;\nINSERT INTO t VALUES (1); INSERT INTO t VALUES (2)!!\nSET TERM ; !!\nSELECT 1 FROM t"), [
            "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
            "SELECT 1 FROM t"
        ]);
        // A lower-case command and a terminator of several characters, on the lines of a script.
        assert_eq!(plain("set term ^ ;\nselect 1 from t^\nset term ; ^\nselect 2 from t;"), ["select 1 from t", "select 2 from t"]);
        // `SET` of anything else is a statement.
        assert_eq!(plain("SET TRANSACTION READ ONLY; SET NAMES UTF8"), ["SET TRANSACTION READ ONLY", "SET NAMES UTF8"]);
        // `SET TERM` inside a unit is not a command.
        assert_eq!(plain("SELECT 1 FROM t WHERE 'x' = 'set term ^ ;'"), ["SELECT 1 FROM t WHERE 'x' = 'set term ^ ;'"]);
    }

    #[test]
    fn only_a_single_read_is_pageable_and_danger_needs_confirmation() {
        assert!(analyze("SELECT * FROM t", &LEX).pageable);
        assert!(analyze("WITH x AS (SELECT 1 n FROM rdb$database) SELECT n FROM x;", &LEX).pageable);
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
    fn transaction_effects() {
        let effect = |text: &str| tx_effect(text, &LEX);
        assert_eq!(effect("SET TRANSACTION READ ONLY"), TxEffect::Begin);
        assert_eq!(effect("start transaction"), TxEffect::Begin);
        assert_eq!(effect("begin work"), TxEffect::Begin);
        assert_eq!(effect("savepoint a"), TxEffect::Opens);
        assert_eq!(effect("COMMIT"), TxEffect::Commit);
        assert_eq!(effect("COMMIT WORK RETAIN SNAPSHOT"), TxEffect::CommitRetain);
        assert_eq!(effect("ROLLBACK"), TxEffect::Rollback);
        assert_eq!(effect("rollback retain"), TxEffect::RollbackRetain);
        assert_eq!(effect("ROLLBACK TO SAVEPOINT a"), TxEffect::None);
        assert_eq!(effect("ROLLBACK TO a"), TxEffect::None);
        assert_eq!(effect("RELEASE SAVEPOINT a"), TxEffect::None);
        assert_eq!(effect("CREATE TABLE t (a INT)"), TxEffect::None);
        assert_eq!(effect("SET NAMES UTF8"), TxEffect::None);
        assert_eq!(effect("  /* c */ commit work"), TxEffect::Commit);
    }

    #[test]
    fn set_transaction_options_open_the_matching_transaction() {
        let default = crate::conn::read_write();
        let options = |text: &str| transaction_options(text, &LEX, default);
        assert_eq!(options("START TRANSACTION").unwrap(), default);
        assert_eq!(options("SET TRANSACTION").unwrap(), default);
        let ro = options("SET TRANSACTION READ ONLY ISOLATION LEVEL SNAPSHOT NO WAIT").unwrap();
        assert_eq!(
            (ro.data_access, ro.isolation, ro.lock_resolution),
            (TrDataAccessMode::ReadOnly, TrIsolationLevel::Concurrency, TrLockResolution::NoWait)
        );
        let rc = options("set transaction read write read committed no record_version wait lock timeout 5").unwrap();
        assert_eq!(rc.isolation, TrIsolationLevel::ReadCommited(TrRecordVersion::NoRecordVersion));
        assert_eq!(rc.lock_resolution, TrLockResolution::Wait(Some(5)));
        assert_eq!(options("SET TRANSACTION SNAPSHOT TABLE STABILITY").unwrap().isolation, TrIsolationLevel::Consistency);
        assert_eq!(
            options("SET TRANSACTION READ COMMITTED").unwrap().isolation,
            TrIsolationLevel::ReadCommited(TrRecordVersion::RecordVersion)
        );
        assert!(options("SET TRANSACTION RESERVING t FOR SHARED READ").unwrap_err().contains("RESERVING"));
        assert!(options("SET TRANSACTION NAME tx1").unwrap_err().contains("NAME"));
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
        assert!(paged("SELECT * FROM t ORDER BY id ROWS 3").is_none());
        assert!(paged("SELECT FIRST 3 SKIP 1 * FROM t ORDER BY id").is_none());
        assert!(paged("SELECT * FROM t ORDER BY id FOR UPDATE").is_none());
        assert!(paged("SELECT * FROM t ORDER BY id WITH LOCK").is_none());
        assert!(paged("DELETE FROM t").is_none());
    }
}
