//! Reading and writing the `.sql` file a query tab is bound to. Both block on the disk: call them
//! off the UI thread.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The largest file Open SQL File loads into an editor. A bigger script is for a run-from-file
/// command (it streams statements instead of holding the text in an editor).
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug)]
pub enum SqlFileError {
    Read { path: PathBuf, source: std::io::Error },
    Write { path: PathBuf, source: std::io::Error },
    /// Over [`MAX_BYTES`].
    TooLarge { path: PathBuf },
    /// Not valid UTF-8: nothing is loaded rather than a lossy copy that a Save would write back.
    NotUtf8 { path: PathBuf },
}

impl std::fmt::Display for SqlFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "Could not read {}: {source}", path.display()),
            Self::Write { path, source } => write!(f, "Could not save {}: {source}", path.display()),
            Self::TooLarge { path } => write!(
                f,
                "{} is larger than {} MB, too big to open in an editor. Use Run SQL File to run it without opening it.",
                path.display(),
                MAX_BYTES / (1024 * 1024)
            ),
            Self::NotUtf8 { path } => {
                write!(f, "{} is not UTF-8 text, so it was not opened.", path.display())
            }
        }
    }
}

impl std::error::Error for SqlFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } | Self::Write { source, .. } => Some(source),
            Self::TooLarge { .. } | Self::NotUtf8 { .. } => None,
        }
    }
}

/// The text of `path`. Reads at most one byte past the limit, so a huge file is refused without
/// being loaded.
pub fn read(path: &Path) -> Result<String, SqlFileError> {
    let read_error = |source| SqlFileError::Read { path: path.to_owned(), source };
    let file = std::fs::File::open(path).map_err(read_error)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).map_err(read_error)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(SqlFileError::TooLarge { path: path.to_owned() });
    }
    String::from_utf8(bytes).map_err(|_| SqlFileError::NotUtf8 { path: path.to_owned() })
}

/// A file's modification time and size: what one `stat` says about it. Equal stamps mean the file
/// is taken to be unchanged, with no read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskStamp {
    mtime: Option<SystemTime>,
    len: u64,
}

/// Every path `stat`ed, in order (tests count what a window activation costs).
#[cfg(test)]
pub static STATS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

pub fn stamp(path: &Path) -> std::io::Result<DiskStamp> {
    #[cfg(test)]
    STATS.lock().unwrap().push(path.to_owned());
    let metadata = std::fs::metadata(path)?;
    Ok(DiskStamp { mtime: metadata.modified().ok(), len: metadata.len() })
}

/// [`read`], with the stamp taken before it: a file that changes meanwhile looks changed at the
/// next check, never unchanged.
pub fn read_stamped(path: &Path) -> Result<(String, Option<DiskStamp>), SqlFileError> {
    let stamp = stamp(path).ok();
    read(path).map(|text| (text, stamp))
}

/// Writes `text` and returns the file's stamp afterwards.
pub fn write(path: &Path, text: &str) -> Result<Option<DiskStamp>, SqlFileError> {
    std::fs::write(path, text.as_bytes())
        .map_err(|source| SqlFileError::Write { path: path.to_owned(), source })?;
    Ok(stamp(path).ok())
}

/// What the file holds now, against what a tab last read or wrote.
#[derive(Debug)]
pub enum DiskState {
    /// The stamp is the known one: nothing was read.
    Same,
    /// The stamp moved but the text is `saved` (a `touch`, a checkout of the same content).
    Touched(DiskStamp),
    /// The text is not `saved`.
    Changed(String, DiskStamp),
    /// Deleted or moved.
    Missing,
    /// Changed, but cannot be loaded (too large, not UTF-8, unreadable).
    Unreadable(SqlFileError, Option<DiskStamp>),
}

/// One `stat`; the file is read only when its stamp is not `known`. Blocks on the disk.
pub fn check(path: &Path, known: Option<DiskStamp>, saved: &str) -> DiskState {
    let now = match stamp(path) {
        Ok(now) => now,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return DiskState::Missing,
        Err(source) => return DiskState::Unreadable(SqlFileError::Read { path: path.to_owned(), source }, None),
    };
    if known == Some(now) {
        return DiskState::Same;
    }
    match read(path) {
        Ok(text) if text == saved => DiskState::Touched(now),
        Ok(text) => DiskState::Changed(text, now),
        Err(SqlFileError::Read { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => DiskState::Missing,
        Err(error) => DiskState::Unreadable(error, Some(now)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_text_and_refuses_what_it_cannot_hold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sql");
        write(&path, "select 'é';\n").unwrap();
        assert_eq!(read(&path).unwrap(), "select 'é';\n");

        std::fs::write(&path, [b's', 0xff, 0xfe]).unwrap();
        assert!(matches!(read(&path), Err(SqlFileError::NotUtf8 { .. })));

        std::fs::write(&path, vec![b' '; MAX_BYTES as usize]).unwrap();
        assert_eq!(read(&path).unwrap().len() as u64, MAX_BYTES);
        std::fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        let error = read(&path).unwrap_err();
        assert!(matches!(error, SqlFileError::TooLarge { .. }));
        assert!(error.to_string().contains("5 MB"), "{error}");

        let missing = read(&dir.path().join("none.sql")).unwrap_err();
        assert!(matches!(missing, SqlFileError::Read { .. }) && std::error::Error::source(&missing).is_some());
        let blocked = write(&dir.path().join("no-dir").join("a.sql"), "x").unwrap_err();
        assert!(matches!(blocked, SqlFileError::Write { .. }));
    }

    #[test]
    fn a_check_reads_the_file_only_when_its_stamp_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sql");
        let known = write(&path, "select 1").unwrap();
        assert!(known.is_some());
        // The same stamp: one stat, no read (the text given does not matter).
        assert!(matches!(check(&path, known, "not what the file holds"), DiskState::Same));
        // No known stamp (a restored session): read once and compare with the saved text.
        assert!(matches!(check(&path, None, "select 1"), DiskState::Touched(_)));
        assert!(matches!(check(&path, None, "select 2"), DiskState::Changed(text, _) if text == "select 1"));

        // Another size is another stamp; a changed text is handed back whole.
        std::fs::write(&path, "select 11;").unwrap();
        match check(&path, known, "select 1") {
            DiskState::Changed(text, now) => {
                assert_eq!(text, "select 11;");
                assert!(matches!(check(&path, Some(now), "select 1"), DiskState::Same));
            }
            other => panic!("{other:?}"),
        }
        // Rewritten with the same text: only the stamp is news.
        std::fs::write(&path, "select 1").unwrap();
        std::fs::write(&path, "select 1;").unwrap();
        std::fs::write(&path, "select 1").unwrap();
        assert!(matches!(check(&path, Some(DiskStamp { mtime: None, len: 0 }), "select 1"), DiskState::Touched(_)));

        // What cannot be loaded is reported, not read lossy.
        std::fs::write(&path, [b's', 0xff]).unwrap();
        assert!(matches!(check(&path, known, "select 1"), DiskState::Unreadable(SqlFileError::NotUtf8 { .. }, Some(_))));
        std::fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert!(matches!(check(&path, known, "x"), DiskState::Unreadable(SqlFileError::TooLarge { .. }, Some(_))));

        std::fs::remove_file(&path).unwrap();
        assert!(matches!(check(&path, known, "select 1"), DiskState::Missing));
    }
}
