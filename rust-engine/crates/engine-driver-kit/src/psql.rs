//! Firebird scripts: where a statement ends. One reader of the PSQL blocks and the `SET TERM` line, for every
//! caller that cuts Firebird text (the driver, the app's script runner, the agent), so they cannot disagree.
//!
//! * [`PsqlReader`] follows one statement token by token and says whether a `;` is inside a PSQL block (`EXECUTE BLOCK`, or
//!   `CREATE | ALTER | RECREATE | CREATE OR ALTER` `PROCEDURE | FUNCTION | TRIGGER | PACKAGE [BODY]`): after its `AS`, `;` (the
//!   `DECLARE` section, the statements) does not end it until the `END` that closes its main `BEGIN`. `BEGIN` and `CASE` count
//!   against `END`; a sub-routine (`DECLARE PROCEDURE | FUNCTION ... AS ... BEGIN ... END`) is a block nested in the
//!   declarations, so the `DECLARE`s after it still belong to the block. A routine with no `AS` (an external one) ends at its `;`.
//! * [`new_terminator_len`] reads the argument of `SET TERM <new> <old>` (an `isql` command, not SQL), glued or spaced:
//!   `SET TERM ^ ;`, `SET TERM ^;`, `SET TERM ; ^`, `SET TERM ;^`.
//! * [`units`] splits a whole text into the statements to send, with both.

use crate::sql::{tokens, SqlLexOptions, SqlToken, SqlTokenKind};
use std::ops::Range;

/// The first words of a statement, as far as the decision needs them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Lead {
    #[default]
    Other,
    Execute,
    Create,
    Alter,
    Recreate,
    Or,
    Block,
    /// `PROCEDURE`, `FUNCTION`, `TRIGGER` or `PACKAGE`.
    Kind,
}

impl Lead {
    fn of(text: &[u8]) -> Self {
        let is = |word: &[u8]| text.eq_ignore_ascii_case(word);
        if is(b"execute") {
            Self::Execute
        } else if is(b"create") {
            Self::Create
        } else if is(b"alter") {
            Self::Alter
        } else if is(b"recreate") {
            Self::Recreate
        } else if is(b"or") {
            Self::Or
        } else if is(b"block") {
            Self::Block
        } else if is(b"procedure") || is(b"function") || is(b"trigger") || is(b"package") {
            Self::Kind
        } else {
            Self::Other
        }
    }
}

/// Where the statement being read stands in a Firebird PSQL block. Feed it every token of the statement, in order
/// ([`Self::push`]), and ask [`Self::inside`] at each `;`. A new statement is a new (default) reader.
#[derive(Debug, Clone, Default)]
pub struct PsqlReader {
    lead: [Lead; 4],
    seen: u8,
    /// The first words said what the statement is.
    decided: bool,
    /// It is a PSQL statement.
    active: bool,
    /// The `AS` of the statement was read: the body follows.
    seen_as: bool,
    /// The main `BEGIN` was read.
    seen_begin: bool,
    /// Open `BEGIN` and `CASE` words.
    depth: u32,
    parens: i32,
    /// The word before was `DECLARE`.
    after_declare: bool,
    /// The sub-routines being read, the innermost last: `None` until its `BEGIN`, then the depth that `BEGIN` opened from.
    subs: Vec<Option<u32>>,
}

impl PsqlReader {
    /// One more token of the statement. `text` is what the token's range is into.
    pub fn push(&mut self, text: &[u8], token: &SqlToken) {
        if !self.decided {
            self.decide(text, token);
        }
        if self.active {
            self.read(text, token);
        }
    }

    /// A `;` here does not end the statement: it is inside a PSQL block (or the parentheses of its parameters).
    pub fn inside(&self) -> bool {
        self.active && (self.parens != 0 || (self.seen_as && !(self.seen_begin && self.depth == 0 && self.subs.is_empty())))
    }

    /// The statement is a PSQL block whose body was read (it has a `BEGIN`).
    pub fn has_body(&self) -> bool {
        self.seen_begin
    }

