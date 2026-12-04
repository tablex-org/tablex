//! What a data dictionary says, and the headings it says it with.

/// The file format of a dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Markdown,
    Html,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Html => "html",
        }
    }

    /// The whole file, written as text.
    pub fn render(self, dictionary: &Dictionary) -> String {
        match self {
            Self::Markdown => super::markdown::render(dictionary),
            Self::Html => super::html::render(dictionary),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Table,
    View,
    MaterializedView,
    Collection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Primary,
    Unique,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictKey {
    pub name: String,
    pub kind: KeyKind,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub parent: String,
    pub parent_columns: Vec<String>,
    pub on_delete: Option<String>,
    pub on_update: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictIndex {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub method: Option<String>,
}

/// One table, view or collection. A part the user left out (indexes, foreign keys, the definition, the row estimate) is simply empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictObject {
    pub name: String,
    pub kind: ObjectKind,
    pub comment: Option<String>,
    /// The server's estimate, never a count.
    pub rows: Option<u64>,
    pub columns: Vec<DictColumn>,
    pub keys: Vec<DictKey>,
    pub foreign_keys: Vec<DictForeignKey>,
    pub indexes: Vec<DictIndex>,
    /// A view's source, or a collection's validator.
    pub definition: Option<String>,
    /// A line under the title ("sampled, 100 documents").
    pub note: Option<String>,
    /// Why the object could not be described; the entry says so and the rest of the dictionary goes on.
    pub error: Option<String>,
}

impl DictObject {
    pub fn new(name: impl Into<String>, kind: ObjectKind) -> Self {
        Self { name: name.into(), kind, comment: None, rows: None, columns: Vec::new(), keys: Vec::new(), foreign_keys: Vec::new(), indexes: Vec::new(), definition: None, note: None, error: None }
    }
}

/// The words of the file, in the language the app is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Labels {
    /// The language tag of an HTML file.
    pub lang: String,
    pub title: String,
    pub connection: String,
    pub scope: String,
    pub generated: String,
    pub contents: String,
    pub empty: String,
    pub table: String,
    pub view: String,
    pub materialized_view: String,
    pub collection: String,
    pub rows: String,
    pub columns: String,
    pub number: String,
    pub name: String,
    pub data_type: String,
    pub nullable: String,
    pub default: String,
    pub primary_key: String,
    pub comment: String,
    pub keys: String,
    pub foreign_keys: String,
    pub indexes: String,
    pub unique: String,
    pub method: String,
    pub on_delete: String,
    pub on_update: String,
    pub definition: String,
    pub validator: String,
    pub error: String,
    pub yes: String,
    pub no: String,
    pub key_primary: String,
    pub key_unique: String,
}

impl Labels {
    pub(super) fn kind(&self, kind: ObjectKind) -> &str {
        match kind {
            ObjectKind::Table => &self.table,
            ObjectKind::View => &self.view,
            ObjectKind::MaterializedView => &self.materialized_view,
            ObjectKind::Collection => &self.collection,
        }
    }

    pub(super) fn definition_of(&self, kind: ObjectKind) -> &str {
        if kind == ObjectKind::Collection {
            &self.validator
        } else {
            &self.definition
        }
    }

    pub(super) fn key(&self, kind: KeyKind) -> &str {
        match kind {
            KeyKind::Primary => &self.key_primary,
            KeyKind::Unique => &self.key_unique,
        }
    }

    pub(super) fn yes_no(&self, value: bool) -> &str {
        if value {
            &self.yes
        } else {
            &self.no
        }
    }
}

/// The whole document. No host, port or user name: the header says the connection's name, where in it, when, and the version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dictionary {
    pub connection: String,
    /// `shop.public`, `shop`.
    pub scope: String,
    /// When it was made, as shown.
    pub generated: String,
    /// `tablex 0.1.16`.
    pub tool: String,
    pub objects: Vec<DictObject>,
    pub labels: Labels,
}

impl Dictionary {
    /// `Data dictionary: shop.public`.
    pub fn heading(&self) -> String {
        format!("{}: {}", self.labels.title, self.scope)
    }
}

/// `1234567` as `1,234,567`.
pub(super) fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `a, b` for the columns of a key or an index.
pub(super) fn list(columns: &[String]) -> String {
    columns.join(", ")
}
