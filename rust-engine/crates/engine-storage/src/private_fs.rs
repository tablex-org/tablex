//! Owner-only files and directories: the data dir holds secrets (a settings file, query history,
//! logs, the instance lock), so on Unix it is 0700 and the files tablex creates in it 0600. On
//! other platforms the user's profile folder already is private and these are no-ops.

use std::fs::OpenOptions;
use std::io;
use std::path::Path;

/// Creates `dir` (and its missing parents) as 0700, and tightens an existing one that group or
/// others can enter. Only a directory the current user owns is changed: a directory somebody
/// else owns (or a symlink to one) is left as it is, and [`owned_by_current_user`] says so.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let meta = std::fs::symlink_metadata(dir)?;
        if meta.is_dir() && owned_by_current_user(dir)? && meta.permissions().mode() & 0o077 != 0 {
            // Best effort: a filesystem without Unix modes (vfat, exFAT, CIFS) refuses the chmod.
            match std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
                Err(error) if !chmod_unsupported(&error) => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Whether a failed chmod only says the filesystem or mount has no permission bits to set
/// (EPERM, ENOTSUP/EOPNOTSUPP, EROFS), as opposed to a real fault.
#[cfg(unix)]
fn chmod_unsupported(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        code == libc::EPERM || code == libc::EROFS || code == libc::ENOTSUP || code == libc::EOPNOTSUPP
    })
}

/// Whether the current user owns `path` (always true off Unix, where there is no owner check).
pub fn owned_by_current_user(path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        Ok(std::fs::metadata(path)?.uid() == unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(true)
    }
}

/// Options that create a file as 0600 (Unix) from its first byte on.
pub fn private_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

/// Makes an existing regular file the current user owns 0600 when group or others can read it
/// (never through a symlink). Returns whether it changed anything.
pub fn tighten_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.is_file() || meta.permissions().mode() & 0o077 == 0 {
            return false;
        }
        owned_by_current_user(path).unwrap_or(false)
            && std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_new_data_dir_is_0700_and_a_loose_one_is_tightened() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a/tablex");
        ensure_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        // Only tightened: a stricter mode stays.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        ensure_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o500);
    }

    #[test]
    fn only_a_filesystem_without_modes_may_refuse_the_chmod() {
        for code in [libc::EPERM, libc::EROFS, libc::ENOTSUP, libc::EOPNOTSUPP] {
            assert!(chmod_unsupported(&io::Error::from_raw_os_error(code)), "errno {code}");
        }
        for code in [libc::EACCES, libc::EIO, libc::ENOENT] {
            assert!(!chmod_unsupported(&io::Error::from_raw_os_error(code)), "errno {code}");
        }
        assert!(!chmod_unsupported(&io::Error::other("no errno")));
    }

    #[test]
    fn a_symlinked_dir_is_not_chmodded_through_the_link() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        ensure_private_dir(&link).unwrap();
        assert_eq!(mode(&target), 0o755);
    }

    #[test]
    fn private_files_are_created_0600_and_loose_ones_tightened() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("f");
        private_file_options().write(true).create_new(true).open(&file).unwrap();
        assert_eq!(mode(&file), 0o600);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(tighten_file(&file));
        assert_eq!(mode(&file), 0o600);
        assert!(!tighten_file(&file), "nothing left to change");
        assert!(owned_by_current_user(&file).unwrap());
    }
}
