//! Names of the generated code: a column or table name cut into words and written as snake_case, camelCase or PascalCase,
//! and made a valid identifier of the language (a reserved word is escaped the way the language does it).

use super::Language;

/// The words of a name: split at anything that is not a letter or a digit, at `fooBar` (lower then upper) and at the end of an
/// acronym (`HTTPServer` is `http`, `server`); lowercase.
pub(super) fn words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    for (at, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        let previous = at.checked_sub(1).map(|before| chars[before]);
        let next = chars.get(at + 1).copied();
        let boundary = ch.is_uppercase() && previous.is_some_and(|before| before.is_lowercase() || before.is_ascii_digit() || (before.is_uppercase() && next.is_some_and(char::is_lowercase)));
        if boundary && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.extend(ch.to_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

pub(super) fn snake(name: &str) -> String {
    words(name).join("_")
}

pub(super) fn pascal(name: &str) -> String {
    words(name).iter().map(|word| capitalized(word)).collect()
}

pub(super) fn camel(name: &str) -> String {
    let mut out = String::new();
    for (at, word) in words(name).iter().enumerate() {
        if at == 0 {
            out.push_str(word);
        } else {
            out.push_str(&capitalized(word));
        }
    }
    out
}

/// How the fields (the names of the columns) are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Naming {
    /// What the language writes: snake_case in Rust and Python, camelCase in Java and Kotlin, PascalCase in Go and C#, and the
    /// name as the database has it in TypeScript (a JSON property).
    #[default]
    Language,
    /// The column name unchanged.
    AsIs,
    Snake,
    Camel,
    Pascal,
}

impl Naming {
    pub const ALL: [Self; 5] = [Self::Language, Self::AsIs, Self::Snake, Self::Camel, Self::Pascal];

    /// The key of its label in the locale files.
    pub fn id(self) -> &'static str {
        match self {
            Self::Language => "language",
            Self::AsIs => "as_is",
            Self::Snake => "snake",
            Self::Camel => "camel",
            Self::Pascal => "pascal",
        }
    }

    /// The style this choice means in `language`.
    fn resolve(self, language: Language) -> Self {
        match (self, language) {
            (Self::Language, Language::Rust | Language::PythonDataclass | Language::PythonPydantic) => Self::Snake,
            (Self::Language, Language::Java | Language::Kotlin) => Self::Camel,
            (Self::Language, Language::Go | Language::CSharp) => Self::Pascal,
            (Self::Language, Language::TypeScript) => Self::AsIs,
            (other, _) => other,
        }
    }
}

/// `name` as a field of `language` in the chosen style: a valid identifier, reserved words escaped.
pub(super) fn field(language: Language, naming: Naming, name: &str) -> String {
    let styled = match naming.resolve(language) {
        Naming::AsIs | Naming::Language => name.to_owned(),
        Naming::Snake => snake(name),
        Naming::Camel => camel(name),
        Naming::Pascal => pascal(name),
    };
    identifier(language, &styled)
}

/// The name of the type made for a table.
pub(super) fn type_name(language: Language, table: &str) -> String {
    identifier(language, &pascal(table))
}

/// `name` with what an identifier of the language cannot hold replaced by `_`, a digit at the start prefixed, and a reserved word
/// escaped.
pub(super) fn identifier(language: Language, name: &str) -> String {
    let mut out: String = name.chars().map(|ch| if ch.is_alphanumeric() || ch == '_' { ch } else { '_' }).collect();
    if out.chars().all(|ch| ch == '_') {
        out = "field".to_owned();
    }
    if out.chars().next().is_some_and(|first| first.is_ascii_digit()) {
        out.insert(0, if language == Language::Go { 'X' } else { '_' });
    }
    if language.keywords().contains(&out.as_str()) {
        return match language {
            // `r#self` is not allowed: these four are the only keywords a raw identifier cannot be.
            Language::Rust if matches!(out.as_str(), "self" | "Self" | "super" | "crate") => format!("{out}_"),
            Language::Rust => format!("r#{out}"),
            Language::Kotlin => format!("`{out}`"),
            Language::CSharp => format!("@{out}"),
            _ => format!("{out}_"),
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_cut_into_words_at_separators_case_changes_and_acronyms() {
        assert_eq!(words("order_items"), ["order", "items"]);
        assert_eq!(words("OrderID"), ["order", "id"]);
        assert_eq!(words("HTTPServer"), ["http", "server"]);
        assert_eq!(words("user-name 2"), ["user", "name", "2"]);
        assert_eq!(words("createdAt"), ["created", "at"]);
        assert_eq!(words("__x__"), ["x"]);
        assert!(words("---").is_empty());
    }

    #[test]
    fn the_three_styles_write_the_same_words() {
        assert_eq!((snake("OrderItemID"), camel("order_item_id"), pascal("order item-id")), ("order_item_id".to_owned(), "orderItemId".to_owned(), "OrderItemId".to_owned()));
    }

    #[test]
    fn the_language_default_is_the_style_of_that_language() {
        assert_eq!(field(Language::Rust, Naming::Language, "createdAt"), "created_at");
        assert_eq!(field(Language::Go, Naming::Language, "created_at"), "CreatedAt");
        assert_eq!(field(Language::Java, Naming::Language, "created_at"), "createdAt");
        assert_eq!(field(Language::TypeScript, Naming::Language, "created_at"), "created_at");
        assert_eq!(field(Language::Rust, Naming::Camel, "created_at"), "createdAt");
        assert_eq!(field(Language::Rust, Naming::AsIs, "Created At"), "Created_At");
    }

    #[test]
    fn a_reserved_word_is_escaped_the_way_its_language_does_it() {
        assert_eq!(field(Language::Rust, Naming::Language, "type"), "r#type");
        assert_eq!(field(Language::Rust, Naming::Language, "self"), "self_");
        assert_eq!(field(Language::PythonDataclass, Naming::Language, "class"), "class_");
        assert_eq!(field(Language::Kotlin, Naming::Language, "in"), "`in`");
        assert_eq!(field(Language::CSharp, Naming::AsIs, "class"), "@class");
        assert_eq!(field(Language::Java, Naming::Language, "default"), "default_");
        assert_eq!(field(Language::TypeScript, Naming::Language, "class"), "class", "a property name may be a keyword");
    }

    #[test]
    fn a_name_that_is_not_an_identifier_becomes_one() {
        assert_eq!(field(Language::Rust, Naming::AsIs, "1st col"), "_1st_col");
        assert_eq!(field(Language::Go, Naming::Language, "9 lives"), "X9Lives");
        assert_eq!(field(Language::Rust, Naming::AsIs, ""), "field");
        assert_eq!(field(Language::Rust, Naming::Language, "$$"), "field");
        assert_eq!(type_name(Language::Rust, "order_items"), "OrderItems");
        assert_eq!(type_name(Language::Rust, "2fa"), "_2fa");
    }
}
