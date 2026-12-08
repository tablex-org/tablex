//! User snippets of the SQL editor: a name, a prefix typed to find the snippet in the completion
//! menu, and a body. Pure Rust, no GPUI.
//!
//! Where they live:
//!
//! * the user's own, in `snippets.json` of the app data dir (see [`default_path`]): a versioned
//!   file (`{"version": 1, "snippets": [...]}`). A version newer than this build reads is refused
//!   and left untouched (a downgrade never rewrites it); versions before it are read as they are.
//!   A version of tablex that does not know snippets never opens the file.
//! * from a [`SnippetSource`]: a folder of `snippets/*.sql` files ([`FolderSource`]), which is
//!   what a Project (a Git folder) brings. A source is read only; its snippets are listed in the
//!   Snippets manager and offered in the completion beside the user's own.
//!
//! The body may use the tab-stop syntax `${1:placeholder}`, `$1` and `$0`. The editor has no tab
//! stops: [`expand`] writes the placeholders as text and says where the caret goes (`$0`, else the
//! first numbered stop, else the end).

use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// The file format this build writes and reads.
pub const FORMAT_VERSION: u32 = 1;
/// Longest body kept, in bytes (a snippet is a few lines).
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Most snippets one file or one source holds.
pub const MAX_SNIPPETS: usize = 2_000;

/// Where a snippet comes from. (The sources are for the Projects, which another change brings: until then
/// only the tests make one.)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(not(test), allow(dead_code))]
pub enum Origin {
    /// The user's own file: it can be edited and deleted.
    #[default]
    User,
    /// A [`SnippetSource`] of this name (a project): read only.
    Source(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    /// Stable id of a user snippet (empty for those of a source).
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// What is typed to find it.
    pub prefix: String,
    pub body: String,
    #[serde(skip)]
    pub origin: Origin,
}

impl Snippet {
    pub fn new(name: &str, prefix: &str, body: &str) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.trim().to_owned(),
            prefix: prefix.trim().to_owned(),
            body: body.to_owned(),
            origin: Origin::User,
        }
    }

    pub fn is_user(&self) -> bool {
        self.origin == Origin::User
    }

    /// Why this snippet cannot be saved, if it cannot: a prefix is one word of identifier characters
    /// (it is matched against the word before the caret), and a snippet has a body.
    pub fn problem(&self) -> Option<Problem> {
        if self.prefix.trim().is_empty() {
            return Some(Problem::EmptyPrefix);
        }
        if !self.prefix.chars().all(|c| c == '_' || c == '$' || c.is_alphanumeric()) {
            return Some(Problem::BadPrefix);
        }
        if self.body.trim().is_empty() {
            return Some(Problem::EmptyBody);
        }
        if self.body.len() > MAX_BODY_BYTES {
            return Some(Problem::BodyTooLong);
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    EmptyPrefix,
    BadPrefix,
    EmptyBody,
    BodyTooLong,
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    #[serde(default)]
    snippets: Vec<Snippet>,
}

/// Why the file was not read.
#[derive(Debug)]
pub enum LoadError {
    /// Written by a newer tablex: left alone, never overwritten.
    Newer(u32),
    Invalid(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Newer(version) => write!(f, "the file is from a newer version of tablex (format {version})"),
            Self::Invalid(why) => f.write_str(why),
        }
    }
}

/// `<app data dir>/snippets.json`.
pub fn default_path() -> Option<PathBuf> {
    crate::platform::app_data_dir().map(|dir| dir.join("snippets.json"))
}

/// Reads the user's snippets; a missing file is none. Entries that cannot be used (no prefix or body)
/// are skipped (and kept in the file by [`save`]), and an entry without an id gets one.
pub fn load(path: &Path) -> Result<Vec<Snippet>, LoadError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(LoadError::Invalid(error.to_string())),
    };
    let file: File = serde_json::from_slice(&bytes).map_err(|error| LoadError::Invalid(error.to_string()))?;
    if file.version > FORMAT_VERSION {
        return Err(LoadError::Newer(file.version));
    }
    Ok(file
        .snippets
        .into_iter()
        .take(MAX_SNIPPETS)
        .filter(|snippet| snippet.problem().is_none())
        .map(|mut snippet| {
            if snippet.id.is_empty() {
                snippet.id = uuid::Uuid::new_v4().to_string();
            }
            snippet
        })
        .collect())
}