    /// Decides from the words so far whether the statement is a PSQL block, as soon as they say (`EXECUTE BLOCK` after two,
    /// `CREATE OR ALTER PROCEDURE` after four).
    fn decide(&mut self, text: &[u8], token: &SqlToken) {
        let lead = if token.kind == SqlTokenKind::Word { Lead::of(&text[token.range.clone()]) } else { Lead::Other };
        let at = usize::from(self.seen);
        self.lead[at] = lead;
        self.seen += 1;
        let [first, second, third, fourth] = self.lead;
        let first_of_ddl = matches!(first, Lead::Create | Lead::Alter | Lead::Recreate);
        match self.seen {
            1 if !(first_of_ddl || first == Lead::Execute) => self.decided = true,
            2 if first == Lead::Execute => (self.decided, self.active) = (true, second == Lead::Block),
            2 if first_of_ddl && second != Lead::Or => (self.decided, self.active) = (true, second == Lead::Kind),
            // `CREATE OR ALTER ...`: the kind is the fourth word.
            4 => (self.decided, self.active) = (true, first == Lead::Create && second == Lead::Or && third == Lead::Alter && fourth == Lead::Kind),
            _ => {}
        }
        // Words that decide nothing yet (the `OR` of `CREATE OR`): wait.
        if self.seen >= 4 {
            self.decided = true;
        }
    }

    /// One more token of a PSQL block.
    fn read(&mut self, text: &[u8], token: &SqlToken) {
        let declared = std::mem::take(&mut self.after_declare);
        match token.kind {
            SqlTokenKind::Open => self.parens += 1,
            SqlTokenKind::Close => self.parens -= 1,
            SqlTokenKind::Word => {
                let word = &text[token.range.clone()];
                let is = |name: &[u8]| word.eq_ignore_ascii_case(name);
                if is(b"as") {
                    if self.parens == 0 && self.depth == 0 {
                        self.seen_as = true;
                    }
                } else if is(b"begin") {
                    if self.seen_as {
                        self.begin();
                    }
                } else if is(b"case") {
                    if self.in_body() {
                        self.depth += 1;
                    }
                } else if is(b"end") {
                    if self.in_body() {
                        self.end();
                    }
                } else if is(b"declare") {
                    self.after_declare = true;
                } else if (is(b"procedure") || is(b"function")) && declared && self.seen_as {
                    self.subs.push(None);
                }
            }
            _ => {}
        }
    }

    /// Inside the body of the block or of a sub-routine (not in the header or the declarations).
    fn in_body(&self) -> bool {
        self.seen_begin || self.subs.last().is_some_and(Option::is_some)
    }

    fn begin(&mut self) {
        match self.subs.last_mut() {
            // The body of the sub-routine being declared.
            Some(top @ None) => *top = Some(self.depth),
            // A block in a sub-routine's body.
            Some(Some(_)) => {}
            None => self.seen_begin = true,
        }
        self.depth += 1;
    }

    fn end(&mut self) {
        self.depth = self.depth.saturating_sub(1);
        if self.subs.last() == Some(&Some(self.depth)) {
            self.subs.pop();
        }
    }
}

/// The length of the new terminator in the first word `word` after `SET TERM`, when `current` is the terminator now: the word
/// ends with `current` when it is glued to it (`^;` with `;`, `;^` with `^`), and that suffix is the end of the command.
pub fn new_terminator_len(word: &[u8], current: &[u8]) -> usize {
    match word.strip_suffix(current) {
        Some(new) if !new.is_empty() => new.len(),
        _ => word.len(),
    }
}

/// One statement to send: its text, a range of the input without the terminator that ended it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub range: Range<usize>,
    /// A PSQL block with a `BEGIN ... END`.
    pub compound: bool,
}

