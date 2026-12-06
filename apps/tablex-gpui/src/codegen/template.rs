//! The small template language of Generate Code (a subset of Mustache, with no escaping: the output is code).
//!
//! * `{{name}}`: the value of `name` (the innermost list item that has it, else the table's), nothing when there is none;
//! * `{{#name}} ... {{/name}}`: once for each item of the list `name`, or once when `name` is a non-empty text or true;
//! * `{{^name}} ... {{/name}}`: once when `name` is missing, empty, false or an empty list;
//! * `{{! a note }}`: nothing.
//!
//! A line that holds only a `{{#...}}`, `{{^...}}`, `{{/...}}` or `{{! ...}}` tag is removed whole, so a section does not leave
//! blank lines behind it. A `{{` that does not close is an error.

use std::collections::HashMap;

/// A value a template can read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Bool(bool),
    List(Vec<Context>),
}

/// The names a template can use at one level (the table, or one column).
pub type Context = HashMap<&'static str, Value>;

/// What is wrong with a template, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateError {
    /// 1-based.
    pub line: usize,
    pub message: String,
}

impl std::fmt::Display for TemplateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for TemplateError {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Text(String),
    Var(String),
    Section { name: String, inverted: bool, body: Vec<Node> },
}

enum Token<'a> {
    Text(&'a str),
    /// `(kind, name, line)`; kind is `'#'`, `'^'`, `'/'`, `'!'` or `' '` for a plain variable.
    Tag(char, &'a str, usize),
}

/// Cuts `source` into text and tags, applying the rule that a line of one block tag only is removed.
fn tokens(source: &str) -> Result<Vec<Token<'_>>, TemplateError> {
    let mut out = Vec::new();
    let mut rest = source;
    let mut line = 1usize;
    // Whether `rest` starts at the start of a line (after a tag with text behind it, it does not).
    let mut at_line_start = true;
    while let Some(open) = rest.find("{{") {
        let Some(length) = rest[open + 2..].find("}}") else {
            return Err(TemplateError { line: line + rest[..open].matches('\n').count(), message: "`{{` is never closed".into() });
        };
        let inner = rest[open + 2..open + 2 + length].trim();
        let (kind, name) = match inner.chars().next() {
            Some(first @ ('#' | '^' | '/' | '!')) => (first, inner[1..].trim()),
            _ => (' ', inner),
        };
        let tag_line = line + rest[..open].matches('\n').count();
        let end = open + 2 + length + 2;
        let mut before = &rest[..open];
        let mut after_start = end;
        let mut standalone = false;
        if kind != ' ' {
            // Standalone: only blanks before the tag on its line (back to the line start, or the start of the template) and only
            // blanks after it up to the end of the line (or of the template).
            let line_start = before.rfind('\n').map(|at| at + 1);
            let leading_blank = match line_start {
                Some(at) => before[at..].chars().all(|ch| ch == ' ' || ch == '\t'),
                None => at_line_start && before.chars().all(|ch| ch == ' ' || ch == '\t'),
            };
            let tail = &rest[end..];
            let line_end = tail.find('\n');
            let trailing_blank = tail[..line_end.unwrap_or(tail.len())].chars().all(|ch| ch == ' ' || ch == '\t' || ch == '\r');
            if leading_blank && trailing_blank {
                before = &before[..line_start.unwrap_or(0)];
                after_start = end + line_end.map_or(tail.len(), |at| at + 1);
                standalone = true;
            }
        }
        if !before.is_empty() {
            out.push(Token::Text(before));
        }
        out.push(Token::Tag(kind, name, tag_line));
        line += rest[..after_start].matches('\n').count();
        at_line_start = standalone;
        rest = &rest[after_start..];
    }
    if !rest.is_empty() {
        out.push(Token::Text(rest));
    }
    Ok(out)
}

fn parse_nodes(tokens: &mut std::vec::IntoIter<Token<'_>>, closing: Option<(&str, usize)>) -> Result<Vec<Node>, TemplateError> {
    let mut nodes = Vec::new();
    while let Some(token) = tokens.next() {
        match token {
            Token::Text(text) => nodes.push(Node::Text(text.to_owned())),
            Token::Tag('!', ..) => {}
            Token::Tag(' ', name, _) => nodes.push(Node::Var(name.to_owned())),
            Token::Tag(kind @ ('#' | '^'), name, line) => {
                if name.is_empty() {
                    return Err(TemplateError { line, message: "a section needs a name".into() });
                }
                let body = parse_nodes(tokens, Some((name, line)))?;
                nodes.push(Node::Section { name: name.to_owned(), inverted: kind == '^', body });
            }
            Token::Tag(_, name, line) => {
                return match closing {
                    Some((open, _)) if open == name => Ok(nodes),
                    Some((open, _)) => Err(TemplateError { line, message: format!("`{{{{/{name}}}}}` closes `{open}`, which is not the open section") }),
                    None => Err(TemplateError { line, message: format!("`{{{{/{name}}}}}` has no section to close") }),
                };
            }
        }
    }
    match closing {
        Some((name, line)) => Err(TemplateError { line, message: format!("the section `{name}` is never closed") }),
        None => Ok(nodes),
    }
}

/// A parsed template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template(Vec<Node>);

impl Template {
    pub fn parse(source: &str) -> Result<Self, TemplateError> {
        parse_nodes(&mut tokens(source)?.into_iter(), None).map(Self)
    }

