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
        use std::os::unix::fs::PermissionsExt;
        ensure_private_dir_with(dir, |dir| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// [`ensure_private_dir`] with the chmod of a loose folder given (a test makes it fail).
#[cfg(unix)]
fn ensure_private_dir_with(dir: &Path, chmod: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let meta = std::fs::symlink_metadata(dir)?;
        if meta.is_dir() && owned_by_current_user(dir)? && meta.permissions().mode() & 0o077 != 0 {
            // Best effort, whatever the error: a filesystem without Unix modes (vfat, exFAT, CIFS, FUSE,
            // SMB) refuses the chmod with EPERM, EROFS, ENOTSUP, EACCES, ENOSYS or EINVAL, and a folder
            // that cannot be tightened must not keep the app from writing to it. A folder made here
            // is already 0700 (above). Whoever needs the folder to be private checks it
            // (`single_instance` takes the owner check, [`owned_by_current_user`]).
            let _ = chmod(dir);
        }
        Ok(())
    }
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
    fn a_loose_dir_that_refuses_the_chmod_is_still_usable_whatever_the_error() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("tablex");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // FUSE and SMB mounts say EACCES, ENOSYS or EINVAL as well as EPERM, EROFS and ENOTSUP.
        for code in [libc::EPERM, libc::EROFS, libc::ENOTSUP, libc::EOPNOTSUPP, libc::EACCES, libc::ENOSYS, libc::EINVAL, libc::EIO] {
            let mut asked = 0;
            ensure_private_dir_with(&dir, |_| {
                asked += 1;
                Err(io::Error::from_raw_os_error(code))
            })
            .unwrap_or_else(|error| panic!("errno {code}: {error}"));
            assert_eq!(asked, 1, "errno {code}: the chmod was tried");
        }
        // A folder that cannot be made at all is still an error.
        let file = root.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(ensure_private_dir(&file.join("sub")).is_err());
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
