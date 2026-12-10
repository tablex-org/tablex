//! Firebird: the plan the driver's `describe_object` `{"kind": "plan", "sql": ..}` answers, as one row with the columns
//! `legacy` (the classic `PLAN (T NATURAL)` text), `explained` (the multi-line plan of Firebird 3 and later) and `truncated`
//! (`true` when the plan did not fit in the 64 KB the server sends).
//!
//! The explained plan is read as the server prints it: a header line (`Select Expression`, `Sub-query`) at column 0 per cursor, then
//! one `-> operation` line per node, four more spaces of indent per level. The classic text is read when the explained one is empty
//! (Firebird 2.5, or a statement that has none). Firebird gives no costs or row counts, so a node has an operation, the object
//! (table, index, procedure) it works on and the server's own remainder (join kind, sort key length, scan bounds).

use crate::plan::{Parsed, PlanNode, PlanRows, Tree};
use crate::ExplainError;

const NOTE_TRUNCATED: &str = "the plan is longer than the 64 KB the server sends: the end of it is missing";

pub(crate) fn parse(rows: &PlanRows) -> Result<(String, Parsed), ExplainError> {
    let cell = |name: &str| -> Option<&str> {
        let column = rows.columns.iter().position(|column| column.eq_ignore_ascii_case(name))?;
        rows.rows.first()?.get(column)?.as_deref().map(str::trim).filter(|text| !text.is_empty())
    };
    let truncated = cell("truncated").is_some_and(|text| text.eq_ignore_ascii_case("true") || text == "1");
    let (raw, nodes) = match (cell("explained"), cell("legacy")) {
        (Some(explained), _) => (explained, explained_nodes(explained)?),
        (None, Some(legacy)) => (legacy, legacy_nodes(legacy)?),
        (None, None) if truncated => return Err(ExplainError::UnexpectedShape("the plan is longer than the 64 KB the server sends, so none of it is here")),
        (None, None) => return Err(ExplainError::EmptyOutput),
    };
    if nodes.is_empty() {
        return Err(ExplainError::UnexpectedShape("the text is not a Firebird plan"));
    }
    let warnings = if truncated { vec![NOTE_TRUNCATED.to_owned()] } else { Vec::new() };
    Ok((raw.to_owned(), Parsed { nodes, warnings, ..Parsed::default() }))
}

// ---- the explained plan ---------------------------------------------------------------------------------

fn explained_nodes(text: &str) -> Result<Vec<PlanNode>, ExplainError> {
    let mut tree = Tree::default();
    // `(indent, node)` of the open ancestors.
    let mut open: Vec<(usize, usize)> = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let body = line.trim();
        let indent = line.len() - line.trim_start().len();
        let (content, is_node) = match body.strip_prefix("->") {
            Some(rest) => (rest.trim_start(), true),
            None => (body, false),
        };
        // An indented line with no arrow goes on the node before it.
        if !is_node && indent > 0 {
            if let Some(&(_, last)) = open.last() {
                let node = &mut tree.nodes[last];
                node.detail = Some(match node.detail.take() {
                    Some(detail) => format!("{detail} {content}"),
                    None => content.to_owned(),
                });
            }
            continue;
        }
        while open.last().is_some_and(|&(open_indent, _)| open_indent >= indent) {
            open.pop();
        }
        let parent = open.last().map(|&(_, node)| node);
        let index = tree.push(parent, explained_node(content))?;
        open.push((indent, index));
    }
    Ok(tree.nodes)
}

/// A word, or a name in double quotes.
enum Piece {
    Word(String),
    Name(String),
}

