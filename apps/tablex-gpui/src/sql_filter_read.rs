//! A WHERE text read back as rules of the filter builder (`crate::sql_filter`), so the builder shows what was typed in the bar.
//!
//! A condition is only taken as a rule when that rule writes the same condition: for each one, the rules it could be are made, written as the
//! builder writes them, and compared token by token (keywords in any case, names quoted or not, `!=` as `<>`, a pattern with its escapes
//! read). So a text that the builder cannot say (a function, a subquery, two columns, a group it does not nest) is `None`, never
//! something close to it, and every engine's own way to write a literal or a cast is known without a second list of them.

use crate::completion::sql_lex::{lex, Tok};
use crate::completion::SqlFlavor;
use crate::sql_filter::{self, SqlFilterColumnKind, SqlFilterConjunction, SqlFilterMode, SqlFilterRule, TextCast};
use crate::sql_table::SqlDialect;
use std::ops::Range;

/// What a WHERE is read with: the engine's syntax and the table's columns.
pub struct WhereReader<'a> {
    pub flavor: SqlFlavor,
    pub dialect: SqlDialect,
    pub cast: TextCast,
    pub columns: &'a [String],
    pub kind_of: &'a dyn Fn(&str) -> SqlFilterColumnKind,
}

/// A token without what two spellings of one condition may differ in.
#[derive(Debug, Clone, PartialEq)]
enum Norm {
    Column(usize),
    /// A word that is not a column, in upper case.
    Word(String),
    Str(String),
    Num(String),
    Symbol(String),
    /// A `LIKE` pattern: each character, and whether it is a wildcard.
    Pattern(Vec<(bool, char)>),
}

struct Piece {
    norm: Norm,
    start: usize,
    end: usize,
}

impl Piece {
    fn is_word(&self, word: &str) -> bool {
        matches!(&self.norm, Norm::Word(text) if text == word)
    }

    fn is_symbol(&self, symbol: &str) -> bool {
        matches!(&self.norm, Norm::Symbol(text) if text == symbol)
    }
}

enum Node {
    Rule(SqlFilterRule),
    Joined(SqlFilterConjunction, Vec<Node>),
}

/// Words that are never an unquoted column.
const RESERVED: [&str; 11] = ["AND", "OR", "NOT", "IN", "IS", "NULL", "LIKE", "BETWEEN", "ESCAPE", "TRUE", "FALSE"];

