//! One tablex window per data dir. The app takes an exclusive lock on a file in the data dir
//! and holds it until the process ends (the OS drops it on a crash too), so a second launch on
//! the same data finds the lock taken and does not open a second app writing the same stores.
//! `tablex-mcp` shares the data dir on purpose and never takes this lock.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

/// The lock file inside the data dir.
const LOCK_FILE: &str = "tablex.lock";

/// The held lock: dropping it (or ending the process) releases it.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

pub enum Acquired {
    Held(InstanceLock),
    /// Another process holds the lock on this data dir.
    Taken,
}

/// Takes the lock of `data_dir` (created 0700 when missing, tightened when it is looser). `Err`
/// is an unusable data dir, which includes one another user owns (that user could plant the lock
/// file or read what the app writes); the caller starts anyway without the lock, since a
/// read-only dir must not keep the app from opening. The lock file is opened 0600 and never
/// through a symlink.
pub fn acquire(data_dir: &Path) -> io::Result<Acquired> {
    engine_storage::private_fs::ensure_private_dir(data_dir)?;
    if !engine_storage::private_fs::owned_by_current_user(data_dir)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the data directory belongs to another user",
        ));
    }
    let path = data_dir.join(LOCK_FILE);
    engine_storage::private_fs::tighten_file(&path);
    let mut options = engine_storage::private_fs::private_file_options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    let file = options.open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Acquired::Held(InstanceLock { _file: file })),
        Err(TryLockError::WouldBlock) => Ok(Acquired::Taken),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(result: io::Result<Acquired>) -> Option<InstanceLock> {
        match result.expect("the lock file opens") {
            Acquired::Held(lock) => Some(lock),
            Acquired::Taken => None,
        }
    }

    #[test]
    fn a_second_acquire_on_the_same_dir_fails_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let first = held(acquire(dir.path())).expect("the first acquire succeeds");
        assert!(held(acquire(dir.path())).is_none(), "the dir is taken");
        drop(first);
        assert!(held(acquire(dir.path())).is_some(), "released on drop");
    }

    #[test]
    fn different_dirs_do_not_block_each_other() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let first = held(acquire(a.path()));
        let second = held(acquire(&b.path().join("not-yet-created")));
        assert!(first.is_some() && second.is_some());
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn mode(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        }

        #[test]
        fn the_lock_file_is_0600_and_a_loose_data_dir_becomes_0700() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            let _lock = held(acquire(dir.path())).unwrap();
            assert_eq!(mode(dir.path()), 0o700);
            assert_eq!(mode(&dir.path().join(LOCK_FILE)), 0o600);
        }

        #[test]
        fn a_symlinked_lock_file_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("target");
            std::fs::write(&target, "x").unwrap();
            std::os::unix::fs::symlink(&target, dir.path().join(LOCK_FILE)).unwrap();
            assert!(acquire(dir.path()).is_err());
        }

        #[test]
        fn a_data_dir_of_another_user_is_refused() {
            // SAFETY: `geteuid` cannot fail.
            if unsafe { libc::geteuid() } == 0 {
                return; // root owns everything
            }
            let error = acquire(Path::new("/usr")).err().expect("root's /usr is not ours");
            assert!(error.kind() == io::ErrorKind::PermissionDenied, "{error}");
        }
    }
}