/// `Table "ORDERS" as "O" Access By ID`, `Index "IX" Range Scan (lower bound: 1/1)`, `Sort (record length: 12, key length: 8)`.
fn explained_node(text: &str) -> PlanNode {
    let mut pieces: Vec<Piece> = Vec::new();
    let mut word = String::new();
    let mut detail: Option<&str> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        match ch {
            '"' => {
                let mut name = String::new();
                // `""` inside a name is one quote.
                while let Some((_, inner)) = chars.next() {
                    if inner == '"' {
                        if chars.peek().is_some_and(|&(_, next)| next == '"') {
                            chars.next();
                            name.push('"');
                            continue;
                        }
                        break;
                    }
                    name.push(inner);
                }
                pieces.push(Piece::Name(name));
            }
            '(' => {
                detail = Some(text[at + 1..].trim_end().strip_suffix(')').unwrap_or(&text[at + 1..]).trim());
                break;
            }
            ch if ch.is_whitespace() => {
                if !word.is_empty() {
                    pieces.push(Piece::Word(std::mem::take(&mut word)));
                }
            }
            ch => word.push(ch),
        }
    }
    if !word.is_empty() {
        pieces.push(Piece::Word(word));
    }

    let (mut operation, mut object, mut alias) = (Vec::new(), None, None);
    let mut after_as = false;
    for piece in pieces {
        match piece {
            Piece::Word(word) if word.eq_ignore_ascii_case("as") && object.is_some() && alias.is_none() => after_as = true,
            Piece::Word(word) => {
                if std::mem::take(&mut after_as) {
                    operation.push("as".to_owned());
                }
                operation.push(word);
            }
            Piece::Name(name) if after_as => {
                alias = Some(name);
                after_as = false;
            }
            Piece::Name(name) if object.is_none() => object = Some(name),
            Piece::Name(name) => operation.push(format!("\"{name}\"")),
        }
    }
    let object = match (object, alias) {
        (Some(object), Some(alias)) if alias != object => Some(format!("{object} AS {alias}")),
        (object, _) => object,
    };
    let props = detail.map(properties).unwrap_or_default();
    PlanNode { operation: operation.join(" "), object, detail: detail.filter(|detail| !detail.is_empty()).map(str::to_owned), props, ..PlanNode::default() }
}

/// `record length: 116, key length: 12` -> the `name: value` pairs; a part with no colon (`full match`, `inner`) is not one.
fn properties(detail: &str) -> Vec<(String, String)> {
    detail
        .split(", ")
        .filter_map(|part| {
            let (name, value) = part.split_once(": ")?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect()
}

// ---- the classic plan -----------------------------------------------------------------------------------

/// How deep a classic plan may nest before it is read as plain text (a hostile reply must not overflow the stack).
const MAX_DEPTH: usize = 64;

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    Open,
    Close,
    Comma,
}

fn tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let flush = |word: &mut String, out: &mut Vec<Token>| {
        if !word.is_empty() {
            out.push(Token::Word(std::mem::take(word)));
        }
    };
    for ch in text.chars() {
        match ch {
            '"' => quoted = !quoted,
            _ if quoted => word.push(ch),
            '(' => {
                flush(&mut word, &mut out);
                out.push(Token::Open);
            }
            ')' => {
                flush(&mut word, &mut out);
                out.push(Token::Close);
            }
            ',' => {
                flush(&mut word, &mut out);
                out.push(Token::Comma);
            }
            ch if ch.is_whitespace() => flush(&mut word, &mut out),
            ch => word.push(ch),
        }
    }
    flush(&mut word, &mut out);
    out
}

struct Classic {
    tokens: Vec<Token>,
    at: usize,
    tree: Tree,
}

impl Classic {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn word_is(&self, wanted: &[&str]) -> bool {
        matches!(self.peek(), Some(Token::Word(word)) if wanted.iter().any(|w| word.eq_ignore_ascii_case(w)))
    }

    fn eat(&mut self, token: &Token) -> bool {
        let found = self.peek() == Some(token);
        self.at += usize::from(found);
        found
    }

