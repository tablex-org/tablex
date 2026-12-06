//! The templates the user edited, one file in the app data dir: `{"version": 1, "templates": {"rust": "...", ...}}`.
//!
//! A language with no entry uses the template tablex ships. A file that cannot be read, or that a newer tablex wrote (a higher
//! `version`), is left exactly as it is: its templates are not used, and saving is refused with the reason, so an edit never
//! overwrites what this version does not understand.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Language;

/// The version of the file this tablex writes (and the newest it reads).
pub const FORMAT_VERSION: u32 = 1;
const FILE_NAME: &str = "code-templates.json";

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    #[serde(default)]
    templates: BTreeMap<String, String>,
}

/// The user's templates, and where they are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Templates {
    path: Option<PathBuf>,
    templates: BTreeMap<String, String>,
    /// Why saving is refused (the file is not ours to rewrite), when it is.
    locked: Option<String>,
}

impl Templates {
    /// Reads the file in `dir` (the app data dir); no `dir` (no data dir on this machine) keeps them in memory only.
    pub fn load(dir: Option<&Path>) -> Self {
        let path = dir.map(|dir| dir.join(FILE_NAME));
        let mut loaded = Self { path: path.clone(), templates: BTreeMap::new(), locked: None };
        let Some(path) = path else { return loaded };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return loaded,
            Err(error) => {
                loaded.locked = Some(t!("codegen.templates_unreadable", error = error).into_owned());
                return loaded;
            }
        };
        match serde_json::from_str::<File>(&text) {
            Ok(file) if file.version <= FORMAT_VERSION => loaded.templates = file.templates,
            Ok(file) => loaded.locked = Some(t!("codegen.templates_newer", version = file.version).into_owned()),
            Err(error) => loaded.locked = Some(t!("codegen.templates_unreadable", error = error).into_owned()),
        }
        loaded
    }

    /// The user's template for `language`, when there is one.
    pub fn get(&self, language: Language) -> Option<&str> {
        self.templates.get(language.id()).map(String::as_str)
    }

    /// Why the templates cannot be saved, when they cannot.
    pub fn locked(&self) -> Option<&str> {
        self.locked.as_deref()
    }

    /// Keeps `text` as the template of `language` (`None`: back to the one tablex ships) and writes the file.
    pub fn set(&mut self, language: Language, text: Option<String>) -> Result<(), String> {
        if let Some(reason) = &self.locked {
            return Err(reason.clone());
        }
        let before = self.templates.clone();
        match text {
            Some(text) => self.templates.insert(language.id().to_owned(), text),
            None => self.templates.remove(language.id()),
        };
        if let Err(error) = self.write() {
            self.templates = before;
            return Err(error);
        }
        Ok(())
    }

    fn write(&self) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        let file = File { version: FORMAT_VERSION, templates: self.templates.clone() };
        let bytes = serde_json::to_vec_pretty(&file).map_err(|error| error.to_string())?;
        crate::gpui_session::write_private_atomic(path, &bytes).map_err(|error| t!("codegen.templates_unwritable", error = error).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temporary directory")
    }

    #[test]
    fn a_missing_file_means_the_templates_tablex_ships() {
        let dir = dir();
        let templates = Templates::load(Some(dir.path()));
        assert_eq!((templates.get(Language::Rust), templates.locked()), (None, None));
    }

    #[test]
    fn a_saved_template_comes_back_in_the_next_run_with_the_version_and_reset_removes_it() {
        let dir = dir();
        let mut templates = Templates::load(Some(dir.path()));
        templates.set(Language::Go, Some("type {{type_name}} struct{}".into())).unwrap();
        templates.set(Language::Rust, Some("x".into())).unwrap();
        let reloaded = Templates::load(Some(dir.path()));
        assert_eq!((reloaded.get(Language::Go), reloaded.get(Language::Rust)), (Some("type {{type_name}} struct{}"), Some("x")));
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["version"], FORMAT_VERSION);
        let mut reloaded = reloaded;
        reloaded.set(Language::Go, None).unwrap();
        assert_eq!(Templates::load(Some(dir.path())).get(Language::Go), None);
    }

    #[test]
    fn a_file_of_a_newer_version_is_not_used_and_never_overwritten() {
        let dir = dir();
        let newer = format!(r#"{{"version": {}, "templates": {{"rust": "from the future"}}}}"#, FORMAT_VERSION + 1);
        std::fs::write(dir.path().join(FILE_NAME), &newer).unwrap();
        let mut templates = Templates::load(Some(dir.path()));
        assert_eq!(templates.get(Language::Rust), None);
        assert!(templates.locked().is_some_and(|reason| reason.contains("newer")), "{:?}", templates.locked());
        assert!(templates.set(Language::Rust, Some("mine".into())).is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap(), newer);
    }

    #[test]
    fn a_file_that_is_not_json_is_kept_as_it_is() {
        let dir = dir();
        std::fs::write(dir.path().join(FILE_NAME), "{ not json").unwrap();
        let mut templates = Templates::load(Some(dir.path()));
        assert!(templates.locked().is_some());
        assert!(templates.set(Language::Go, Some("x".into())).is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap(), "{ not json");
    }

    #[test]
    fn a_language_this_version_does_not_know_survives_a_save() {
        let dir = dir();
        std::fs::write(dir.path().join(FILE_NAME), r#"{"version": 1, "templates": {"swift": "struct {{type_name}} {}"}}"#).unwrap();
        let mut templates = Templates::load(Some(dir.path()));
        templates.set(Language::Rust, Some("x".into())).unwrap();
        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(text.contains("swift") && text.contains("struct {{type_name}} {}"), "{text}");
    }

    #[test]
    fn without_a_data_dir_the_templates_live_in_memory() {
        let mut templates = Templates::load(None);
        templates.set(Language::Rust, Some("x".into())).unwrap();
        assert_eq!(templates.get(Language::Rust), Some("x"));
    }
}
