//! Generate Code: a table or view written as a type of a programming language (a Rust struct, a Go struct, a TypeScript interface, a
//! Python dataclass or pydantic model, a Java record, a C# record, a Kotlin data class) from the columns the driver describes.
//!
//! * `types`: the column types of every SQL server read into a few kinds, and what each language writes for a kind (with the
//!   nullability: `Option<T>`, `*T`, `T | null`, `Optional[T]`, `T?`);
//! * `names`: the style of the field names (the language's own, as the database has them, snake, camel, Pascal) and the escape of reserved words;
//! * `template`: the template language; `defaults`: the templates tablex ships (the app keeps the ones the user edited, in its own
//!   `store`; the MCP server's `generate_code` uses the shipped ones).
//!
//! Nothing here knows GPUI or a connection (the app and the MCP server both use it): [`render`] takes the table, the server's kind and a template, and returns text.

mod defaults;
mod names;
mod template;
mod types;

pub use defaults::template_for;
pub use names::Naming;
pub use template::{Context, Template, TemplateError, Value};

use crate::ports::ConnectionKind;

/// The names on the wire are [`Language::id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Language {
    #[serde(rename = "rust")]
    Rust,
    #[serde(rename = "go")]
    Go,
    #[serde(rename = "typescript")]
    TypeScript,
    #[serde(rename = "python_dataclass")]
    PythonDataclass,
    #[serde(rename = "python_pydantic")]
    PythonPydantic,
    #[serde(rename = "java")]
    Java,
    #[serde(rename = "csharp")]
    CSharp,
    #[serde(rename = "kotlin")]
    Kotlin,
}

impl Language {
    pub const ALL: [Self; 8] = [Self::Rust, Self::Go, Self::TypeScript, Self::PythonDataclass, Self::PythonPydantic, Self::Java, Self::CSharp, Self::Kotlin];

    /// The key of the language in the user's template file.
    pub fn id(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Go => "go",
            Self::TypeScript => "typescript",
            Self::PythonDataclass => "python_dataclass",
            Self::PythonPydantic => "python_pydantic",
            Self::Java => "java",
            Self::CSharp => "csharp",
            Self::Kotlin => "kotlin",
        }
    }

    /// What the menu says (the names of the languages and libraries are not translated).
    pub fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust (serde)",
            Self::Go => "Go (db tags)",
            Self::TypeScript => "TypeScript",
            Self::PythonDataclass => "Python (dataclass)",
            Self::PythonPydantic => "Python (pydantic)",
            Self::Java => "Java (record)",
            Self::CSharp => "C# (record)",
            Self::Kotlin => "Kotlin (data class)",
        }
    }

    /// The extension of the file Save writes.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Rust => "rs",
            Self::Go => "go",
            Self::TypeScript => "ts",
            Self::PythonDataclass | Self::PythonPydantic => "py",
            Self::Java => "java",
            Self::CSharp => "cs",
            Self::Kotlin => "kt",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|language| language.id() == id)
    }

    /// Words that cannot be a field name as they are.
    fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &[
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while", "abstract", "become", "box", "do", "final", "macro", "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
            ],
            Self::Go => &["break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "for", "func", "go", "goto", "if", "import", "interface", "map", "package", "range", "return", "select", "struct", "switch", "type", "var"],
            // A property name may be any word.
            Self::TypeScript => &[],
            Self::PythonDataclass | Self::PythonPydantic => &[
                "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
            ],
            Self::Java => &[
                "abstract", "assert", "boolean", "break", "byte", "case", "catch", "char", "class", "const", "continue", "default", "do", "double", "else", "enum", "extends", "final", "finally", "float", "for", "goto", "if", "implements", "import", "instanceof", "int", "interface", "long", "native", "new", "package", "private", "protected", "public", "return", "short", "static", "strictfp", "super", "switch", "synchronized", "this", "throw", "throws", "transient", "try", "void", "volatile", "while", "true", "false", "null", "var", "record",
            ],
            Self::CSharp => &[
                "abstract", "as", "base", "bool", "break", "byte", "case", "catch", "char", "checked", "class", "const", "continue", "decimal", "default", "delegate", "do", "double", "else", "enum", "event", "explicit", "extern", "false", "finally", "fixed", "float", "for", "foreach", "goto", "if", "implicit", "in", "int", "interface", "internal", "is", "lock", "long", "namespace", "new", "null", "object", "operator", "out", "override", "params", "private", "protected", "public", "readonly", "ref", "return", "sbyte", "sealed", "short", "sizeof", "stackalloc", "static", "string", "struct", "switch", "this", "throw", "true", "try", "typeof", "uint", "ulong", "unchecked", "unsafe", "ushort", "using", "virtual", "void", "volatile", "while",
            ],
            Self::Kotlin => &["as", "break", "class", "continue", "do", "else", "false", "for", "fun", "if", "in", "interface", "is", "null", "object", "package", "return", "super", "this", "throw", "true", "try", "typealias", "typeof", "val", "var", "when", "while"],
        }
    }
}

