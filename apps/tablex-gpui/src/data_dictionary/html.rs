//! A dictionary as one HTML file: inline CSS, light or dark by the reader's setting, a sticky contents column, a `<details>` for a
//! definition, and no script (the page also says so to the browser, through a content security policy that allows nothing but its own
//! style). Every text is escaped.

use std::fmt::Write;

use super::model::{grouped, list, DictObject, Dictionary};

const STYLE: &str = "\
:root{color-scheme:light dark;--bg:#fff;--fg:#1f2328;--muted:#656d76;--line:#d0d7de;--head:#f6f8fa;--accent:#0969da;--code:#f6f8fa}\
@media (prefers-color-scheme:dark){:root{--bg:#0d1117;--fg:#e6edf3;--muted:#8d96a0;--line:#30363d;--head:#161b22;--accent:#4493f8;--code:#161b22}}\
*{box-sizing:border-box}\
body{margin:0;background:var(--bg);color:var(--fg);font:14px/1.5 system-ui,-apple-system,'Segoe UI',sans-serif;display:flex;align-items:flex-start}\
nav{position:sticky;top:0;flex:0 0 260px;max-height:100vh;overflow:auto;padding:16px;border-right:1px solid var(--line)}\
nav h2{font-size:13px;margin:0 0 8px;text-transform:uppercase;letter-spacing:.04em;color:var(--muted)}\
nav ul{list-style:none;margin:0;padding:0}nav li{margin:2px 0;overflow-wrap:anywhere}\
a{color:var(--accent);text-decoration:none}a:hover{text-decoration:underline}\
main{flex:1;min-width:0;padding:16px 32px 64px;max-width:1100px}\
h1{font-size:24px;margin:8px 0 12px}h2{font-size:18px;margin:32px 0 4px;padding-top:8px;border-top:1px solid var(--line)}h3{font-size:13px;margin:16px 0 6px;color:var(--muted)}\
dl.meta{display:grid;grid-template-columns:max-content 1fr;gap:2px 12px;margin:0}dl.meta dt{color:var(--muted)}dl.meta dd{margin:0}\
.facts{color:var(--muted);margin:0 0 6px}.comment{margin:6px 0;padding:4px 12px;border-left:3px solid var(--line)}.error{color:#cf222e}\
table{border-collapse:collapse;width:100%;margin:4px 0}th,td{border:1px solid var(--line);padding:4px 8px;text-align:left;vertical-align:top}th{background:var(--head)}\
td.n{text-align:right;color:var(--muted)}\
code,pre{font:12.5px/1.45 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}code{background:var(--code);padding:1px 4px;border-radius:4px}\
pre{background:var(--code);padding:12px;overflow:auto;border-radius:6px}pre code{background:none;padding:0}\
summary{cursor:pointer;color:var(--muted);margin:16px 0 6px}\
@media (max-width:800px){body{display:block}nav{position:static;max-height:none;border-right:0;border-bottom:1px solid var(--line)}}";

pub(super) fn render(dictionary: &Dictionary) -> String {
    let labels = &dictionary.labels;
    let mut out = String::with_capacity(4096 + dictionary.objects.len() * 2048);
    let _ = write!(
        out,
        "<!doctype html>\n<html lang=\"{}\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\n<title>{}</title>\n<style>{STYLE}</style>\n</head>\n<body>\n",
        escape(&labels.lang),
        escape(&dictionary.heading()),
    );
    let _ = writeln!(out, "<nav>\n<h2>{}</h2>\n<ul>", escape(&labels.contents));
    for (index, object) in dictionary.objects.iter().enumerate() {
        let _ = writeln!(out, "<li><a href=\"#obj-{}\">{}</a></li>", index + 1, escape(&object.name));
    }
    out.push_str("</ul>\n</nav>\n<main>\n");
    let _ = writeln!(out, "<h1>{}</h1>", escape(&dictionary.heading()));
    let _ = writeln!(
        out,
        "<dl class=\"meta\"><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd><dt>{}</dt><dd>{}</dd></dl>\n<p class=\"facts\">{}</p>",
        escape(&labels.connection),
        escape(&dictionary.connection),
        escape(&labels.scope),
        escape(&dictionary.scope),
        escape(&labels.generated),
        escape(&dictionary.generated),
        escape(&dictionary.tool),
    );
    if dictionary.objects.is_empty() {
        let _ = writeln!(out, "<p>{}</p>", escape(&labels.empty));
    }
    for (index, object) in dictionary.objects.iter().enumerate() {
        object_section(&mut out, dictionary, index, object);
    }
    out.push_str("</main>\n</body>\n</html>\n");
    out
}

