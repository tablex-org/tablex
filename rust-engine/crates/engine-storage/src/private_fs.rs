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

/// [`ensure_private_dir`] for a folder that holds a secret others must not be able to swap (a key
/// file, a token file): after the best-effort tighten the folder must still be one nobody else
/// can put a file in, or this is `PermissionDenied`. That is a folder (a symlink is followed, and
/// its target checked) that
/// * the current user owns, and
/// * group and others cannot write to, unless it has the sticky bit (they cannot replace what
///   is ours there).
///
/// A folder the user owns that only refused the chmod (a filesystem without Unix modes) passes
/// when it meets this, and so does any 0755 one: only writers can swap a file. Off Unix the
/// folder inherits the ACL of the user's profile and this is [`ensure_private_dir`].
pub fn ensure_trusted_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure_trusted_dir_with(dir, |dir| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)))
    }
    #[cfg(not(unix))]
    {
        ensure_private_dir(dir)
    }
}

/// [`ensure_trusted_dir`] with the chmod of a loose folder given (a test makes it fail).
#[cfg(unix)]
fn ensure_trusted_dir_with(dir: &Path, chmod: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    ensure_private_dir_with(dir, chmod)?;
    let refuse = |why: &str| Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} {why}", dir.display())));
    // What the folder is, not what a link to it says.
    let real = std::fs::canonicalize(dir)?;
    let meta = std::fs::metadata(&real)?;
    if !meta.is_dir() {
        return refuse("is not a folder");
    }
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    if meta.uid() != unsafe { libc::geteuid() } {
        return refuse("belongs to another user, who could replace the file in it");
    }
    let mode = meta.permissions().mode();
    if mode & 0o022 != 0 && mode & 0o1000 == 0 {
        return refuse("can be written to by other users, who could replace the file in it, and could not be made private");
    }
    Ok(())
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

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn refuses_chmod(_: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EPERM))
    }

    fn is_root() -> bool {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_trusted_dir_is_made_private_and_a_new_one_is_0700() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a/b");
        ensure_trusted_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        for loose in [0o755, 0o775, 0o777] {
            set_mode(&dir, loose);
            ensure_trusted_dir(&dir).unwrap();
            assert_eq!(mode(&dir), 0o700, "{loose:o} is tightened");
        }
    }

    #[test]
    fn a_folder_that_refuses_the_chmod_is_taken_only_when_nobody_else_can_write_in_it() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("tablex");
        std::fs::create_dir(&dir).unwrap();
        // Ours and readable by others only (an odd filesystem, or an old 0755 folder): fine.
        for ok in [0o700, 0o750, 0o755, 0o1777, 0o1770] {
            set_mode(&dir, ok);
            ensure_trusted_dir_with(&dir, refuses_chmod).unwrap_or_else(|error| panic!("{ok:o}: {error}"));
        }
        // Writable by group or others with no sticky bit: somebody else could swap the file.
        for bad in [0o770, 0o775, 0o702, 0o707, 0o777, 0o720] {
            set_mode(&dir, bad);
            let error = ensure_trusted_dir_with(&dir, refuses_chmod).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{bad:o}");
        }
        // The same folder, when the chmod works, is simply tightened.
        set_mode(&dir, 0o777);
        ensure_trusted_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn a_folder_of_another_user_is_refused_whatever_its_mode() {
        if is_root() {
            return;
        }
        // `/` belongs to root and is 0755: nobody but root can swap files there, yet it is not ours.
        let error = ensure_trusted_dir(Path::new("/")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("another user"), "{error}");
    }

    #[test]
    fn a_symlinked_folder_is_judged_by_its_target() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        // A private or merely readable target is fine, and the link is not chmodded through.
        for ok in [0o700, 0o755] {
            set_mode(&target, ok);
            ensure_trusted_dir(&link).unwrap();
            assert_eq!(mode(&target), ok);
        }
        // A target others can write in is refused: the link would hide it.
        set_mode(&target, 0o775);
        assert_eq!(ensure_trusted_dir(&link).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(mode(&target), 0o775, "still not tightened through the link");
        // A link to somebody else's folder, and a link to a file, are refused too.
        if !is_root() {
            let to_root = root.path().join("to_root");
            std::os::unix::fs::symlink("/", &to_root).unwrap();
            assert_eq!(ensure_trusted_dir(&to_root).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        let file = root.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        let to_file = root.path().join("to_file");
        std::os::unix::fs::symlink(&file, &to_file).unwrap();
        assert!(ensure_trusted_dir(&to_file).is_err());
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
