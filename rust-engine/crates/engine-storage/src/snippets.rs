//! The user's snippets of the SQL editor, read only: `snippets.json` of the app data dir, a versioned
//! file (`{"version": 1, "snippets": [{"id", "name", "prefix", "body"}]}`) the app writes (see
//! `tablex-gpui`'s `snippets.rs`, which also edits it). A version newer than this build reads is
//! refused and the file is left alone; entries the editor would refuse (no prefix, no body) are
//! skipped, as the app skips them.

use serde::Deserialize;
use std::path::Path;

/// The file format this build reads.
pub const FORMAT_VERSION: u32 = 1;
/// Most snippets one file gives.
pub const MAX_SNIPPETS: usize = 2_000;
/// Longest body kept, in bytes.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// One snippet of the user's own file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UserSnippet {
    /// Stable id (an entry written by hand may have none: it gets `#<position>`).
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub body: String,
}

/// Why the file was not read.
#[derive(Debug)]
pub enum LoadError {
    /// Written by a newer tablex.
    Newer(u32),
    Invalid(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Newer(version) => write!(f, "the snippets file is from a newer version of tablex (format {version})"),
            Self::Invalid(why) => write!(f, "the snippets file cannot be read: {why}"),
        }
    }
}

/// Reads the user's snippets; a missing file is none.
pub fn load(path: &Path) -> Result<Vec<UserSnippet>, LoadError> {
    #[derive(Deserialize)]
    struct File {
        version: u32,
        #[serde(default)]
        snippets: Vec<serde_json::Value>,
    }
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
        .enumerate()
        // An entry that does not read is skipped, like one the editor refuses.
        .filter_map(|(at, entry)| {
            let mut snippet = UserSnippet::deserialize(entry).ok()?;
            // The editor's own rules: a prefix is one word of identifier characters, a body is not blank and is short.
            let usable = !snippet.prefix.trim().is_empty()
                && snippet.prefix.chars().all(|c| c == '_' || c == '$' || c.is_alphanumeric())
                && !snippet.body.trim().is_empty()
                && snippet.body.len() <= MAX_BODY_BYTES;
            if snippet.id.is_empty() {
                snippet.id = format!("#{}", at + 1);
            }
            usable.then_some(snippet)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_the_app_writes_is_read_and_what_it_refuses_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snippets.json");
        assert!(load(&path).unwrap().is_empty(), "a missing file is no snippets");
        std::fs::write(
            &path,
            serde_json::json!({"version": 1, "snippets": [
                {"id": "a1", "name": "Select", "prefix": "sel", "body": "SELECT 1"},
                {"name": "No id", "prefix": "noid", "body": "SELECT 2"},
                {"id": "x", "name": "No body", "prefix": "nb", "body": "  "},
                {"id": "y", "name": "No prefix", "prefix": "", "body": "SELECT 3"},
                {"id": "w", "name": "Spaced prefix", "prefix": "a b", "body": "SELECT 4"},
                {"id": "z", "name": 5}
            ]})
            .to_string(),
        )
        .unwrap();
        let snippets = load(&path).unwrap();
        assert_eq!(snippets.iter().map(|snippet| (snippet.id.as_str(), snippet.prefix.as_str())).collect::<Vec<_>>(), [("a1", "sel"), ("#2", "noid")]);
        std::fs::write(&path, r#"{"version": 2, "snippets": []}"#).unwrap();
        assert!(matches!(load(&path), Err(LoadError::Newer(2))));
        std::fs::write(&path, "not json").unwrap();
        assert!(matches!(load(&path), Err(LoadError::Invalid(_))));
    }
}
