//! Text tools of the SQL editor: pure functions from a text to a text, run on the selection (or the
//! statement, the word, the whole text: see [`TextTool::scope`]). Nothing here reads the catalog (the
//! Expand `*` tool does, in `completion`) or touches the editor.
//!
//! Strings and comments are read with the completion lexer, so a keyword inside a string literal is
//! never recased and a blank line inside a multi-line string is never deleted.

use crate::completion::sql_lex::{lex, Tok};
use crate::completion::{is_keyword, SqlFlavor};

/// What the tools of the editor's "Text" menu do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextTool {
    /// `*` to the columns of the statement's tables (needs the catalog).
    ExpandStar,
    /// The clipboard's lines or cells as `('a', 'b', 3)`.
    PasteAsInList,
    /// Lines to `a, b, c`.
    LinesToList,
    /// Lines to `'a', 'b', 'c'`.
    LinesToQuotedList,
    /// `a, 'b', (c)` to one value a line, without quotes.
    ListToLines,
    /// snake_case, camelCase, PascalCase: the next one.
    CycleNaming,
    Upper,
    Lower,
    Title,
    KeywordsUpper,
    KeywordsLower,
    /// The statement on one line; `--` comments become `/* */`.
    CompressToOneLine,
    /// The same, with `--` comments left out.
    CompressDroppingComments,
    DeleteEmptyLines,
}

/// What a tool works on when the selection is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The statement the caret is in.
    Statement,
    /// The word under the caret.
    Word,
    /// All the text.
    All,
    /// The clipboard goes in at the caret.
    Clipboard,
}

impl TextTool {
    #[cfg(test)]
    pub const ALL: [Self; 14] = [
        Self::ExpandStar,
        Self::PasteAsInList,
        Self::LinesToList,
        Self::LinesToQuotedList,
        Self::ListToLines,
        Self::CycleNaming,
        Self::Upper,
        Self::Lower,
        Self::Title,
        Self::KeywordsUpper,
        Self::KeywordsLower,
        Self::CompressToOneLine,
        Self::CompressDroppingComments,
        Self::DeleteEmptyLines,
    ];

    pub fn scope(self) -> Scope {
        match self {
            Self::ExpandStar | Self::KeywordsUpper | Self::KeywordsLower | Self::CompressToOneLine | Self::CompressDroppingComments => {
                Scope::Statement
            }
            Self::CycleNaming | Self::Upper | Self::Lower | Self::Title => Scope::Word,
            Self::LinesToList | Self::LinesToQuotedList | Self::ListToLines | Self::DeleteEmptyLines => Scope::All,
            Self::PasteAsInList => Scope::Clipboard,
        }
    }

    /// Words that find the tool in the command palette.
    pub fn keywords(self) -> &'static str {
        match self {
            Self::ExpandStar => "expand star asterisk select columns list wildcard",
            Self::PasteAsInList => "paste in list clipboard values cells quote where",
            Self::LinesToList => "lines comma list join delimited csv convert",
            Self::LinesToQuotedList => "lines comma list quotes quoted join delimited csv convert",
            Self::ListToLines => "comma list split lines unquote delimited csv convert",
            Self::CycleNaming => "naming style snake camel pascal case identifier convert toggle",
            Self::Upper => "uppercase upper case capitals selection",
            Self::Lower => "lowercase lower case selection",
            Self::Title => "title case capitalize words selection",
            Self::KeywordsUpper => "keywords uppercase recase upper case sql",
            Self::KeywordsLower => "keywords lowercase recase lower case sql",
            Self::CompressToOneLine => "compress minify one line single line join collapse sql",
            Self::CompressDroppingComments => "compress minify one line single line comments strip remove sql",
            Self::DeleteEmptyLines => "delete remove blank empty lines whitespace",
        }
    }
}