    /// `a, b, c` up to the `)` that closes the list (not consumed).
    fn names(&mut self) -> String {
        let mut names = Vec::new();
        while let Some(Token::Word(word)) = self.peek() {
            names.push(word.clone());
            self.at += 1;
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        names.join(", ")
    }

    /// One plan item: `SORT (..)`, `JOIN (a, b)`, `T NATURAL`, `T INDEX (i, j)`, `T ORDER i`, or an item in parentheses.
    fn item(&mut self, parent: Option<usize>, depth: usize) -> Result<(), ()> {
        if depth > MAX_DEPTH {
            return Err(());
        }
        if self.eat(&Token::Open) {
            self.items(parent, depth + 1)?;
            return if self.eat(&Token::Close) { Ok(()) } else { Err(()) };
        }
        if self.word_is(&["SORT", "JOIN", "MERGE", "HASH"]) && self.tokens.get(self.at + 1) == Some(&Token::Open) {
            let Some(Token::Word(word)) = self.peek() else { return Err(()) };
            let operation = word.to_ascii_uppercase();
            self.at += 2;
            let index = self.tree.push(parent, PlanNode { operation, ..PlanNode::default() }).map_err(|_| ())?;
            self.items(Some(index), depth + 1)?;
            return if self.eat(&Token::Close) { Ok(()) } else { Err(()) };
        }
        // A relation: its name (an alias and a table make two words), then how it is read.
        let mut name = Vec::new();
        while let Some(Token::Word(word)) = self.peek() {
            if self.word_is(&["NATURAL", "INDEX", "ORDER"]) {
                break;
            }
            name.push(word.clone());
            self.at += 1;
        }
        let name = name.join(" ");
        let mut node = PlanNode { object: Some(name).filter(|name| !name.is_empty()), ..PlanNode::default() };
        if self.word_is(&["NATURAL"]) {
            self.at += 1;
            node.operation = "NATURAL".to_owned();
        } else if self.word_is(&["ORDER"]) {
            self.at += 1;
            node.operation = "ORDER".to_owned();
            node.detail = Some(self.names());
            if self.word_is(&["INDEX"]) {
                self.at += 1;
                if !self.eat(&Token::Open) {
                    return Err(());
                }
                let more = self.names();
                if !self.eat(&Token::Close) {
                    return Err(());
                }
                node.detail = Some(format!("{}; INDEX ({more})", node.detail.take().unwrap_or_default()));
            }
        } else if self.word_is(&["INDEX"]) {
            self.at += 1;
            node.operation = "INDEX".to_owned();
            if !self.eat(&Token::Open) {
                return Err(());
            }
            node.detail = Some(self.names());
            if !self.eat(&Token::Close) {
                return Err(());
            }
        } else {
            return Err(());
        }
        self.tree.push(parent, node).map_err(|_| ())?;
        Ok(())
    }

    /// `item, item, ...`
    fn items(&mut self, parent: Option<usize>, depth: usize) -> Result<(), ()> {
        loop {
            self.item(parent, depth)?;
            if !self.eat(&Token::Comma) {
                return Ok(());
            }
        }
    }
}

/// Every `PLAN ...` of the text is a root. A text this does not understand is one node holding it, never an error.
fn legacy_nodes(text: &str) -> Result<Vec<PlanNode>, ExplainError> {
    let mut classic = Classic { tokens: tokens(text), at: 0, tree: Tree::default() };
    let mut understood = classic.word_is(&["PLAN"]);
    while understood && classic.word_is(&["PLAN"]) {
        classic.at += 1;
        let root = classic.tree.push(None, PlanNode { operation: "PLAN".to_owned(), ..PlanNode::default() })?;
        understood = classic.items(Some(root), 0).is_ok();
    }
    if understood && classic.at == classic.tokens.len() {
        return Ok(classic.tree.nodes);
    }
    let mut tree = Tree::default();
    tree.push(None, PlanNode { operation: "PLAN".to_owned(), detail: Some(text.split_whitespace().collect::<Vec<_>>().join(" ")), ..PlanNode::default() })?;
    Ok(tree.nodes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExplainDialect, ExplainMode, Plan};

    fn rows(legacy: Option<&str>, explained: Option<&str>, truncated: bool) -> PlanRows {
        PlanRows {
            columns: ["legacy", "explained", "truncated"].map(String::from).to_vec(),
            rows: vec![vec![legacy.map(str::to_owned), explained.map(str::to_owned), Some(truncated.to_string())]],
        }
    }

    fn plan(rows: &PlanRows) -> Plan {
        Plan::parse(ExplainDialect::Firebird, ExplainMode::Estimate, rows).expect("plan")
    }

    fn shape(plan: &Plan) -> Vec<(u16, &str, Option<&str>)> {
        plan.nodes.iter().map(|node| (node.depth, node.operation.as_str(), node.object.as_deref())).collect()
    }

    const JOIN: &str = "\nSelect Expression\n    -> Sort (record length: 116, key length: 12)\n        -> Nested Loop Join (inner)\n            -> Table \"CUSTOMERS\" as \"C\" Full Scan\n            -> Filter\n                -> Table \"ORDERS\" as \"O\" Access By ID\n                    -> Bitmap\n                        -> Index \"RDB$FOREIGN3\" Range Scan (full match)\n";

    #[test]
    fn an_explained_plan_becomes_a_tree_of_operations_objects_and_the_servers_remainder() {
        let plan = plan(&rows(None, Some(JOIN), false));
        assert_eq!(
            shape(&plan),
            [
                (0, "Select Expression", None),
                (1, "Sort", None),
                (2, "Nested Loop Join", None),
                (3, "Table Full Scan", Some("CUSTOMERS AS C")),
                (3, "Filter", None),
                (4, "Table Access By ID", Some("ORDERS AS O")),
                (5, "Bitmap", None),
                (6, "Index Range Scan", Some("RDB$FOREIGN3")),
            ]
        );
        let sort = &plan.nodes[1];
        assert_eq!(sort.detail.as_deref(), Some("record length: 116, key length: 12"));
        assert_eq!(sort.props, [("record length".to_owned(), "116".to_owned()), ("key length".to_owned(), "12".to_owned())]);
        assert_eq!(plan.nodes[2].detail.as_deref(), Some("inner"));
        assert_eq!(plan.nodes[7].detail.as_deref(), Some("full match"));
        assert!(plan.nodes.iter().all(|node| node.total_cost.is_none() && node.est_rows.is_none()));
        assert!(plan.warnings.is_empty() && plan.raw.starts_with("Select Expression"));
    }

    #[test]
    fn each_cursor_of_a_statement_is_a_root_and_a_quoted_name_keeps_its_spaces_and_quotes() {
        let text = "Select Expression\n    -> Filter\n        -> Table \"X ORDERS\" Access By ID\nSub-query\n    -> Table \"A\"\"B\" Full Scan\n";
        let plan = plan(&rows(None, Some(text), false));
        assert_eq!(
            shape(&plan),
            [(0, "Select Expression", None), (1, "Filter", None), (2, "Table Access By ID", Some("X ORDERS")), (0, "Sub-query", None), (1, "Table Full Scan", Some("A\"B"))]
        );
        assert_eq!(plan.nodes[3].parent, None);
    }

    #[test]
    fn a_line_without_an_arrow_goes_on_the_node_before_it() {
        let plan = plan(&rows(None, Some("Select Expression\n    -> Filter\n        (a > b)\n"), false));
        assert_eq!(plan.nodes[1].detail.as_deref(), Some("(a > b)"));
    }

    #[test]
    fn the_classic_plan_is_read_when_the_explained_one_is_missing() {
        let legacy = "PLAN SORT (SORT (JOIN (C NATURAL, O INDEX (RDB$FOREIGN3, IX_ORDERS_PLACED))))\nPLAN (X ORDERS ORDER RDB$FOREIGN3)";
        let plan = plan(&rows(Some(legacy), None, false));
        let detail = |at: usize| plan.nodes[at].detail.as_deref();
        assert_eq!(
            shape(&plan),
            [
                (0, "PLAN", None),
                (1, "SORT", None),
                (2, "SORT", None),
                (3, "JOIN", None),
                (4, "NATURAL", Some("C")),
                (4, "INDEX", Some("O")),
                (0, "PLAN", None),
                (1, "ORDER", Some("X ORDERS")),
            ]
        );
        assert_eq!((detail(5), detail(7)), (Some("RDB$FOREIGN3, IX_ORDERS_PLACED"), Some("RDB$FOREIGN3")));
        // An empty explained cell is none: the same result.
        assert_eq!(shape(&Plan::parse(ExplainDialect::Firebird, ExplainMode::Estimate, &rows(Some(legacy), Some("  "), false)).unwrap()), shape(&plan));
        let two = super::legacy_nodes("PLAN SORT (CUSTOMERS NATURAL, ORDERS NATURAL)").unwrap();
        assert_eq!(two.len(), 4);
        let order_index = super::legacy_nodes("PLAN (T ORDER IX INDEX (J, K))").unwrap();
        assert_eq!(order_index[1].detail.as_deref(), Some("IX; INDEX (J, K)"));
    }

    #[test]
    fn a_classic_text_that_is_not_understood_is_one_node_and_a_deep_one_does_not_overflow() {
        let odd = super::legacy_nodes("PLAN (T WEIRD)").unwrap();
        assert_eq!((odd.len(), odd[0].operation.as_str(), odd[0].detail.as_deref()), (1, "PLAN", Some("PLAN (T WEIRD)")));
        let deep = format!("PLAN {}T NATURAL{}", "SORT (".repeat(10_000), ")".repeat(10_000));
        assert_eq!(super::legacy_nodes(&deep).unwrap().len(), 1);
    }

    #[test]
    fn a_truncated_plan_says_so_and_an_empty_answer_is_an_error() {
        let plan = plan(&rows(None, Some(JOIN), true));
        assert_eq!(plan.warnings, [NOTE_TRUNCATED]);
        let parse = |rows: &PlanRows| Plan::parse(ExplainDialect::Firebird, ExplainMode::Estimate, rows);
        assert_eq!(parse(&rows(None, None, false)), Err(ExplainError::EmptyOutput));
        assert!(matches!(parse(&rows(Some(""), Some(" "), true)), Err(ExplainError::UnexpectedShape(_))));
        assert!(matches!(parse(&rows(None, Some("nothing like a plan"), false)), Ok(plan) if plan.nodes.len() == 1));
        assert_eq!(parse(&PlanRows::default()), Err(ExplainError::EmptyOutput));
    }
}