/// The entries of the file that [`load`] leaves out (one the editor refuses, or one past
/// [`MAX_SNIPPETS`]), as they are written. A hand-edited file may have them: [`save`] writes them back
/// rather than lose them. Nothing when the file is missing or unreadable (the caller refuses to save
/// over a file it could not read).
fn skipped_entries(path: &Path) -> Vec<serde_json::Value> {
    #[derive(Deserialize)]
    struct Raw {
        #[serde(default)]
        snippets: Vec<serde_json::Value>,
    }
    let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
    let Ok(raw) = serde_json::from_slice::<Raw>(&bytes) else { return Vec::new() };
    raw.snippets
        .into_iter()
        .enumerate()
        .filter(|(at, entry)| *at >= MAX_SNIPPETS || Snippet::deserialize(entry).is_ok_and(|snippet| snippet.problem().is_some()))
        .map(|(_, entry)| entry)
        .collect()
}

/// Writes the user's snippets: to a temporary file next to it, then renamed over it. The entries of the
/// file that could not be used (see [`skipped_entries`]) follow them unchanged.
pub fn save(path: &Path, snippets: &[Snippet]) -> std::io::Result<()> {
    #[derive(Serialize)]
    struct Out {
        version: u32,
        snippets: Vec<serde_json::Value>,
    }
    let mut entries = Vec::with_capacity(snippets.len());
    for snippet in snippets.iter().filter(|snippet| snippet.is_user()) {
        entries.push(serde_json::to_value(snippet).map_err(std::io::Error::other)?);
    }
    entries.extend(skipped_entries(path));
    let data = serde_json::to_vec_pretty(&Out { version: FORMAT_VERSION, snippets: entries }).map_err(std::io::Error::other)?;
    let parent = path.parent().ok_or_else(|| std::io::Error::other("no folder for the snippets file"))?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".snippets-{}.tmp", uuid::Uuid::new_v4()));
    let write = (|| {
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        out.write_all(&data)?;
        out.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write
}

/// Snippets that are not the user's own: a project's folder, for one.
#[cfg_attr(not(test), allow(dead_code))]
pub trait SnippetSource: Send + Sync {
    /// Shown beside the snippets it brings (the project's name).
    fn name(&self) -> String;
    /// Reads the snippets now (from disk, off the UI thread when it is slow).
    fn read(&self) -> Vec<Snippet>;
}

/// The `snippets/*.sql` files of a folder: the file name (without `.sql`) is the prefix, the body is
/// the file, and a first line `-- name: Some name` names the snippet (the file name does otherwise)
/// and is not part of the body.
#[derive(Debug, Clone)]
pub struct FolderSource {
    /// The folder that holds `snippets/` (a project's root).
    pub root: PathBuf,
    pub label: String,
}

impl SnippetSource for FolderSource {
    fn name(&self) -> String {
        self.label.clone()
    }

    fn read(&self) -> Vec<Snippet> {
        read_folder(&self.root, &self.label)
    }
}

/// Reads `<root>/snippets/*.sql`; files that are not plain files, are not UTF-8, are empty or too big, or whose
/// name is not a usable prefix are skipped.
pub fn read_folder(root: &Path, label: &str) -> Vec<Snippet> {
    let Ok(entries) = std::fs::read_dir(root.join("snippets")) else {
        return Vec::new();
    };
    let mut found: Vec<Snippet> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext.eq_ignore_ascii_case("sql")))
        .take(MAX_SNIPPETS)
        .filter_map(|entry| {
            let path = entry.path();
            if entry.metadata().ok()?.len() as usize > MAX_BODY_BYTES {
                return None;
            }
            let prefix = path.file_stem()?.to_str()?.to_owned();
            let text = std::fs::read_to_string(&path).ok()?;
            let (name, body) = split_name(&text);
            let snippet = Snippet {
                id: String::new(),
                name: name.map_or_else(|| prefix.clone(), str::to_owned),
                prefix,
                body: body.trim_end().to_owned(),
                origin: Origin::Source(label.to_owned()),
            };
            snippet.problem().is_none().then_some(snippet)
        })
        .collect();
    found.sort_by(|a, b| a.prefix.cmp(&b.prefix));
    found
}