/// Splits `sql` into the statements to send, the way a Firebird script is read:
///
/// * `;` ends a statement outside strings, comments, quoted names and PSQL blocks (see [`PsqlReader`]);
/// * `SET TERM <new> <old>` is a command of the script, not a statement (it is dropped): from there only the new terminator ends
///   a statement, whatever the statement holds (the PSQL blocks are read with `;` only).
pub fn units(sql: &str, lex: &SqlLexOptions) -> Vec<Unit> {
    let scan = tokens(sql, lex);
    let toks = &scan.tokens;
    let mut found = Vec::new();
    let mut terminator = String::from(";");
    let mut first: Option<usize> = None;
    let mut last_end = 0;
    let mut psql = PsqlReader::default();
    let mut index = 0;
    // A token that starts before this byte belongs to a terminator already taken.
    let mut skip_until = 0;
    let finish = |found: &mut Vec<Unit>, first: &mut Option<usize>, last_end: usize, compound: bool| {
        if let Some(from) = first.take() {
            found.push(Unit { range: from..last_end, compound });
        }
    };
    let word_at = |at: usize| toks.get(at).filter(|token| token.kind == SqlTokenKind::Word).map(|token| &sql.as_bytes()[token.range.clone()]);
    while index < toks.len() {
        let token = &toks[index];
        index += 1;
        if token.range.start < skip_until {
            continue;
        }
        // `SET TERM <new> <old>`: a command of the script, not a statement.
        if first.is_none() && word_at(index - 1).is_some_and(|word| word.eq_ignore_ascii_case(b"set")) && word_at(index).is_some_and(|word| word.eq_ignore_ascii_case(b"term")) {
            let after = toks[index].range.end;
            let rest = sql[after..].trim_start();
            let word = rest.split(char::is_whitespace).next().unwrap_or_default();
            if !word.is_empty() {
                let new = &word[..new_terminator_len(word.as_bytes(), terminator.as_bytes())];
                let new_end = after + (sql[after..].len() - rest.len()) + new.len();
                let old = std::mem::replace(&mut terminator, new.to_owned());
                // The old terminator ends the command (and with it a `;` glued to the new one).
                let mut at = index;
                while at < toks.len() && !(toks[at].range.start >= new_end && sql[toks[at].range.start..].starts_with(&old)) {
                    at += 1;
                }
                skip_until = toks.get(at).map_or(sql.len(), |token| token.range.start + old.len());
                index = at.min(toks.len());
                continue;
            }
        }
        let ends = if terminator == ";" {
            token.kind == SqlTokenKind::Semicolon && !psql.inside()
        } else {
            sql[token.range.start..].starts_with(&terminator)
        };
        if ends {
            skip_until = token.range.start + terminator.len();
            finish(&mut found, &mut first, last_end, psql.has_body());
            psql = PsqlReader::default();
            continue;
        }
        if terminator == ";" {
            psql.push(sql.as_bytes(), token);
        }
        first.get_or_insert(token.range.start);
        last_end = token.range.end;
    }
    finish(&mut found, &mut first, last_end, psql.has_body());
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(sql: &str) -> Vec<(String, bool)> {
        units(sql, &SqlLexOptions::firebird()).iter().map(|unit| (sql[unit.range.clone()].to_owned(), unit.compound)).collect()
    }

    fn texts(sql: &str) -> Vec<String> {
        pieces(sql).into_iter().map(|(text, _)| text).collect()
    }

    /// The statements of a script whose reader is fed token by token, as the app's streaming splitter does.
    fn feed(sql: &str) -> Vec<bool> {
        let lex = SqlLexOptions::firebird();
        let mut reader = PsqlReader::default();
        let mut inside = Vec::new();
        for token in tokens(sql, &lex).tokens {
            if token.kind == SqlTokenKind::Semicolon {
                inside.push(reader.inside());
            } else {
                reader.push(sql.as_bytes(), &token);
            }
        }
        inside
    }

    #[test]
    fn a_semicolon_is_inside_a_block_from_its_as_to_the_end_of_its_main_body() {
        // EXECUTE BLOCK: the DECLARE's `;`, the body's, then the one after the closing END.
        assert_eq!(feed("EXECUTE BLOCK AS DECLARE I INT; BEGIN I = 1; END;"), [true, true, false]);
        // A plain statement and a routine without a body.
        assert_eq!(feed("SELECT 1; CREATE PROCEDURE e EXTERNAL NAME 'x!y' ENGINE UDR;"), [false, false]);
        // The parameters of a block are in parentheses.
        assert_eq!(feed("CREATE PROCEDURE p (A INT; B INT) AS BEGIN END;"), [true, false]);
    }

    #[test]
    fn a_sub_routine_is_nested_and_the_declarations_after_it_still_belong_to_the_block() {
        let block = "EXECUTE BLOCK RETURNS (R INT) AS\n\
             DECLARE A INT = 1;\n\
             DECLARE PROCEDURE SP (X INT) RETURNS (Y INT) AS\n  DECLARE Z INT;\nBEGIN\n  Z = X;\n  Y = Z + 1;\n  SUSPEND;\nEND\n\
             DECLARE FUNCTION F (X INT) RETURNS INT AS BEGIN RETURN CASE WHEN X > 0 THEN X ELSE 0 END; END\n\
             DECLARE B INT = 2;\n\
             BEGIN\n  FOR SELECT Y FROM SP(A) INTO :R DO SUSPEND;\n  R = F(B);\n  SUSPEND;\nEND";
        assert_eq!(pieces(&format!("{block}; SELECT 1 FROM RDB$DATABASE")), [(block.to_owned(), true), ("SELECT 1 FROM RDB$DATABASE".to_owned(), false)]);
        assert_eq!(texts(&format!("{block};")), [block]);
        let procedure = "CREATE OR ALTER PROCEDURE P (A INT) RETURNS (R INT) AS\nDECLARE FUNCTION F (X INT) RETURNS INT AS BEGIN RETURN X; END\nDECLARE V INT;\nBEGIN\n  V = F(A);\n  R = V;\n  SUSPEND;\nEND";
        assert_eq!(texts(&format!("{procedure};\nSELECT 2 FROM RDB$DATABASE")), [procedure, "SELECT 2 FROM RDB$DATABASE"]);
        // A sub-routine inside a sub-routine, and a trigger.
        let nested = "EXECUTE BLOCK AS\nDECLARE PROCEDURE OUTER_P AS\n  DECLARE PROCEDURE INNER_P AS BEGIN END\n  DECLARE W INT;\nBEGIN\n  EXECUTE PROCEDURE INNER_P;\nEND\nDECLARE V INT;\nBEGIN\n  EXECUTE PROCEDURE OUTER_P;\nEND";
        assert_eq!(texts(&format!("{nested}; SELECT 1 FROM T")), [nested, "SELECT 1 FROM T"]);
        let trigger = "CREATE TRIGGER G FOR T BEFORE INSERT AS\nDECLARE PROCEDURE SP AS BEGIN END\nDECLARE V INT;\nBEGIN\n  NEW.A = 1;\nEND";
        assert_eq!(texts(&format!("{trigger}; {trigger}")), [trigger, trigger]);
    }

    #[test]
    fn set_term_reads_the_glued_and_the_spaced_forms() {
        assert_eq!(new_terminator_len(b"^;", b";"), 1);
        assert_eq!(new_terminator_len(b";^", b"^"), 1);
        assert_eq!(new_terminator_len(b"^", b";"), 1);
        assert_eq!(new_terminator_len(b";", b"^"), 1);
        assert_eq!(new_terminator_len(b"!!;", b";"), 2);
        // The word is the terminator when it is all there is.
        assert_eq!(new_terminator_len(b";", b";"), 1);
        for script in [
            "SET TERM ^ ;\nCREATE PROCEDURE P AS BEGIN A = 1; END^\nSET TERM ; ^\nSELECT 1 FROM T",
            "SET TERM ^;\nCREATE PROCEDURE P AS BEGIN A = 1; END^\nSET TERM ;^\nSELECT 1 FROM T",
            "SET TERM ^ ;\nCREATE PROCEDURE P AS BEGIN A = 1; END^\nSET TERM ;^\nSELECT 1 FROM T",
            "SET TERM ^;\nCREATE PROCEDURE P AS BEGIN A = 1; END^\nSET TERM ; ^\nSELECT 1 FROM T",
        ] {
            assert_eq!(texts(script), ["CREATE PROCEDURE P AS BEGIN A = 1; END", "SELECT 1 FROM T"], "{script}");
        }
        // Another terminator, with a plain statement and a `;` that stays in it.
        assert_eq!(texts("SET TERM !!;\nSELECT 1; SELECT 2!!\nSET TERM ;!!\nSELECT 3;"), ["SELECT 1; SELECT 2", "SELECT 3"]);
    }
}
