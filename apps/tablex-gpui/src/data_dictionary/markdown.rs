//! A dictionary as GitHub-flavoured Markdown: a header, a contents list, and a section per object whose anchor (`obj-N`) is an explicit
//! `<a id>`, so the links work wherever the file is shown. Names, types and defaults sit in code spans; every other text is escaped
//! (a comment may hold anything: `|`, a backtick, a line break, `<script>`).

use std::fmt::Write;

use super::model::{grouped, list, DictObject, Dictionary, ObjectKind};

pub(super) fn render(dictionary: &Dictionary) -> String {
    let labels = &dictionary.labels;
    let mut out = String::with_capacity(512 + dictionary.objects.len() * 1024);
    let _ = writeln!(out, "# {}\n", text(&dictionary.heading()));
    let _ = writeln!(out, "- **{}:** {}", text(&labels.connection), text(&dictionary.connection));
    let _ = writeln!(out, "- **{}:** {}", text(&labels.scope), text(&dictionary.scope));
    let _ = writeln!(out, "- **{}:** {}", text(&labels.generated), text(&dictionary.generated));
    let _ = writeln!(out, "- {}\n", text(&dictionary.tool));
    if dictionary.objects.is_empty() {
        let _ = writeln!(out, "{}", text(&labels.empty));
        return out;
    }
    let _ = writeln!(out, "## {}\n", text(&labels.contents));
    for (index, object) in dictionary.objects.iter().enumerate() {
        let _ = writeln!(out, "- [{}](#obj-{}) ({})", code(&object.name), index + 1, text(labels.kind(object.kind)));
    }
    out.push('\n');
    for (index, object) in dictionary.objects.iter().enumerate() {
        object_section(&mut out, dictionary, index, object);
    }
    out
}

fn object_section(out: &mut String, dictionary: &Dictionary, index: usize, object: &DictObject) {
    let labels = &dictionary.labels;
    let _ = writeln!(out, "<a id=\"obj-{}\"></a>\n\n## {}\n", index + 1, code(&object.name));
    let mut facts = vec![format!("*{}*", text(labels.kind(object.kind)))];
    if let Some(rows) = object.rows {
        facts.push(format!("{}: ~{}", text(&labels.rows), grouped(rows)));
    }
    let _ = writeln!(out, "{}\n", facts.join(" \u{b7} "));
    if let Some(comment) = object.comment.as_deref().filter(|comment| !comment.trim().is_empty()) {
        let _ = writeln!(out, "> {}\n", text(comment));
    }
    if let Some(note) = &object.note {
        let _ = writeln!(out, "*{}*\n", text(note));
    }
    if let Some(error) = &object.error {
        let _ = writeln!(out, "**{}:** {}\n", text(&labels.error), text(error));
        return;
    }
    if !object.columns.is_empty() {
        let _ = writeln!(out, "**{}**\n", text(&labels.columns));
        let header = [&labels.number, &labels.name, &labels.data_type, &labels.nullable, &labels.default, &labels.primary_key, &labels.comment];
        row(out, header.iter().map(|label| text(label)));
        let _ = writeln!(out, "|--:|---|---|---|---|---|---|");
        for (position, column) in object.columns.iter().enumerate() {
            row(
                out,
                [
                    (position + 1).to_string(),
                    code(&column.name),
                    code(&column.data_type),
                    text(labels.yes_no(column.nullable)),
                    column.default.as_deref().map(code).unwrap_or_default(),
                    text(if column.primary_key { &labels.yes } else { "" }),
                    column.comment.as_deref().map(text).unwrap_or_default(),
                ],
            );
        }
        out.push('\n');
    }
    if !object.keys.is_empty() {
        let _ = writeln!(out, "**{}**\n", text(&labels.keys));
        for key in &object.keys {
            let name = if key.name.is_empty() { String::new() } else { format!(" {}", code(&key.name)) };
            let _ = writeln!(out, "- {}{name}: {}", text(labels.key(key.kind)), code(&list(&key.columns)));
        }
        out.push('\n');
    }
    if !object.foreign_keys.is_empty() {
        let _ = writeln!(out, "**{}**\n", text(&labels.foreign_keys));
        for key in &object.foreign_keys {
            let mut line = format!("- {}: {} \u{2192} {}({})", code(&key.name), code(&list(&key.columns)), code(&key.parent), code(&list(&key.parent_columns)));
            for (label, action) in [(&labels.on_delete, &key.on_delete), (&labels.on_update, &key.on_update)] {
                if let Some(action) = action {
                    let _ = write!(line, " \u{b7} {} {}", text(label), text(action));
                }
            }
            let _ = writeln!(out, "{line}");
        }
        out.push('\n');
    }
    if !object.indexes.is_empty() {
        let _ = writeln!(out, "**{}**\n", text(&labels.indexes));
        row(out, [&labels.name, &labels.columns, &labels.unique, &labels.method].into_iter().map(|label| text(label)));
        let _ = writeln!(out, "|---|---|---|---|");
        for index in &object.indexes {
            row(out, [code(&index.name), code(&list(&index.columns)), text(labels.yes_no(index.unique)), index.method.as_deref().map(code).unwrap_or_default()]);
        }
        out.push('\n');
    }
    if let Some(definition) = &object.definition {
        let _ = writeln!(out, "**{}**\n", text(labels.definition_of(object.kind)));
        let language = match object.kind {
            ObjectKind::Collection => "json",
            _ => "sql",
        };
        // A fence longer than any run of backticks in the text, so the text cannot close it.
        let fence = "`".repeat(longest_run(definition, '`').max(2) + 1);
        let _ = writeln!(out, "{fence}{language}\n{}\n{fence}\n", definition.trim_end());
    }
}

/// One row of a table: a `|` in a cell would end it, so it is escaped.
fn row<S: AsRef<str>>(out: &mut String, cells: impl IntoIterator<Item = S>) {
    out.push('|');
    for cell in cells {
        let _ = write!(out, " {} |", cell.as_ref().replace('|', "\\|"));
    }
    out.push('\n');
}

/// `text` as plain text in Markdown: what could be syntax is escaped, a line break is `<br>`.
pub(super) fn text(text: &str) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    let mut at_start = true;
    for (at, &ch) in chars.iter().enumerate() {
        match ch {
            '\r' => {}
            '\n' => {
                out.push_str("<br>");
                at_start = true;
                continue;
            }
            // An underscore inside a word (`user_id`) is no emphasis in GFM: it stays as it is.
            '_' if at > 0 && chars.get(at + 1).is_some_and(|next| next.is_alphanumeric()) && chars[at - 1].is_alphanumeric() => out.push(ch),
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '#' | '~' => {
                out.push('\\');
                out.push(ch);
            }
            '-' | '+' | '=' if at_start => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
        at_start = false;
    }
    out
}

/// `text` as a code span (the line breaks of it are spaces: a span is one line).
pub(super) fn code(text: &str) -> String {
    let flat: String = text.chars().map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch }).collect();
    let fence = "`".repeat(longest_run(&flat, '`') + 1);
    // A span that starts or ends with a backtick (or is all spaces) is padded, as the spec says.
    let pad = if flat.starts_with('`') || flat.ends_with('`') { " " } else { "" };
    format!("{fence}{pad}{flat}{pad}{fence}")
}

fn longest_run(text: &str, target: char) -> usize {
    let (mut longest, mut run) = (0, 0);
    for ch in text.chars() {
        run = if ch == target { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    longest
}