impl WhereReader<'_> {
    /// The rules that say `text` (their ids are not set), none for an empty one; `None` when rules cannot say it.
    pub fn rules_in(&self, text: &str) -> Option<Vec<SqlFilterRule>> {
        if text.trim().is_empty() {
            return Some(Vec::new());
        }
        let pieces = self.pieces(text)?;
        let rules: Vec<SqlFilterRule> = chain(self.any_of(text, &pieces)?)?;
        // What an engine refuses as a whole (CQL's OR, a binary value of PartiQL).
        sql_filter::build_where_with(self.dialect, self.cast, &rules, |column| (self.kind_of)(column)).ok()?;
        Some(rules)
    }

    fn pieces(&self, text: &str) -> Option<Vec<Piece>> {
        let tokens = lex(text, 0..text.len(), self.flavor);
        let mut pieces: Vec<Piece> = Vec::with_capacity(tokens.len());
        for (at, token) in tokens.iter().enumerate() {
            if !token.terminated {
                return None;
            }
            let raw = token.text(text);
            let norm = match token.kind {
                Tok::Semi | Tok::Comment => return None,
                Tok::Word => {
                    let literal_next = tokens.get(at + 1).is_some_and(|next| next.kind == Tok::Str && next.start == token.end);
                    if self.dialect.national_strings && literal_next && raw.eq_ignore_ascii_case("n") {
                        continue;
                    }
                    let upper = raw.to_uppercase();
                    match self.column(raw) {
                        Some(column) if !RESERVED.contains(&upper.as_str()) => Norm::Column(column),
                        _ => Norm::Word(upper),
                    }
                }
                Tok::Quoted => {
                    let name = self.unquoted_name(raw)?;
                    Norm::Column(self.columns.iter().position(|column| *column == name)?)
                }
                Tok::Str => Norm::Str(self.string(raw)?),
                Tok::Num => Norm::Num(raw.to_owned()),
                Tok::Dot | Tok::Comma | Tok::Open | Tok::Close | Tok::Op => {
                    if let Some(last) = pieces.last_mut().filter(|last| last.end == token.start) {
                        if let Norm::Symbol(before) = &mut last.norm {
                            let joined = match (before.as_str(), raw) {
                                ("<", "=") => "<=",
                                (">", "=") => ">=",
                                ("<", ">") | ("!", "=") => "<>",
                                (":", ":") => "::",
                                _ => "",
                            };
                            if !joined.is_empty() {
                                *before = joined.to_owned();
                                last.end = token.end;
                                continue;
                            }
                        }
                    }
                    Norm::Symbol(raw.to_owned())
                }
            };
            pieces.push(Piece { norm, start: token.start, end: token.end });
        }
        Some(pieces)
    }

    /// The column an unquoted `word` names: in any case, except where a name keeps its case. Two columns that differ by case only are
    /// told apart by the server's own rule, which is not guessed.
    fn column(&self, word: &str) -> Option<usize> {
        if matches!(self.cast, TextCast::PartiQl | TextCast::ClickHouse) {
            return self.columns.iter().position(|column| column == word);
        }
        let mut named = self.columns.iter().enumerate().filter(|(_, column)| column.eq_ignore_ascii_case(word));
        let (at, _) = named.next()?;
        named.next().is_none().then_some(at)
    }

    fn unquoted_name(&self, raw: &str) -> Option<String> {
        let close = raw.chars().last()?;
        let inner = raw.get(1..raw.len() - 1)?;
        if inner.contains('\\') && self.dialect.google {
            return None;
        }
        Some(inner.replace(&format!("{close}{close}"), &close.to_string()))
    }

    fn string(&self, raw: &str) -> Option<String> {
        let quote = raw.chars().next().filter(|quote| matches!(quote, '\'' | '"'))?;
        if quote == '"' && self.dialect.double_quote_identifiers {
            return None;
        }
        let inner = raw.get(1..raw.len() - 1)?;
        let lexed_escapes = matches!(self.flavor, SqlFlavor::Mysql | SqlFlavor::Mariadb | SqlFlavor::Spanner | SqlFlavor::Bigquery | SqlFlavor::Clickhouse);
        if inner.contains('\\') && lexed_escapes != self.dialect.backslash_escapes {
            return None;
        }
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' if lexed_escapes => match chars.next()? {
                    escaped @ ('\\' | '\'' | '"') => out.push(escaped),
                    'n' if self.dialect.google => out.push('\n'),
                    'r' if self.dialect.google => out.push('\r'),
                    _ => return None,
                },
                // A doubled quote; GoogleSQL has none (its `'''…'''` is not read).
                ch if ch == quote => {
                    if self.dialect.google || chars.next() != Some(quote) {
                        return None;
                    }
                    out.push(quote);
                }
                ch => out.push(ch),
            }
        }
        Some(out)
    }

    fn any_of(&self, text: &str, pieces: &[Piece]) -> Option<Node> {
        self.joined(text, pieces, SqlFilterConjunction::Or, Self::all_of)
    }

    fn all_of(&self, text: &str, pieces: &[Piece]) -> Option<Node> {
        self.joined(text, pieces, SqlFilterConjunction::And, Self::condition)
    }

    /// `pieces` split at each `by` outside parentheses, every part read with `part`.
    fn joined(&self, text: &str, pieces: &[Piece], by: SqlFilterConjunction, part: fn(&Self, &str, &[Piece]) -> Option<Node>) -> Option<Node> {
        let mut nodes = Vec::new();
        for range in split(pieces, by)? {
            match part(self, text, &pieces[range])? {
                Node::Joined(inner, more) if inner == by => nodes.extend(more),
                node => nodes.push(node),
            }
        }
        if nodes.len() == 1 { nodes.pop() } else { Some(Node::Joined(by, nodes)) }
    }

    /// One condition, or a group in parentheses.
    fn condition(&self, text: &str, pieces: &[Piece]) -> Option<Node> {
        let bare = without_parentheses(pieces);
        if let Some(rule) = self.rule(text, bare) {
            return Some(Node::Rule(rule));
        }
        if bare.len() < pieces.len() { self.any_of(text, bare) } else { None }
    }

    fn rule(&self, text: &str, pieces: &[Piece]) -> Option<SqlFilterRule> {
        let mut named = pieces.iter().filter_map(|piece| match piece.norm {
            Norm::Column(column) => Some(column),
            _ => None,
        });
        let at = named.next()?;
        if named.any(|other| other != at) {
            return None;
        }
        let column = &self.columns[at];
        let kind = (self.kind_of)(column);
        let wanted = self.canonical(pieces)?;
        let (single, list, range) = self.values(text, pieces);
        SqlFilterMode::offered(self.cast).into_iter().find_map(|mode| {
            let no_end = |value: &String| (value.clone(), String::new());
            let values: Vec<(String, String)> = if !mode.needs_value() {
                vec![Default::default()]
            } else if mode.uses_list() {
                list.iter().map(no_end).collect()
            } else if mode.uses_range() {
                range.clone().into_iter().collect()
            } else {
                single.iter().map(no_end).collect()
            };
            values.into_iter().find_map(|(value, end_value)| {
                let rule = SqlFilterRule { column: column.clone(), mode, value, end_value, ..Default::default() };
                let written = sql_filter::rule_condition_with(self.dialect, self.cast, kind, &rule)?;
                let written = self.pieces(&written)?;
                (self.canonical(without_parentheses(&written))? == wanted).then_some(rule)
            })
        })
    }

    /// The values the rule of a condition could hold: one value, a list, a range.
    #[allow(clippy::type_complexity)]
    fn values(&self, text: &str, pieces: &[Piece]) -> (Vec<String>, Vec<String>, Option<(String, String)>) {
        let source = |pieces: &[Piece]| match pieces {
            [] => String::new(),
            [first, ..] => text[first.start..pieces[pieces.len() - 1].end].to_owned(),
        };
        // A literal as it is typed in the builder: the text of its string, whatever is written around it (`DATE '…'`).
        let value = |pieces: &[Piece], listed: bool| {
            let mut strings = pieces.iter().filter_map(|piece| match &piece.norm {
                Norm::Str(text) => Some(text),
                _ => None,
            });
            match (strings.next(), strings.next()) {
                (Some(only), None) => typed(only, listed),
                _ => source(pieces),
            }
        };
        let mut single = Vec::new();
        if let Some(at) = pieces.iter().position(|piece| ["=", "<>", "<", "<=", ">", ">="].iter().any(|operator| piece.is_symbol(operator))) {
            single.push(value(&pieces[at + 1..], false));
        }
        for (at, piece) in pieces.iter().enumerate() {
            match &piece.norm {
                Norm::Str(text) if at > 0 && pieces[at - 1].is_word("LIKE") => {
                    if let Some(Norm::Pattern(pattern)) = self.canonical(pieces).and_then(|norms| norms.into_iter().find(|norm| matches!(norm, Norm::Pattern(_)))) {
                        let held: String = pattern.iter().filter(|(wildcard, _)| !wildcard).map(|(_, ch)| ch).collect();
                        single.push(typed(&held, false));
                    }
                    single.push(typed(text, false));
                }
                Norm::Str(text) => single.push(typed(text, false)),
                Norm::Num(text) => single.push(text.clone()),
                _ => {}
            }
        }
        let list = pieces.iter().position(|piece| piece.is_word("IN")).map(|at| {
            let end = pieces.iter().rposition(|piece| matches!(piece.norm, Norm::Str(_) | Norm::Num(_) | Norm::Word(_))).map_or(at, |last| last + 1);
            let items = pieces.get(at + 2..end.max(at + 2)).unwrap_or_default();
            let items: Vec<String> = items.split(|piece| piece.is_symbol(",")).map(|item| value(item, true)).collect();
            items.join(", ")
        });
        let list = list.into_iter().flat_map(|list| [format!("{list}, NULL"), list]).rev().collect();
        let range = pieces.iter().position(|piece| piece.is_word("BETWEEN")).and_then(|from| {
            let and = from + pieces[from..].iter().position(|piece| piece.is_word("AND"))?;
            let end = if pieces[0].is_word("NOT") { pieces.len() - 1 } else { pieces.len() };
            Some((value(&pieces[from + 1..and], false), value(pieces.get(and + 1..end)?, false)))
        });
        (single, list, range)
    }

    /// The tokens of a condition with its `LIKE` pattern and its exact numbers (`NUMERIC '1.5'`) read.
    fn canonical(&self, pieces: &[Piece]) -> Option<Vec<Norm>> {
        let mut out: Vec<Norm> = Vec::with_capacity(pieces.len());
        let mut at = 0;
        while let Some(piece) = pieces.get(at) {
            at += 1;
            match &piece.norm {
                Norm::Str(pattern) if at > 1 && pieces[at - 2].is_word("LIKE") => {
                    let escape = match (pieces.get(at), pieces.get(at + 1).map(|piece| &piece.norm)) {
                        (Some(word), Some(Norm::Str(escape))) if word.is_word("ESCAPE") => {
                            at += 2;
                            let mut chars = escape.chars();
                            Some(chars.next().filter(|_| chars.next().is_none())?)
                        }
                        _ if matches!(self.cast, TextCast::ClickHouse | TextCast::GoogleSql | TextCast::SpannerPostgres) => Some('\\'),
                        // Whether a backslash escapes here is the server's: not guessed.
                        _ if pattern.contains('\\') => return None,
                        _ => None,
                    };
                    // `[a-z]` is a set of characters to SQL Server.
                    if self.dialect.national_strings && pattern.contains('[') {
                        return None;
                    }
                    let mut read = Vec::new();
                    let mut chars = pattern.chars();
                    while let Some(ch) = chars.next() {
                        read.push(if Some(ch) == escape { (false, chars.next()?) } else { (matches!(ch, '%' | '_'), ch) });
                    }
                    out.push(Norm::Pattern(read));
                }
                Norm::Str(number) if self.dialect.google && matches!(out.last(), Some(Norm::Word(word)) if matches!(word.as_str(), "NUMERIC" | "BIGNUMERIC")) => {
                    out.pop();
                    let digits = number.trim_start_matches(['-', '+']);
                    if digits.len() < number.len() {
                        out.push(Norm::Symbol(number[..number.len() - digits.len()].to_owned()));
                    }
                    out.push(Norm::Num(digits.to_owned()));
                }
                norm => out.push(norm.clone()),
            }
        }
        Some(out)
    }
}