/// Runs `tool` on `text`. `None` when the tool has nothing to do with it (no values, no identifier) or
/// it would not change a thing, and for [`TextTool::ExpandStar`], which needs the catalog.
pub fn apply(tool: TextTool, text: &str, flavor: SqlFlavor) -> Option<String> {
    let out = match tool {
        TextTool::ExpandStar => return None,
        TextTool::PasteAsInList => in_list(text, flavor)?,
        TextTool::LinesToList => join_lines(text, false, flavor)?,
        TextTool::LinesToQuotedList => join_lines(text, true, flavor)?,
        TextTool::ListToLines => split_list(text, flavor)?,
        TextTool::CycleNaming => cycle_naming(text, flavor),
        TextTool::Upper => text.to_uppercase(),
        TextTool::Lower => text.to_lowercase(),
        TextTool::Title => title_case(text),
        TextTool::KeywordsUpper => recase_keywords(text, flavor, true),
        TextTool::KeywordsLower => recase_keywords(text, flavor, false),
        TextTool::CompressToOneLine => compress(text, flavor, false),
        TextTool::CompressDroppingComments => compress(text, flavor, true),
        TextTool::DeleteEmptyLines => delete_empty_lines(text, flavor),
    };
    (out != text).then_some(out)
}

// ---- lists ---------------------------------------------------------------------------------------

/// `'text'` for `flavor`: quotes doubled, and backslashes where the dialect reads them as escapes;
/// `N'text'` on SQL Server when the text is not ASCII.
pub fn quote_string(value: &str, flavor: SqlFlavor) -> String {
    let mut quoted = String::with_capacity(value.len() + 3);
    if flavor == SqlFlavor::Mssql && !value.is_ascii() {
        quoted.push('N');
    }
    quoted.push('\'');
    for c in value.chars() {
        match c {
            '\'' => quoted.push_str("''"),
            '\\' if matches!(flavor, SqlFlavor::Mysql | SqlFlavor::Mariadb | SqlFlavor::Clickhouse) => quoted.push_str("\\\\"),
            c => quoted.push(c),
        }
    }
    quoted.push('\'');
    quoted
}

/// `12`, `-3.5`, `1e9`; not `007`, `+1`, `1.`, `.5`, `NaN`.
fn is_number(value: &str) -> bool {
    let rest = value.strip_prefix('-').unwrap_or(value);
    let (mantissa, exponent) = match rest.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (rest, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    digits(whole)
        && (whole == "0" || !whole.starts_with('0'))
        && fraction.is_none_or(digits)
        && exponent.is_none_or(|exponent| digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)))
}

/// A value of a pasted list as a SQL literal: numbers, `NULL`, `true` / `false` bare, anything else quoted.
fn literal(value: &str, flavor: SqlFlavor) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && matches!((bytes[0], bytes[bytes.len() - 1]), (b'\'', b'\'') | (b'"', b'"')) {
        let quote = char::from(bytes[0]);
        let inner = &value[1..value.len() - 1];
        return quote_string(&inner.replace(&format!("{quote}{quote}"), &quote.to_string()), flavor);
    }
    if is_number(value) || value.eq_ignore_ascii_case("null") {
        return value.to_owned();
    }
    if value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false") {
        return value.to_uppercase();
    }
    quote_string(value, flavor)
}

/// The values of a pasted text: its lines and tab separated cells; a single line with no tab is
/// split at its commas.
fn pasted_values(text: &str) -> Vec<&str> {
    let single_line = !text.trim_end().contains('\n') && !text.contains('\t');
    let cells: Vec<&str> = if single_line && text.contains(',') {
        text.split(',').collect()
    } else {
        text.split(['\n', '\t']).collect()
    };
    cells.into_iter().map(|cell| cell.trim_matches(['\r', ' '])).filter(|cell| !cell.is_empty()).collect()
}

/// `('a', 'b', 3)` from the lines and cells of `text`.
pub fn in_list(text: &str, flavor: SqlFlavor) -> Option<String> {
    let values = pasted_values(text);
    if values.is_empty() {
        return None;
    }
    let items: Vec<String> = values.into_iter().map(|value| literal(value, flavor)).collect();
    Some(format!("({})", items.join(", ")))
}