/// A table or view to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub comment: Option<String>,
    pub columns: Vec<Column>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub comment: Option<String>,
}

/// A comment on one line that cannot end a block comment.
fn one_line(comment: Option<&str>) -> String {
    comment.map(|comment| comment.split_whitespace().collect::<Vec<_>>().join(" ").replace("*/", "* /")).unwrap_or_default()
}

/// `base`, or `base_2`, `base_3`, ... when `taken` has it (two columns can write the same field name).
fn unique(base: String, taken: &mut Vec<String>) -> String {
    let name = if taken.contains(&base) { (2..).map(|n| format!("{base}_{n}")).find(|candidate| !taken.contains(candidate)).unwrap_or_else(|| base.clone()) } else { base };
    taken.push(name.clone());
    name
}

/// The import lines the types need, as the template writes them after its own `import` / `using` word (Python: whole lines).
fn import_lines(language: Language, mut wanted: Vec<(&'static str, &'static str)>) -> Vec<String> {
    match language {
        Language::PythonDataclass => wanted.push(("dataclasses", "dataclass")),
        Language::PythonPydantic => wanted.push(("pydantic", "BaseModel")),
        _ => {}
    }
    let mut lines: Vec<String> = if matches!(language, Language::PythonDataclass | Language::PythonPydantic) {
        let mut modules: std::collections::BTreeMap<&str, std::collections::BTreeSet<&str>> = std::collections::BTreeMap::new();
        for (module, name) in wanted {
            modules.entry(module).or_default().insert(name);
        }
        modules.into_iter().map(|(module, names)| format!("from {module} import {}", names.into_iter().collect::<Vec<_>>().join(", "))).collect()
    } else {
        wanted.into_iter().map(|(_, path)| path.to_owned()).collect()
    };
    lines.sort();
    lines.dedup();
    lines
}

/// The name of the type made for the table `table`.
pub fn type_name_of(language: Language, table: &str) -> String {
    names::type_name(language, table)
}

/// The names a template can use for `table` on a server of `server`, written for `language`.
///
/// Table: `table`, `schema`, `type_name`, `table_snake`, `table_camel`, `table_pascal`, `comment`, `imports` (each `name`),
/// `has_imports`, `columns`. Column: `name` (the field), `column` (the name in the database), `type`, `base_type` (without the
/// nullability), `comment`, `nullable`, `primary_key`, `renamed` (the field is not spelled like the column), `first`, `last`, `index`.
pub fn context(table: &Table, server: ConnectionKind, language: Language, naming: Naming) -> Context {
    let mut taken = Vec::new();
    let mut imports = Vec::new();
    let count = table.columns.len();
    let columns: Vec<Context> = table
        .columns
        .iter()
        .enumerate()
        .map(|(at, column)| {
            let nullable = column.nullable || types::wrapped_nullable(&column.data_type);
            let mapped = types::map(language, &types::classify(&column.data_type, server), nullable);
            imports.extend(mapped.imports);
            let name = unique(names::field(language, naming, &column.name), &mut taken);
            Context::from([
                ("renamed", Value::Bool(name != column.name)),
                ("name", Value::Text(name)),
                ("column", Value::Text(column.name.clone())),
                ("type", Value::Text(mapped.text)),
                ("base_type", Value::Text(mapped.base)),
                ("comment", Value::Text(one_line(column.comment.as_deref()))),
                ("nullable", Value::Bool(nullable)),
                ("primary_key", Value::Bool(column.primary_key)),
                ("first", Value::Bool(at == 0)),
                ("last", Value::Bool(at + 1 == count)),
                ("index", Value::Text((at + 1).to_string())),
            ])
        })
        .collect();
    let imports: Vec<Context> = import_lines(language, imports).into_iter().map(|line| Context::from([("name", Value::Text(line))])).collect();
    Context::from([
        ("table", Value::Text(table.name.clone())),
        ("schema", Value::Text(table.schema.clone())),
        ("type_name", Value::Text(names::type_name(language, &table.name))),
        ("table_snake", Value::Text(names::snake(&table.name))),
        ("table_camel", Value::Text(names::camel(&table.name))),
        ("table_pascal", Value::Text(names::pascal(&table.name))),
        ("comment", Value::Text(one_line(table.comment.as_deref()))),
        ("has_imports", Value::Bool(!imports.is_empty())),
        ("imports", Value::List(imports)),
        ("columns", Value::List(columns)),
    ])
}

/// `table` written with `source` as the template.
pub fn render(table: &Table, server: ConnectionKind, language: Language, naming: Naming, source: &str) -> Result<String, TemplateError> {
    Ok(Template::parse(source)?.render(&context(table, server, language, naming)))
}

#[cfg(test)]
mod tests;