/// `text` as it is typed in a value box: as it is, or in quotes when the box would read it as something else.
fn typed(text: &str, listed: bool) -> String {
    let quoted = text.len() >= 2 && text.starts_with(['\'', '"']) && text.chars().next() == text.chars().last();
    let splits = listed && (text.contains([',', '\n', '\r', '\'', '"']) || text.eq_ignore_ascii_case("null"));
    if text.trim().is_empty() || text.trim() != text || quoted || splits {
        format!("'{}'", text.replace('\'', "''"))
    } else {
        text.to_owned()
    }
}

/// The parts of `pieces` between each `by` outside parentheses (the `AND` of a `BETWEEN` is not one). `None` when they do not balance.
fn split(pieces: &[Piece], by: SqlFilterConjunction) -> Option<Vec<Range<usize>>> {
    let (mut parts, mut start, mut depth, mut range_and) = (Vec::new(), 0, 0usize, false);
    for (at, piece) in pieces.iter().enumerate() {
        if piece.is_symbol("(") {
            depth += 1;
        } else if piece.is_symbol(")") {
            depth = depth.checked_sub(1)?;
        } else if depth > 0 {
            continue;
        } else if piece.is_word("BETWEEN") {
            range_and = true;
        } else if range_and && piece.is_word("AND") {
            range_and = false;
        } else if piece.is_word(by.label()) {
            parts.push(start..at);
            start = at + 1;
        }
    }
    parts.push(start..pieces.len());
    (depth == 0).then_some(parts)
}