/// `-- name: X` on the first line: `X` and the text after that line.
#[cfg_attr(not(test), allow(dead_code))]
fn split_name(text: &str) -> (Option<&str>, &str) {
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let name = first
        .trim()
        .strip_prefix("--")
        .map(str::trim_start)
        .and_then(|line| line.strip_prefix("name:"))
        .map(str::trim)
        .filter(|name| !name.is_empty());
    match name {
        Some(name) => (Some(name), rest),
        None => (None, text),
    }
}

/// A body turned into the text that is inserted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expanded {
    pub text: String,
    /// Bytes from the caret to the end of `text`.
    pub caret_back: usize,
}

/// Writes the placeholders of `body` as text and finds the caret: `$0`, else the first of the lowest
/// numbered stop, else the end. `\$` is a dollar sign.
pub fn expand(body: &str) -> Expanded {
    let mut text = String::with_capacity(body.len());
    let mut zero: Option<usize> = None;
    let mut first_stop: Option<(u32, usize)> = None;
    let mut chars = body.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' if body[at + 1..].starts_with('$') => {
                text.push('$');
                chars.next();
            }
            '$' => {
                let rest = &body[at + 1..];
                let (number, consumed, placeholder) = stop_at(rest);
                let Some(number) = number else {
                    text.push('$');
                    continue;
                };
                for _ in 0..rest[..consumed].chars().count() {
                    chars.next();
                }
                if number == 0 {
                    zero.get_or_insert(text.len());
                } else if first_stop.is_none_or(|(lowest, _)| number < lowest) {
                    first_stop = Some((number, text.len()));
                }
                text.push_str(placeholder);
            }
            c => text.push(c),
        }
    }
    let caret = zero.or(first_stop.map(|(_, at)| at)).unwrap_or(text.len());
    Expanded { caret_back: text.len() - caret, text }
}

/// A tab stop right after a `$`: its number, the bytes it takes and its placeholder text.
fn stop_at(rest: &str) -> (Option<u32>, usize, &str) {
    if let Some(braced) = rest.strip_prefix('{') {
        let digits = braced.bytes().take_while(u8::is_ascii_digit).count();
        let Some(close) = braced.find('}').filter(|_| digits > 0) else {
            return (None, 0, "");
        };
        let after = &braced[digits..close];
        let placeholder = after.strip_prefix(':').unwrap_or("");
        if !after.is_empty() && !after.starts_with(':') {
            return (None, 0, "");
        }
        return (braced[..digits].parse().ok(), close + 2, placeholder);
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return (None, 0, "");
    }
    (rest[..digits].parse().ok(), digits, "")
}