/// Lines to `a, b, c`; with `quote`, every value is a string: `'a', 'b', 'c'`.
fn join_lines(text: &str, quote: bool, flavor: SqlFlavor) -> Option<String> {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    let items: Vec<String> = lines
        .into_iter()
        .map(|line| if quote { quote_string(line, flavor) } else { line.to_owned() })
        .collect();
    Some(items.join(", "))
}

/// The value inside quotes (`'a''b'`, `"a"`, `` `a` ``), else the text itself.
fn unquoted(item: &str) -> String {
    let bytes = item.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'\'' | b'"' | b'`') && bytes[bytes.len() - 1] == bytes[0] {
        let quote = char::from(bytes[0]);
        return item[1..item.len() - 1].replace(&format!("{quote}{quote}"), &quote.to_string());
    }
    item.to_owned()
}

/// `a, 'b', (c)` (the outer parentheses of an `IN` list too) to one value a line, quotes taken off.
fn split_list(text: &str, flavor: SqlFlavor) -> Option<String> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|rest| rest.strip_suffix(')'))
        .filter(|rest| !rest.contains('(') && !rest.contains(')'))
        .unwrap_or(trimmed);
    let tokens = lex(inner, 0..inner.len(), flavor);
    let mut items = Vec::new();
    let mut from = 0;
    let mut depth = 0usize;
    for token in &tokens {
        match token.kind {
            Tok::Open => depth += 1,
            Tok::Close => depth = depth.saturating_sub(1),
            Tok::Comma if depth == 0 => {
                items.push(&inner[from..token.start]);
                from = token.end;
            }
            _ => {}
        }
    }
    items.push(&inner[from..]);
    let lines: Vec<String> = items.into_iter().map(str::trim).filter(|item| !item.is_empty()).map(unquoted).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

// ---- case ----------------------------------------------------------------------------------------

/// `order_items` to `Order_Items`: the first letter of each run of letters and digits.
fn title_case(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_word = false;
    for c in text.chars() {
        if c.is_alphanumeric() {
            if in_word {
                out.extend(c.to_lowercase());
            } else {
                out.extend(c.to_uppercase());
            }
            in_word = true;
        } else {
            out.push(c);
            in_word = false;
        }
    }
    out
}

/// The keywords of `text` in upper or lower case; names, strings and comments stay.
fn recase_keywords(text: &str, flavor: SqlFlavor, upper: bool) -> String {
    let tokens = lex(text, 0..text.len(), flavor);
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != Tok::Word {
            continue;
        }
        let word = token.text(text);
        let qualified = (index > 0 && tokens[index - 1].kind == Tok::Dot) || tokens.get(index + 1).is_some_and(|next| next.kind == Tok::Dot);
        if qualified || !is_keyword(word, flavor) {
            continue;
        }
        out.push_str(&text[copied..token.start]);
        out.push_str(&if upper { word.to_uppercase() } else { word.to_lowercase() });
        copied = token.end;
    }
    out.push_str(&text[copied..]);
    out
}