/// `pieces` without the parentheses around all of them.
fn without_parentheses(mut pieces: &[Piece]) -> &[Piece] {
    while pieces.len() > 2 && pieces[0].is_symbol("(") {
        let mut depth = 0usize;
        let close = pieces.iter().position(|piece| {
            if piece.is_symbol("(") {
                depth += 1;
            } else if piece.is_symbol(")") {
                depth -= 1;
            }
            depth == 0
        });
        if close != Some(pieces.len() - 1) {
            break;
        }
        pieces = &pieces[1..pieces.len() - 1];
    }
    pieces
}

/// The rules of a node, which the builder joins from the first to the last: `None` when that is not what the node says. One group among
/// plain conditions comes first (`a AND (b OR c)` is `(b OR c) AND a`).
fn chain(node: Node) -> Option<Vec<SqlFilterRule>> {
    match node {
        Node::Rule(rule) => Some(vec![rule]),
        Node::Joined(conjunction, mut nodes) => {
            if let Some(group) = nodes.iter().position(|node| matches!(node, Node::Joined(..))) {
                let group = nodes.remove(group);
                nodes.insert(0, group);
            }
            let mut nodes = nodes.into_iter();
            let mut rules = chain(nodes.next()?)?;
            for node in nodes {
                let Node::Rule(rule) = node else { return None };
                rules.push(SqlFilterRule { conjunction, ..rule });
            }
            Some(rules)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::ConnectionKind;
    use SqlFilterColumnKind as Kind;
    use SqlFilterMode as Mode;

    fn kind_of(column: &str) -> Kind {
        match column {
            "id" | "total" => Kind::Number,
            "active" => Kind::Boolean,
            "created" => Kind::Temporal,
            "tags" => Kind::Array { numeric: false },
            "ref" => Kind::Other,
            "doc" => Kind::Json,
            _ => Kind::Text,
        }
    }

    const ENGINES: [(ConnectionKind, SqlFlavor); 16] = [
        (ConnectionKind::Postgres, SqlFlavor::Postgres),
        (ConnectionKind::Sqlite, SqlFlavor::Sqlite),
        (ConnectionKind::Mysql, SqlFlavor::Mysql),
        (ConnectionKind::Mariadb, SqlFlavor::Mariadb),
        (ConnectionKind::Mssql, SqlFlavor::Mssql),
        (ConnectionKind::Oracle, SqlFlavor::Postgres),
        (ConnectionKind::Db2, SqlFlavor::Postgres),
        (ConnectionKind::Firebird, SqlFlavor::Firebird),
        (ConnectionKind::Duckdb, SqlFlavor::Duckdb),
        (ConnectionKind::Clickhouse, SqlFlavor::Clickhouse),
        (ConnectionKind::Trino, SqlFlavor::Trino),
        (ConnectionKind::Cassandra, SqlFlavor::Cassandra),
        (ConnectionKind::Dynamodb, SqlFlavor::Dynamodb),
        (ConnectionKind::Bigquery, SqlFlavor::Bigquery),
        (ConnectionKind::Spanner, SqlFlavor::Spanner),
        (ConnectionKind::Spanner, SqlFlavor::SpannerPostgres),
    ];

    fn engine(at: usize) -> (SqlFlavor, SqlDialect, TextCast) {
        let (kind, flavor) = ENGINES[at];
        let dialect = if flavor == SqlFlavor::SpannerPostgres { SqlDialect::SPANNER_POSTGRES } else { SqlDialect::for_kind(kind) };
        (flavor, dialect, TextCast::for_connection(kind, dialect))
    }

    fn read(at: usize, text: &str) -> Option<Vec<SqlFilterRule>> {
        let columns: Vec<String> = ["id", "total", "name", "status", "active", "created", "tags", "ref", "doc", "Full Name"].map(String::from).to_vec();
        let (flavor, dialect, cast) = engine(at);
        WhereReader { flavor, dialect, cast, columns: &columns, kind_of: &kind_of }.rules_in(text)
    }

    /// The rules of `text` on PostgreSQL, in short.
    fn short(text: &str) -> Option<Vec<String>> {
        read(0, text).map(|rules| {
            rules
                .iter()
                .enumerate()
                .map(|(at, rule)| {
                    let join = if at == 0 { String::new() } else { format!("{} ", rule.conjunction.label()) };
                    let end = if rule.end_value.is_empty() { String::new() } else { format!(" .. {}", rule.end_value) };
                    format!("{join}{} [{}] {}{end}", rule.column, rule.mode.label(), rule.value).trim_end().to_owned()
                })
                .collect()
        })
    }

    #[test]
    fn what_a_person_types_is_read_as_rules() {
        for (text, rules) in [
            ("", vec![]),
            ("id > 10 AND status = 'paid'", vec!["id [>] 10", "AND status [Equals] paid"]),
            ("ID>=10 and STATUS!='paid'", vec!["id [>=] 10", "AND status [Not equals] paid"]),
            ("id = -5", vec!["id [Equals] -5"]),
            ("\"Full Name\" = 'O''Brien'", vec!["Full Name [Equals] O'Brien"]),
            ("active = true", vec!["active [Equals] true"]),
            ("name is not null or name = ''", vec!["name [Is not NULL]", "OR name [Equals] ''"]),
            ("(name IS NULL OR name = '')", vec!["name [Is blank]"]),
            ("id BETWEEN 1 AND 9 AND status = 'x'", vec!["id [Between] 1 .. 9", "AND status [Equals] x"]),
            ("status NOT IN ('a', 'b,c', 'null')", vec!["status [Not in list] a, 'b,c', 'null'"]),
            ("id in (1,2)", vec!["id [In list] 1, 2"]),
            ("name LIKE '%ab%'", vec!["name [Contains (LIKE)] ab"]),
            ("name LIKE 'ab%' OR name NOT LIKE '%x%'", vec!["name [Begins with] ab", "OR name [Not contains] x"]),
            ("id = 1 AND id = 2 OR id = 3", vec!["id [Equals] 1", "AND id [Equals] 2", "OR id [Equals] 3"]),
            ("id = 1 AND (id = 2 OR id = 3)", vec!["id [Equals] 2", "OR id [Equals] 3", "AND id [Equals] 1"]),
            ("id = 1 OR id = 2 AND id = 3", vec!["id [Equals] 2", "AND id [Equals] 3", "OR id [Equals] 1"]),
            ("((id = 1) AND (id = 2 AND id = 3))", vec!["id [Equals] 1", "AND id [Equals] 2", "AND id [Equals] 3"]),
        ] {
            assert_eq!(short(text), Some(rules.into_iter().map(String::from).collect::<Vec<_>>()), "{text}");
        }
    }

    #[test]
    fn what_the_builder_cannot_say_is_not_read() {
        for text in [
            "lower(name) = 'x'",
            "id = total",
            "nope = 1",
            "id",
            "id = ",
            "id = 1 AND",
            "id = 1 extra",
            "id + 1 = 2",
            "id = 1 + 1",
            "id IN (SELECT id FROM other)",
            "id IN (1, NULL)",
            "NOT id = 1",
            "name LIKE 'a%b'",
            "name LIKE 'a_'",
            r"name LIKE '%a\_%'",
            "name ILIKE '%a%'",
            "orders.id = 1",
            "id = 1 -- note",
            "id = 1; DROP TABLE t",
            "(id = 1",
            "id = 1)",
            "id = '1'",
            "name = 1",
            "name = E'x'",
            "name = 'a' COLLATE \"C\"",
            "(id = 1 OR id = 2) AND (id = 3 OR id = 4)",
            "name = 'open",
        ] {
            assert_eq!(short(text), None, "{text}");
        }
    }

    /// Two columns that differ by case: which one an unquoted name means is the server's to say.
    #[test]
    fn a_name_two_columns_could_answer_to_is_not_guessed() {
        let columns = ["Status".to_owned(), "status".to_owned()];
        let reader = WhereReader { flavor: SqlFlavor::Postgres, dialect: SqlDialect::POSTGRES, cast: TextCast::Postgres, columns: &columns, kind_of: &|_| Kind::Text };
        assert_eq!(reader.rules_in("Status = 'x'"), None);
        assert_eq!(reader.rules_in("\"Status\" = 'x'").unwrap()[0].column, "Status");
    }

    /// Every rule of every engine, over every kind of column: what the builder wrote is read back as rules that write it again.
    #[test]
    fn what_the_builder_writes_is_read_back_on_every_engine() {
        for at in 0..ENGINES.len() {
            let (flavor, dialect, cast) = engine(at);
            let mut read_back = 0;
            for (column, value, end) in [
                ("id", "7", "9"),
                ("total", "-1.5", "2.25"),
                ("name", "a%_!b", "z"),
                ("name", "O'Brien, \"x\"", "z"),
                ("name", "C:\\dir", "z"),
                ("Full Name", "tên", "z"),
                ("active", "true", "false"),
                ("created", "2024-01-31 10:00:00", "2024-02-01"),
                ("tags", "new", "z"),
                ("ref", "0xCAFE", "0xFF"),
                ("doc", "x", "z"),
            ] {
                for mode in Mode::offered(cast) {
                    let value = if mode.uses_list() { format!("{}, zz", typed(value, true)) } else { value.to_owned() };
                    let rule = |conjunction| SqlFilterRule { column: column.into(), mode, value: value.clone(), end_value: end.into(), conjunction, ..Default::default() };
                    let second = SqlFilterRule { column: "id".into(), value: "1".into(), ..Default::default() };
                    for rules in [vec![rule(SqlFilterConjunction::And)], vec![second.clone(), rule(SqlFilterConjunction::And)], vec![second, rule(SqlFilterConjunction::Or)]] {
                        let write = |rules: &[SqlFilterRule]| sql_filter::build_where_with(dialect, cast, rules, kind_of);
                        let Ok(text) = write(&rules) else { continue };
                        let Some(again) = read(at, &text) else {
                            panic!("{flavor:?}: {text} is not read");
                        };
                        assert_eq!(write(&again).as_deref(), Ok(text.as_str()), "{flavor:?}");
                        read_back += 1;
                    }
                }
            }
            assert!(read_back > 50, "{flavor:?}: {read_back}");
        }
    }
}
