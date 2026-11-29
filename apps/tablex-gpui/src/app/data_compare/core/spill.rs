//! The folder of the temporary files of a compare (the partitions, the sections of a big script): private to the user, and cleaned up
//! after a run that never got to do it.
//!
//! The files hold rows of the tables. They go under the app's own data folder (`<data>/tmp/tablex-compare`, a folder of the user's
//! home), or, where there is none, under a folder of the temp dir named for the user. The root and the run folder are 0700 and the
//! files 0600. The root is checked with `symlink_metadata` before anything is written or removed in it: it must be a real folder (not a
//! link another user planted in a shared temp dir) owned by the user, else the compare refuses to spill.
//!
//! A run holds an exclusive lock on the `.lock` file of its folder for as long as it lives. A new run removes the folders of runs that
//! are over (their lock can be taken) before it makes its own. A folder is only removed when its `.lock` is more than a minute old, so a
//! run that has made its folder and not yet locked it is never taken for a dead one; where the file system cannot lock at all the age
//! of the folder (a day) decides instead.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use engine_storage::private_fs::{ensure_private_dir, owned_by_current_user, private_file_options};

/// A lock file younger than this belongs to a run that may be starting.
const STARTING: Duration = Duration::from_secs(60);
/// Where locks do not work, a folder this old belongs to a run that is over.
const ABANDONED: Duration = Duration::from_secs(24 * 3600);

/// A folder of spill files, removed when it goes out of scope.
pub(in crate::app) struct Spill {
    dir: PathBuf,
    /// Held for the life of the run; let go of before the folder is removed (a file open in it keeps Windows from removing it).
    lock: Option<File>,
}

/// Where the spill folders go: under the app's data folder, else under the temp dir in a folder of the user's.
pub(in crate::app) fn default_parent() -> PathBuf {
    // A test never writes to the user's own data folder.
    if cfg!(test) {
        return std::env::temp_dir().join(format!("tablex-test-{}", std::process::id()));
    }
    match crate::platform::app_data_dir() {
        Some(data) => data.join("tmp"),
        None => std::env::temp_dir().join(format!("tablex-{}", std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default())),
    }
}

/// `root` is a real folder (not a link) the user owns.
fn is_own_folder(root: &Path) -> bool {
    std::fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink()) && owned_by_current_user(root).unwrap_or(false)
}

impl Spill {
    /// A new folder under `parent`; blocking. `parent` and the root below it must both be real folders of the user's own: where somebody
    /// else could swap one of them for a link after the check (a shared temp folder), nothing is written.
    pub(in crate::app) fn create(parent: &Path) -> io::Result<Self> {
        let not_own = |folder: &Path| io::Error::other(format!("{} is not a folder of the user's own", folder.display()));
        ensure_private_dir(parent)?;
        if !is_own_folder(parent) {
            return Err(not_own(parent));
        }
        let root = parent.join("tablex-compare");
        ensure_private_dir(&root)?;
        if !is_own_folder(&root) {
            return Err(not_own(&root));
        }
        sweep(&root);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
        let dir = root.join(format!("run-{}-{nanos}", std::process::id()));
        // Made here, not found: a folder that exists already (or a link) is an error, never one this run writes into.
        make_private_dir(&dir)?;
        let lock = private_file_options().write(true).create_new(true).open(dir.join(".lock"))?;
        // A file system that cannot lock leaves the folder to the age rule of the sweep.
        let _ = lock.lock();
        Ok(Self { dir, lock: Some(lock) })
    }

    pub(in crate::app) fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// A new empty file of the folder, readable and writable by the user only.
    pub(in crate::app) fn create_file(&self, name: &str) -> io::Result<File> {
        private_file_options().read(true).write(true).create(true).truncate(true).open(self.dir.join(name))
    }

    #[cfg(test)]
    pub(in crate::app) fn dir(&self) -> &Path {
        &self.dir
    }
}

/// Makes `dir` (its parent exists) as 0700, failing when it exists.
fn make_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

impl Drop for Spill {
    fn drop(&mut self) {
        drop(self.lock.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Removes what runs that never got to clean up left under `parent` (the same sweep a new run makes, for when a Data Compare tab opens
/// and none has run yet). Blocking (it lists a folder).
pub(in crate::app) fn sweep_stale(parent: &Path) {
    if is_own_folder(parent) {
        sweep(&parent.join("tablex-compare"));
    }
}

fn age_of(path: &Path) -> Option<Duration> {
    std::fs::metadata(path).and_then(|meta| meta.modified()).ok().and_then(|modified| modified.elapsed().ok())
}

/// Removes the run folders of `root` whose run is over (see the top of this file). Nothing is touched unless `root` is the user's own
/// real folder; a link inside it is never followed.
fn sweep(root: &Path) {
    sweep_with(root, &|lock: &File| lock.try_lock());
}

/// [`sweep`] with the way a lock is tried given (a test makes a file system that cannot lock).
fn sweep_with(root: &Path, try_lock: &dyn Fn(&File) -> Result<(), TryLockError>) {
    if !is_own_folder(root) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_run = entry.file_type().is_ok_and(|kind| kind.is_dir() && !kind.is_symlink()) && entry.file_name().to_string_lossy().starts_with("run-");
        if !is_run {
            continue;
        }
        let lock_path = path.join(".lock");
        let over = match File::open(&lock_path) {
            Ok(lock) => match try_lock(&lock) {
                // Locked by nobody: over, unless it is only just made (its run has not locked it yet; an mtime in the future is no age).
                Ok(()) => age_of(&lock_path).is_some_and(|age| age > STARTING),
                Err(TryLockError::WouldBlock) => false,
                // Cannot lock here: the age of the folder decides.
                Err(TryLockError::Error(_)) => age_of(&path).is_some_and(|age| age > ABANDONED),
            },
            Err(_) => age_of(&path).is_some_and(|age| age > ABANDONED),
        };
        if over {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// A test sweeps with a file system that cannot lock.
#[cfg(test)]
pub(in crate::app) fn sweep_without_locks(parent: &Path) {
    sweep_with(&parent.join("tablex-compare"), &|_: &File| Err(TryLockError::Error(io::Error::other("this file system has no locks"))));
}