/// The body that `${1:placeholder}` stops would make of `selection`: used by "Add Snippet from
/// Selection", which keeps the text as written (a `$` stays a dollar sign).
pub fn escape_dollars(selection: &str) -> String {
    selection.replace('$', "\\$")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tablex-snippets-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_placeholder_is_written_as_text_and_the_caret_goes_to_the_zero_stop() {
        let expanded = expand("select ${1:cols} from ${2:t} where $0 limit 10");
        assert_eq!(expanded.text, "select cols from t where  limit 10");
        assert_eq!(&expanded.text[expanded.text.len() - expanded.caret_back..], " limit 10");
    }

    #[test]
    fn without_a_zero_stop_the_caret_goes_to_the_lowest_numbered_stop_else_the_end() {
        let expanded = expand("a ${2:b} ${1:c} d");
        assert_eq!(expanded.text, "a b c d");
        assert_eq!(&expanded.text[expanded.text.len() - expanded.caret_back..], "c d");
        let plain = expand("select 1");
        assert_eq!((plain.text.as_str(), plain.caret_back), ("select 1", 0));
    }

    #[test]
    fn a_dollar_that_starts_no_stop_stays_and_a_backslash_makes_one_literal() {
        assert_eq!(expand("select '$$' || $x || \\$1").text, "select '$$' || $x || $1");
        assert_eq!(expand("$1").text, "");
        assert_eq!(expand("${1}x").text, "x");
        assert_eq!(expand("${a}").text, "${a}");
        assert_eq!(expand("${1:é}$0é").caret_back, "é".len());
    }

    #[test]
    fn the_file_round_trips_and_keeps_only_the_users_snippets() {
        let dir = temp_dir();
        let path = dir.join("snippets.json");
        assert!(load(&path).unwrap().is_empty(), "no file, no snippets");
        let own = Snippet::new("Count", "cnt", "select count(*) from $0");
        let foreign = Snippet { origin: Origin::Source("proj".into()), ..Snippet::new("Other", "oth", "select 1") };
        save(&path, &[own.clone(), foreign]).unwrap();
        assert_eq!(load(&path).unwrap(), [own]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 1"), "{text}");
    }

    /// The MCP server reads this file through `engine_storage::snippets`, which has the format and the editor's rules of its own: what
    /// this app writes is what it reads, and what the editor refuses it skips.
    #[test]
    fn the_file_is_read_the_same_by_the_mcp_servers_reader() {
        let dir = temp_dir();
        let path = dir.join("snippets.json");
        let mut kept = vec![Snippet::new("Select", "sel", "SELECT ${1:x}$0"), Snippet::new("Join", "j$", "SELECT 1\nFROM a")];
        kept.sort_by(|a, b| a.id.cmp(&b.id));
        save(&path, &kept).unwrap();
        let mine: Vec<(String, String, String, String)> = load(&path).unwrap().into_iter().map(|s| (s.id, s.name, s.prefix, s.body)).collect();
        let theirs: Vec<(String, String, String, String)> = engine_storage::snippets::load(&path).unwrap().into_iter().map(|s| (s.id, s.name, s.prefix, s.body)).collect();
        assert_eq!(mine, theirs);
        assert_eq!(engine_storage::snippets::FORMAT_VERSION, FORMAT_VERSION);
        std::fs::write(&path, r#"{"version":1,"snippets":[{"name":"spaced","prefix":"a b","body":"select 3"},{"name":"ok","prefix":"ok","body":"select 1"}]}"#).unwrap();
        assert_eq!(load(&path).unwrap().len(), engine_storage::snippets::load(&path).unwrap().len());
    }

    #[test]
    fn a_newer_file_is_refused_and_a_broken_one_is_an_error_neither_is_touched() {
        let dir = temp_dir();
        let path = dir.join("snippets.json");
        std::fs::write(&path, r#"{"version": 9, "snippets": [], "extra": 1}"#).unwrap();
        assert!(matches!(load(&path), Err(LoadError::Newer(9))));
        std::fs::write(&path, "{not json").unwrap();
        assert!(matches!(load(&path), Err(LoadError::Invalid(_))));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
    }

    #[test]
    fn an_entry_without_a_prefix_or_body_is_skipped_and_one_without_an_id_gets_one() {
        let dir = temp_dir();
        let path = dir.join("snippets.json");
        std::fs::write(
            &path,
            r#"{"version":1,"snippets":[
                {"name":"ok","prefix":"ok","body":"select 1"},
                {"name":"no prefix","prefix":"","body":"select 2"},
                {"name":"spaced","prefix":"a b","body":"select 3"},
                {"name":"no body","prefix":"nb","body":"  "}]}"#,
        )
        .unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(!loaded[0].id.is_empty());
    }

    #[test]
    fn saving_writes_back_the_entries_that_load_left_out() {
        let dir = temp_dir();
        let path = dir.join("snippets.json");
        let by_hand = r#"{"version":1,"snippets":[
            {"name":"ok","prefix":"ok","body":"select 1"},
            {"name":"no prefix","prefix":"","body":"select 2","note":"kept as written"},
            {"name":"spaced","prefix":"a b","body":"select 3"}]}"#;
        std::fs::write(&path, by_hand).unwrap();
        let mut loaded = load(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        loaded.push(Snippet::new("New", "nw", "select 4"));
        save(&path, &loaded).unwrap();
        // The two entries are still in the file, as they were written; the snippets are what was saved.
        let written: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let original: serde_json::Value = serde_json::from_str(by_hand).unwrap();
        let entries = written["snippets"].as_array().unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[2..], original["snippets"].as_array().unwrap()[1..]);
        assert_eq!(load(&path).unwrap(), loaded);
        // Saved again, nothing doubles; and deleting the usable ones leaves the others alone.
        save(&path, &loaded).unwrap();
        save(&path, &[]).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["snippets"].as_array().unwrap()[..], original["snippets"].as_array().unwrap()[1..]);
        assert!(load(&path).unwrap().is_empty());
    }

    #[test]
    fn saving_writes_back_the_entries_past_the_cap() {
        let dir = temp_dir();
        let path = dir.join("snippets.json");
        let entries: Vec<_> = (0..MAX_SNIPPETS + 2)
            .map(|at| serde_json::json!({"name": format!("n{at}"), "prefix": format!("p{at}"), "body": "select 1"}))
            .collect();
        std::fs::write(&path, serde_json::json!({"version": 1, "snippets": entries}).to_string()).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.len(), MAX_SNIPPETS);
        save(&path, &loaded).unwrap();
        let written: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let written = written["snippets"].as_array().unwrap();
        assert_eq!(written.len(), MAX_SNIPPETS + 2);
        assert_eq!(written[MAX_SNIPPETS + 1]["name"], format!("n{}", MAX_SNIPPETS + 1));
    }

    #[test]
    fn a_projects_snippets_folder_gives_one_snippet_per_sql_file() {
        let root = temp_dir();
        let folder = root.join("snippets");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("top10.sql"), "-- name: Top ten rows\nselect * from $1 limit 10;\n").unwrap();
        std::fs::write(folder.join("plain.sql"), "select 1;\n").unwrap();
        std::fs::write(folder.join("notes.txt"), "not a snippet").unwrap();
        std::fs::write(folder.join("bad name.sql"), "select 2;").unwrap();
        std::fs::write(folder.join("empty.sql"), "  \n").unwrap();
        let source = FolderSource { root: root.clone(), label: "proj".into() };
        let found = source.read();
        let names: Vec<_> = found.iter().map(|s| (s.prefix.as_str(), s.name.as_str(), s.body.as_str())).collect();
        assert_eq!(names, [("plain", "plain", "select 1;"), ("top10", "Top ten rows", "select * from $1 limit 10;")]);
        assert!(found.iter().all(|s| s.origin == Origin::Source("proj".into()) && !s.is_user()));
        assert!(read_folder(&root.join("missing"), "x").is_empty());
    }

    #[test]
    fn a_prefix_is_one_word_and_a_snippet_needs_a_body() {
        assert_eq!(Snippet::new("a", "", "x").problem(), Some(Problem::EmptyPrefix));
        assert_eq!(Snippet::new("a", "a b", "x").problem(), Some(Problem::BadPrefix));
        assert_eq!(Snippet::new("a", "ab", " ").problem(), Some(Problem::EmptyBody));
        assert_eq!(Snippet::new("a", "ab", "x").problem(), None);
        assert_eq!(escape_dollars("a $1"), "a \\$1");
    }
}