fn object_section(out: &mut String, dictionary: &Dictionary, index: usize, object: &DictObject) {
    let labels = &dictionary.labels;
    let _ = writeln!(out, "<section id=\"obj-{}\">\n<h2>{}</h2>", index + 1, escape(&object.name));
    let mut facts = escape(labels.kind(object.kind));
    if let Some(rows) = object.rows {
        let _ = write!(facts, " \u{b7} {}: ~{}", escape(&labels.rows), grouped(rows));
    }
    let _ = writeln!(out, "<p class=\"facts\">{facts}</p>");
    if let Some(comment) = object.comment.as_deref().filter(|comment| !comment.trim().is_empty()) {
        let _ = writeln!(out, "<p class=\"comment\">{}</p>", multiline(comment));
    }
    if let Some(note) = &object.note {
        let _ = writeln!(out, "<p class=\"facts\"><em>{}</em></p>", escape(note));
    }
    if let Some(error) = &object.error {
        let _ = writeln!(out, "<p class=\"error\"><strong>{}:</strong> {}</p>\n</section>", escape(&labels.error), escape(error));
        return;
    }
    if !object.columns.is_empty() {
        let _ = writeln!(out, "<h3>{}</h3>", escape(&labels.columns));
        header(out, [&labels.number, &labels.name, &labels.data_type, &labels.nullable, &labels.default, &labels.primary_key, &labels.comment]);
        for (position, column) in object.columns.iter().enumerate() {
            let _ = writeln!(
                out,
                "<tr><td class=\"n\">{}</td><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                position + 1,
                escape(&column.name),
                escape(&column.data_type),
                escape(labels.yes_no(column.nullable)),
                column.default.as_deref().map(|default| format!("<code>{}</code>", escape(default))).unwrap_or_default(),
                if column.primary_key { escape(&labels.yes) } else { String::new() },
                column.comment.as_deref().map(multiline).unwrap_or_default(),
            );
        }
        out.push_str("</tbody></table>\n");
    }
    if !object.keys.is_empty() {
        let _ = writeln!(out, "<h3>{}</h3>\n<ul>", escape(&labels.keys));
        for key in &object.keys {
            let name = if key.name.is_empty() { String::new() } else { format!(" <code>{}</code>", escape(&key.name)) };
            let _ = writeln!(out, "<li>{}{name}: <code>{}</code></li>", escape(labels.key(key.kind)), escape(&list(&key.columns)));
        }
        out.push_str("</ul>\n");
    }
    if !object.foreign_keys.is_empty() {
        let _ = writeln!(out, "<h3>{}</h3>\n<ul>", escape(&labels.foreign_keys));
        for key in &object.foreign_keys {
            let mut line = format!(
                "<code>{}</code>: <code>{}</code> \u{2192} <code>{}</code>(<code>{}</code>)",
                escape(&key.name),
                escape(&list(&key.columns)),
                escape(&key.parent),
                escape(&list(&key.parent_columns))
            );
            for (label, action) in [(&labels.on_delete, &key.on_delete), (&labels.on_update, &key.on_update)] {
                if let Some(action) = action {
                    let _ = write!(line, " \u{b7} {} {}", escape(label), escape(action));
                }
            }
            let _ = writeln!(out, "<li>{line}</li>");
        }
        out.push_str("</ul>\n");
    }
    if !object.indexes.is_empty() {
        let _ = writeln!(out, "<h3>{}</h3>", escape(&labels.indexes));
        header(out, [&labels.name, &labels.columns, &labels.unique, &labels.method]);
        for index in &object.indexes {
            let _ = writeln!(
                out,
                "<tr><td><code>{}</code></td><td><code>{}</code></td><td>{}</td><td>{}</td></tr>",
                escape(&index.name),
                escape(&list(&index.columns)),
                escape(labels.yes_no(index.unique)),
                index.method.as_deref().map(|method| format!("<code>{}</code>", escape(method))).unwrap_or_default(),
            );
        }
        out.push_str("</tbody></table>\n");
    }
    if let Some(definition) = &object.definition {
        let _ = writeln!(out, "<details>\n<summary>{}</summary>\n<pre><code>{}</code></pre>\n</details>", escape(labels.definition_of(object.kind)), escape(definition.trim_end()));
    }
    out.push_str("</section>\n");
}

fn header<S: AsRef<str>, const N: usize>(out: &mut String, labels: [S; N]) {
    out.push_str("<table>\n<thead><tr>");
    for label in labels {
        let _ = write!(out, "<th>{}</th>", escape(label.as_ref()));
    }
    out.push_str("</tr></thead>\n<tbody>\n");
}

/// A comment: escaped, its line breaks kept.
fn multiline(text: &str) -> String {
    escape(text.trim()).replace("\r\n", "\n").replace('\n', "<br>")
}

pub(super) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}