    pub fn render(&self, context: &Context) -> String {
        let mut out = String::new();
        render_nodes(&self.0, &mut vec![context], &mut out);
        out
    }
}

fn lookup<'a>(stack: &[&'a Context], name: &str) -> Option<&'a Value> {
    stack.iter().rev().find_map(|context| context.get(name))
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None => false,
        Some(Value::Text(text)) => !text.is_empty(),
        Some(Value::Bool(flag)) => *flag,
        Some(Value::List(items)) => !items.is_empty(),
    }
}

fn render_nodes<'a>(nodes: &[Node], stack: &mut Vec<&'a Context>, out: &mut String) {
    for node in nodes {
        match node {
            Node::Text(text) => out.push_str(text),
            Node::Var(name) => match lookup(stack, name) {
                Some(Value::Text(text)) => out.push_str(text),
                Some(Value::Bool(flag)) => out.push_str(if *flag { "true" } else { "false" }),
                Some(Value::List(_)) | None => {}
            },
            Node::Section { name, inverted, body } => {
                let value = lookup(stack, name);
                if *inverted {
                    if !truthy(value) {
                        render_nodes(body, stack, out);
                    }
                } else if let Some(Value::List(items)) = value {
                    // The items live as long as the context the list came from (`'a`): pushing one is a borrow of it.
                    for item in items {
                        stack.push(item);
                        render_nodes(body, stack, out);
                        stack.pop();
                    }
                } else if truthy(value) {
                    render_nodes(body, stack, out);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Value {
        Value::Text(value.to_owned())
    }

    fn column(name: &str, last: bool) -> Context {
        Context::from([("name", text(name)), ("last", Value::Bool(last))])
    }

    fn render(source: &str, context: &Context) -> String {
        Template::parse(source).expect("a valid template").render(context)
    }

    #[test]
    fn a_variable_is_its_text_and_a_missing_one_is_nothing() {
        let context = Context::from([("table", text("orders")), ("flag", Value::Bool(true))]);
        assert_eq!(render("struct {{table}} {{ table }}{{missing}}|{{flag}}", &context), "struct orders orders|true");
    }

    #[test]
    fn a_list_section_repeats_and_an_item_sees_the_table_around_it() {
        let context = Context::from([("table", text("t")), ("columns", Value::List(vec![column("a", false), column("b", true)]))]);
        assert_eq!(render("{{#columns}}{{table}}.{{name}}{{^last}}, {{/last}}{{/columns}}", &context), "t.a, t.b");
    }

    #[test]
    fn a_text_or_a_flag_section_runs_once_and_an_inverted_one_when_it_is_empty() {
        let context = Context::from([("comment", text("hi")), ("none", text("")), ("on", Value::Bool(true)), ("off", Value::Bool(false)), ("empty", Value::List(Vec::new()))]);
        assert_eq!(render("{{#comment}}[{{comment}}]{{/comment}}{{#none}}x{{/none}}{{#on}}y{{/on}}{{#off}}z{{/off}}{{#empty}}w{{/empty}}", &context), "[hi]y");
        assert_eq!(render("{{^none}}a{{/none}}{{^off}}b{{/off}}{{^empty}}c{{/empty}}{{^missing}}d{{/missing}}{{^comment}}e{{/comment}}", &context), "abcd");
    }

    #[test]
    fn a_line_that_holds_only_a_block_tag_leaves_no_blank_line() {
        let context = Context::from([("columns", Value::List(vec![column("a", false), column("b", true)])), ("empty", Value::List(Vec::new()))]);
        assert_eq!(render("struct {\n{{#columns}}\n    {{name}},\n{{/columns}}\n}\n", &context), "struct {\n    a,\n    b,\n}\n");
        assert_eq!(render("a\n  {{#empty}}\nnever\n  {{/empty}}\nb", &context), "a\nb");
        assert_eq!(render("{{! a note }}\nx", &context), "x");
        // A tag with text on its line keeps the line.
        assert_eq!(render("a {{#columns}}{{name}}{{/columns}} b\n", &context), "a ab b\n");
    }

    #[test]
    fn a_variable_line_is_kept_even_when_it_is_alone() {
        let context = Context::from([("table", text("t"))]);
        assert_eq!(render("{{table}}\n{{table}}", &context), "t\nt");
    }

    #[test]
    fn nested_sections_and_windows_line_ends_work() {
        let context = Context::from([("columns", Value::List(vec![column("a", true)]))]);
        assert_eq!(render("{{#columns}}\r\n{{#last}}\r\nlast {{name}}\r\n{{/last}}\r\n{{/columns}}\r\n", &context), "last a\r\n");
    }

    #[test]
    fn a_template_that_does_not_close_is_refused_with_its_line() {
        assert_eq!(Template::parse("a\n{{#x}}\nb").unwrap_err(), TemplateError { line: 2, message: "the section `x` is never closed".into() });
        assert_eq!(Template::parse("{{/x}}").unwrap_err().message, "`{{/x}}` has no section to close");
        assert!(Template::parse("{{#a}}{{/b}}").unwrap_err().message.contains("closes `a`"));
        assert_eq!(Template::parse("x\ny {{table").unwrap_err(), TemplateError { line: 2, message: "`{{` is never closed".into() });
        assert!(Template::parse("{{#}}{{/}}").is_err());
        assert_eq!(TemplateError { line: 3, message: "m".into() }.to_string(), "line 3: m");
    }
}