/// Whether the word at `start..window.len()` is a word of code (not in a string, a comment or a quoted
/// name), read from `window`, the text from a place that is outside all of those to the end of the
/// word. The second answer is where the next read may start instead: the last line start that falls
/// between two tokens at or before the word (none: keep the start of `window`). This lets typing in a
/// long script lex the few lines since the last keyword, not the whole script each time.
pub fn word_is_code(window: &str, start: usize, flavor: SqlFlavor) -> (bool, Option<usize>) {
    let mut is_word = false;
    let mut safe = None;
    let mut previous_end = 0;
    for token in lex(window, 0..window.len(), flavor) {
        if token.start > start {
            break;
        }
        // Only blanks lie between tokens: a line start there is outside every token.
        if let Some(newline) = window[previous_end..token.start].rfind('\n') {
            safe = Some(previous_end + newline + 1);
        }
        previous_end = token.end;
        is_word |= token.kind == Tok::Word && token.start == start && token.end == window.len();
    }
    (is_word, safe)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Naming {
    Snake,
    Camel,
    Pascal,
}

impl Naming {
    fn next(self) -> Self {
        match self {
            Self::Snake => Self::Camel,
            Self::Camel => Self::Pascal,
            Self::Pascal => Self::Snake,
        }
    }
}

/// How an identifier is written: with underscores or all in one case, it is snake_case; starting
/// with a capital, PascalCase; starting with a small letter and having a capital, camelCase.
pub fn naming_of(ident: &str) -> Naming {
    let has_lower = ident.chars().any(char::is_lowercase);
    let has_upper = ident.chars().any(char::is_uppercase);
    match ident.chars().next() {
        _ if ident.contains('_') || !has_upper || !has_lower => Naming::Snake,
        Some(first) if first.is_uppercase() => Naming::Pascal,
        _ => Naming::Camel,
    }
}

/// The words of an identifier, in lower case: split at `_` and `-`, at a small letter followed by a
/// capital, and before the last capital of a run of capitals that starts a word (`HTTPServer`).
fn words_of(ident: &str) -> Vec<String> {
    let chars: Vec<char> = ident.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    for (at, &c) in chars.iter().enumerate() {
        if c == '_' || c == '-' {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let after_lower = at > 0 && (chars[at - 1].is_lowercase() || chars[at - 1].is_ascii_digit()) && c.is_uppercase();
        let ends_acronym = at > 0 && chars[at - 1].is_uppercase() && c.is_uppercase() && chars.get(at + 1).is_some_and(|next| next.is_lowercase());
        if (after_lower || ends_acronym) && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.extend(c.to_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// `ident` written in `style`.
pub fn rename(ident: &str, style: Naming) -> String {
    let words = words_of(ident);
    let capital = |word: &str| {
        let mut chars = word.chars();
        chars.next().map(|first| first.to_uppercase().chain(chars).collect::<String>()).unwrap_or_default()
    };
    match style {
        Naming::Snake => words.join("_"),
        Naming::Pascal => words.iter().map(|word| capital(word)).collect(),
        Naming::Camel => words
            .iter()
            .enumerate()
            .map(|(at, word)| if at == 0 { word.clone() } else { capital(word) })
            .collect(),
    }
}

/// The identifiers of `text` (the words that are not keywords) in the style after the first one's:
/// snake_case, camelCase, PascalCase, and snake_case again. A text of one word that the next style
/// leaves as it is (`orders` has no other spelling than `Orders`) goes on to the style after.
fn cycle_naming(text: &str, flavor: SqlFlavor) -> String {
    let tokens = lex(text, 0..text.len(), flavor);
    let single = tokens.len() == 1;
    let idents: Vec<_> = tokens
        .iter()
        .filter(|token| token.kind == Tok::Word && (single || !is_keyword(token.text(text), flavor)))
        .collect();
    let Some(first) = idents.first() else {
        return text.to_owned();
    };
    let mut style = naming_of(first.text(text)).next();
    for _ in 0..3 {
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        for token in &idents {
            out.push_str(&text[copied..token.start]);
            out.push_str(&rename(token.text(text), style));
            copied = token.end;
        }
        out.push_str(&text[copied..]);
        if out != text {
            return out;
        }
        style = style.next();
    }
    text.to_owned()
}

// ---- layout --------------------------------------------------------------------------------------

/// `text` on one line: the blanks between tokens become one space. A `--` (or `#`) comment becomes a
/// `/* */` comment (`*/` inside it is broken up) or, with `drop_comments`, goes. Strings and quoted
/// names are kept as they are (one that holds a line break keeps it).
pub fn compress(text: &str, flavor: SqlFlavor, drop_comments: bool) -> String {
    let tokens = lex(text, 0..text.len(), flavor);
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    let mut gap = false;
    for token in &tokens {
        gap |= token.start > at;
        at = token.end;
        let raw = token.text(text);
        let piece = if token.kind == Tok::Comment {
            if raw.starts_with("/*") {
                raw.split(['\r', '\n']).map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ")
            } else if drop_comments {
                gap = true;
                continue;
            } else {
                let body = raw.trim_start_matches(['-', '#']).trim().replace("*/", "* /");
                format!("/* {body} */").replace("/*  */", "/**/")
            }
        } else {
            raw.to_owned()
        };
        if gap && !out.is_empty() {
            out.push(' ');
        }
        gap = false;
        out.push_str(&piece);
    }
    out
}

/// `text` without its blank lines; a blank line inside a string, a quoted name or a comment stays.
pub fn delete_empty_lines(text: &str, flavor: SqlFlavor) -> String {
    let inside: Vec<_> = lex(text, 0..text.len(), flavor)
        .into_iter()
        .filter(|token| token.text(text).contains('\n'))
        .map(|token| token.start..token.end)
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let blank = line.trim().is_empty() && !inside.iter().any(|range| range.start < start && start < range.end);
        if !blank {
            out.push_str(line);
        }
        start += line.len();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: SqlFlavor = SqlFlavor::Postgres;

    /// What the editor does at the Space after `text[start..at]`: reads the window from the safe point
    /// kept so far (as a tab does) and keeps the new one. Returns the answer and the bytes read.
    fn typed(text: &str, safe: &mut usize, start: usize, at: usize, flavor: SqlFlavor) -> (bool, usize) {
        let from = if *safe <= start { *safe } else { 0 };
        let (is_word, next) = word_is_code(&text[from..at], start - from, flavor);
        *safe = from + next.unwrap_or(0);
        (is_word, at - from)
    }

    /// The reference: the whole text lexed from its top.
    fn is_word_in_whole(text: &str, start: usize, at: usize, flavor: SqlFlavor) -> bool {
        lex(text, 0..text.len(), flavor).iter().any(|token| token.kind == Tok::Word && token.start == start && token.end == at)
    }

    #[test]
    fn a_keyword_in_a_string_or_comment_that_began_on_an_earlier_line_is_not_a_word_of_code() {
        let text = "select 'one\nselect two\nselect' from t\n/* a\nwhere b\nand */ where x\n$$ do\nfrom $$ from y -- or\nfrom z\n";
        for flavor in [PG, SqlFlavor::Mysql, SqlFlavor::Mssql] {
            let mut safe = 0;
            let mut words = 0;
            for (at, _) in text.match_indices(' ') {
                let start = text[..at].rfind(|c: char| !(c.is_alphanumeric() || c == '_')).map_or(0, |at| at + 1);
                if start == at {
                    continue;
                }
                let (answer, _) = typed(text, &mut safe, start, at, flavor);
                assert_eq!(answer, is_word_in_whole(text, start, at, flavor), "{flavor:?}: {:?}", &text[start..at]);
                words += 1;
            }
            assert!(words > 8, "{words}");
        }
        // Spelled out: the `select` and `where` inside the string, the comment and the `$$` are not code.
        let mut safe = 0;
        let at = text.find("select two").unwrap() + 6;
        assert!(!typed(text, &mut safe, at - 6, at, PG).0, "inside a string of the line above");
        let at = text.find("where b").unwrap() + 5;
        assert!(!typed(text, &mut safe, at - 5, at, PG).0, "inside a block comment");
        let at = text.find("from $$").unwrap() + 4;
        assert!(!typed(text, &mut safe, at - 4, at, PG).0, "inside a dollar-quoted body");
        let at = text.find("where x").unwrap() + 5;
        assert!(typed(text, &mut safe, at - 5, at, PG).0, "code after the comment closed");
    }

    #[test]
    fn typing_in_a_long_script_reads_the_lines_since_the_last_word_not_the_script() {
        let mut text = String::new();
        for line in 0..20_000 {
            text += &format!("select a{line}, b from t{line} where c = 'x\ny' and d = 1;\n");
        }
        let mut safe = 0;
        let mut read = Vec::new();
        for _ in 0..50 {
            // Typing at the end: `where ` on a new line each time.
            text += "\nwhere";
            let (start, at) = (text.len() - 5, text.len());
            let (answer, bytes) = typed(&text, &mut safe, start, at, PG);
            assert!(answer);
            read.push(bytes);
            text += " x";
        }
        assert!(read[0] > 1_000_000, "the first read covers the script: {}", read[0]);
        assert!(read[1..].iter().all(|&bytes| bytes < 50), "later reads are the new lines only: {read:?}");
    }

    #[test]
    fn pasted_cells_become_an_in_list_quoted_by_type() {
        assert_eq!(in_list("a\nb\n3\n-4.5\n1e3\nnull\nTrue\n", PG).as_deref(), Some("('a', 'b', 3, -4.5, 1e3, null, TRUE)"));
        assert_eq!(in_list("1\t2\nx\ty\n", PG).as_deref(), Some("(1, 2, 'x', 'y')"), "a grid copy: rows and cells");
        assert_eq!(in_list("a, b ,3", PG).as_deref(), Some("('a', 'b', 3)"), "one line with commas");
        assert_eq!(in_list("Smith, John\nDoe, Jane", PG).as_deref(), Some("('Smith, John', 'Doe, Jane')"), "several lines keep their commas");
        assert_eq!(in_list("007\n+1\n1.\n0x1f\n0.5", PG).as_deref(), Some("('007', '+1', '1.', '0x1f', 0.5)"), "only plain numbers are bare");
        assert_eq!(in_list("'it''s'\n\"q\"", PG).as_deref(), Some("('it''s', 'q')"), "quoted cells are unquoted first");
        assert_eq!(in_list(" \n\n", PG), None);
    }

    #[test]
    fn the_quoting_follows_the_dialect() {
        assert_eq!(quote_string("it's", PG), "'it''s'");
        assert_eq!(quote_string("a\\b", PG), "'a\\b'", "a backslash is a character in PostgreSQL");
        assert_eq!(quote_string("a\\b", SqlFlavor::Mysql), "'a\\\\b'");
        assert_eq!(quote_string("a\\b", SqlFlavor::Clickhouse), "'a\\\\b'");
        assert_eq!(quote_string("tên", SqlFlavor::Mssql), "N'tên'");
        assert_eq!(quote_string("ten", SqlFlavor::Mssql), "'ten'");
        assert_eq!(in_list("a'b", SqlFlavor::Sqlite).as_deref(), Some("('a''b')"));
    }

    #[test]
    fn lines_and_comma_lists_convert_both_ways() {
        assert_eq!(apply(TextTool::LinesToList, "a\n b \n\nc\n", PG).as_deref(), Some("a, b, c"));
        assert_eq!(apply(TextTool::LinesToQuotedList, "a\nit's\n3", PG).as_deref(), Some("'a', 'it''s', '3'"));
        assert_eq!(apply(TextTool::ListToLines, "a, 'b, c', \"d\", 3", PG).as_deref(), Some("a\nb, c\nd\n3"));
        assert_eq!(apply(TextTool::ListToLines, "('x', 'it''s')", PG).as_deref(), Some("x\nit's"), "the parentheses of an IN list go");
        assert_eq!(apply(TextTool::ListToLines, "f(a, b), c", PG).as_deref(), Some("f(a, b)\nc"), "a comma inside parentheses does not split");
        assert_eq!(apply(TextTool::LinesToList, "  \n", PG), None);
    }

    #[test]
    fn the_naming_style_cycles_snake_camel_pascal() {
        assert_eq!(apply(TextTool::CycleNaming, "order_item_id", PG).as_deref(), Some("orderItemId"));
        assert_eq!(apply(TextTool::CycleNaming, "orderItemId", PG).as_deref(), Some("OrderItemId"));
        assert_eq!(apply(TextTool::CycleNaming, "OrderItemId", PG).as_deref(), Some("order_item_id"));
        assert_eq!(apply(TextTool::CycleNaming, "HTTPServerId", PG).as_deref(), Some("http_server_id"));
        assert_eq!(apply(TextTool::CycleNaming, "orders", PG).as_deref(), Some("Orders"), "one word: the next style that changes it");
        assert_eq!(apply(TextTool::CycleNaming, "ORDER_ID", PG).as_deref(), Some("orderId"));
        assert_eq!(apply(TextTool::CycleNaming, "a1_b2", PG).as_deref(), Some("a1B2"));
    }

    #[test]
    fn a_selection_of_several_identifiers_changes_the_names_and_keeps_the_keywords_and_strings() {
        assert_eq!(
            apply(TextTool::CycleNaming, "select user_id, 'a_b' from order_items", PG).as_deref(),
            Some("select userId, 'a_b' from orderItems")
        );
    }

    #[test]
    fn upper_lower_and_title_case_change_the_selection() {
        assert_eq!(apply(TextTool::Upper, "select 'a'", PG).as_deref(), Some("SELECT 'A'"));
        assert_eq!(apply(TextTool::Lower, "SELECT Ünï", PG).as_deref(), Some("select ünï"));
        assert_eq!(apply(TextTool::Title, "order_items of THE shop", PG).as_deref(), Some("Order_Items Of The Shop"));
        assert_eq!(apply(TextTool::Upper, "ABC", PG), None, "nothing changes");
    }

    #[test]
    fn keywords_are_recased_and_names_strings_and_comments_are_not() {
        let sql = "select a.order, status from Orders o where x = 'select from' -- where\n and y in (1) /* and */";
        assert_eq!(
            apply(TextTool::KeywordsUpper, sql, PG).as_deref(),
            Some("SELECT a.order, status FROM Orders o WHERE x = 'select from' -- where\n AND y IN (1) /* and */")
        );
        assert_eq!(
            apply(TextTool::KeywordsLower, "SELECT ID FROM T WHERE A IS NOT NULL ORDER BY ID", PG).as_deref(),
            Some("select ID from T where A is not null order by ID")
        );
        assert_eq!(apply(TextTool::KeywordsUpper, "SELECT 1", PG), None);
        assert_eq!(apply(TextTool::KeywordsUpper, "select top 1 x", SqlFlavor::Mssql).as_deref(), Some("SELECT TOP 1 x"));
        assert_eq!(apply(TextTool::KeywordsUpper, "select top from t", PG).as_deref(), Some("SELECT top FROM t"), "top is a name outside SQL Server");
    }

    #[test]
    fn compressing_puts_a_statement_on_one_line_and_keeps_comments_safe() {
        let sql = "select a,\n       b -- the b column\nfrom   t\nwhere x = 'a\n b' /* keep */\n  and y=1;\n";
        assert_eq!(
            apply(TextTool::CompressToOneLine, sql, PG).as_deref(),
            Some("select a, b /* the b column */ from t where x = 'a\n b' /* keep */ and y=1;")
        );
        assert_eq!(
            apply(TextTool::CompressDroppingComments, sql, PG).as_deref(),
            Some("select a, b from t where x = 'a\n b' /* keep */ and y=1;")
        );
        assert_eq!(
            apply(TextTool::CompressToOneLine, "select 1 -- done */ really\n", PG).as_deref(),
            Some("select 1 /* done * / really */")
        );
        assert_eq!(apply(TextTool::CompressToOneLine, "select 1", PG), None);
        assert_eq!(compress("select 1 # note\nfrom t", SqlFlavor::Mysql, false), "select 1 /* note */ from t");
        assert_eq!(compress("select 1 --\nfrom t", PG, false), "select 1 /**/ from t");
        assert_eq!(compress("/* a\n   b */ select 1", PG, false), "/* a b */ select 1");
    }

    #[test]
    fn blank_lines_go_unless_they_are_inside_a_string_or_a_comment() {
        let sql = "select 1;\n\n  \nselect 'a\n\nb';\n\n/* c\n\nd */\nselect 3\n";
        assert_eq!(apply(TextTool::DeleteEmptyLines, sql, PG).as_deref(), Some("select 1;\nselect 'a\n\nb';\n/* c\n\nd */\nselect 3\n"));
        assert_eq!(apply(TextTool::DeleteEmptyLines, "select 1\nfrom t", PG), None);
    }

    #[test]
    fn expand_star_is_not_a_text_function_and_every_tool_has_a_scope_and_words() {
        assert_eq!(apply(TextTool::ExpandStar, "select * from t", PG), None);
        for tool in TextTool::ALL {
            assert!(!tool.keywords().is_empty());
            let _ = tool.scope();
        }
        assert_eq!(TextTool::PasteAsInList.scope(), Scope::Clipboard);
    }
}
