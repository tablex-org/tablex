//! The app channel on Unix: a Unix domain socket in a private folder (see the module docs of
//! [`super`]).

use super::wire::{self, accept_loop, Auth, Duplex};
use super::*;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The user id of the process at the other end of `stream`, where the platform tells
/// (`None`: it does not, and the socket's own permissions are all there is).
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly"))]
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let (mut uid, mut gid) = (0 as libc::uid_t, 0 as libc::gid_t);
    // SAFETY: the descriptor is open for the call, and both pointers are to live variables.
    let status = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    (status == 0).then_some(uid)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is open for the call; `credentials` and `length` are live and
    // `length` is the size of `credentials`.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    (status == 0).then_some(credentials.uid)
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd", target_os = "dragonfly", target_os = "linux", target_os = "android")))]
fn peer_uid(_stream: &UnixStream) -> Option<u32> {
    None
}

impl Duplex for UnixStream {
    fn try_clone(&self) -> io::Result<Self> {
        UnixStream::try_clone(self)
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        UnixStream::set_read_timeout(self, timeout)
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        UnixStream::set_write_timeout(self, timeout)
    }

    fn shutdown_read(&self) {
        let _ = self.shutdown(std::net::Shutdown::Read);
    }

    /// Whether the process at the other end is not known to be of this user.
    fn peer_is_stranger(&self) -> bool {
        peer_uid(self).is_none_or(|uid| uid != euid())
    }
}

/// Why the folder of the socket at `path` cannot be trusted, if it cannot: it has to be this
/// user's and closed to writing by group and others (anyone who can write there can replace the
/// socket and the token file, whatever their modes).
fn folder_untrusted(path: &Path) -> Option<&'static str> {
    let parent = path.parent()?;
    // Not through a link: a link to a folder is another folder that may be anyone's.
    let Ok(meta) = std::fs::symlink_metadata(parent) else {
        return Some("cannot be looked at");
    };
    if !meta.file_type().is_dir() {
        Some("is not a folder")
    } else if meta.uid() != euid() {
        Some("belongs to another user")
    } else if meta.mode() & 0o077 != 0 {
        Some("is open to other users")
    } else {
        None
    }
}

/// See [`super::remove_legacy_files`].
pub(super) fn remove_legacy(dir: &Path) {
    let (socket, token) = (dir.join(SOCKET_FILE), token_path_for(&dir.join(SOCKET_FILE)));
    match std::fs::symlink_metadata(&socket) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == euid() => {
            // Somebody answers: an older tablex that is still running keeps its files.
            if UnixStream::connect(&socket).is_ok() {
                return;
            }
            let _ = std::fs::remove_file(&socket);
        }
        Ok(_) => return,
        Err(_) => {}
    }
    // Only a token file: exactly 64 hex digits (and a newline), and ours.
    let ours = std::fs::symlink_metadata(&token)
        .is_ok_and(|meta| meta.file_type().is_file() && meta.uid() == euid() && meta.len() <= 65);
    let looks_like_one = ours
        && std::fs::read_to_string(&token).is_ok_and(|text| {
            let text = text.strip_suffix('\n').unwrap_or(&text);
            text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
    if looks_like_one {
        let _ = std::fs::remove_file(&token);
    }
}

/// The longest a socket address (and so the path of a socket) may be: `sun_path` holds 104
/// bytes on macOS (108 on Linux), the last for the end of the string.
const MAX_SUN_PATH: usize = 103;

/// Why the socket at `path` cannot be bound or reached for its length, if it cannot.
fn path_too_long(path: &Path) -> Option<String> {
    // Binding goes through a staging folder beside it: `<folder>/.<name>.<pid>.tmp/s`.
    let name = path.file_name().map_or(0, |name| name.len());
    let folder = path.parent().map_or(0, |folder| folder.as_os_str().len());
    let staged = folder + name + 24;
    (staged > MAX_SUN_PATH).then(|| {
        format!(
            "the socket path {} is too long for a Unix socket ({staged} of {MAX_SUN_PATH} bytes): \
             set XDG_RUNTIME_DIR or TMPDIR to a shorter folder",
            path.display()
        )
    })
}

/// Why `path` is not a file this user can trust to be theirs and private, if it is not: it must
/// be (a `socket` or a regular file) owned by this user and closed to group and others, and
/// never reached through a link.
fn untrusted(meta: &std::fs::Metadata, socket: bool) -> Option<&'static str> {
    let kind_ok = if socket { meta.file_type().is_socket() } else { meta.file_type().is_file() };
    if !kind_ok {
        return Some("is not the kind of file it should be");
    }
    if meta.uid() != euid() {
        return Some("belongs to another user");
    }
    if meta.mode() & 0o077 != 0 {
        return Some("is open to other users");
    }
    None
}

/// The token of the app listening at `socket`, if the token file is the app's own and private.
pub(super) fn read_token(socket: &Path) -> Result<String, ClientError> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(token_path_for(socket))
        .map_err(|error| wire::token_error(&error))?;
    let meta = file
        .metadata()
        .map_err(|error| ClientError::Failed(error.to_string()))?;
    if let Some(why) = untrusted(&meta, false) {
        return Err(ClientError::Failed(format!("the approval token {why}")));
    }
    wire::parse_token(file)
}

/// The connection to the app: a socket that is a socket, owned by this user and closed to others (a
/// program of another user that made one where this one looks cannot be talked to), whose peer is a
/// process of this user.
pub(super) fn connect(path: &Path) -> Result<UnixStream, ClientError> {
    if let Some(why) = path_too_long(path) {
        return Err(ClientError::Failed(why));
    }
    let meta = std::fs::symlink_metadata(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => ClientError::NotRunning,
        _ => ClientError::Failed(error.to_string()),
    })?;
    if let Some(why) = untrusted(&meta, true) {
        return Err(ClientError::Failed(format!("the tablex socket {why}")));
    }
    if let Some(why) = folder_untrusted(path) {
        return Err(ClientError::Failed(format!("the folder of the tablex socket {why}")));
    }
    let stream = UnixStream::connect(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => ClientError::NotRunning,
        _ => ClientError::Failed(error.to_string()),
    })?;
    if stream.peer_is_stranger() {
        return Err(ClientError::Failed(
            "the program behind the tablex socket is not run by this user".into(),
        ));
    }
    Ok(stream)
}

/// The app's end: removes its socket file when dropped.
pub struct Listener {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    accepting: Option<JoinHandle<()>>,
    /// Device and inode of the socket file this listener made.
    identity: (u64, u64),
    /// The token file this listener wrote, and what is in it.
    token_file: (PathBuf, Arc<str>),
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listener").field("path", &self.path).finish()
    }
}

impl Listener {
    /// Starts listening on `path` and returns at once; the accepting runs on its own thread.
    ///
    /// A socket another tablex answers on is left alone ([`BindError::InUse`]); a file nobody
    /// answers on (a crashed run) is replaced; a file that is not a socket is never touched.
    /// The socket is made in a private (0700) folder, set to 0600 and then moved into place, so
    /// no other user can connect at any moment. The launch's token is written (0600) to
    /// `app.token` beside it before the socket appears.
    pub fn bind(path: &Path, handler: Handler) -> Result<Self, BindError> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("the socket path has no folder"))?;
        if let Some(why) = path_too_long(path) {
            return Err(io::Error::other(why).into());
        }
        // The folder of the channel is made 0700 (the umask only takes bits away); a folder that
        // is there already must be as private, or nothing is listened on in it.
        if let Some(ancestor) = parent.parent() {
            std::fs::create_dir_all(ancestor)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(why) = folder_untrusted(path) {
            return Err(io::Error::other(format!(
                "the folder of the socket {why}; not listening in it (it has to be yours, mode 0700)"
            ))
            .into());
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.file_type().is_socket() => {
                return Err(io::Error::other(format!(
                    "{} exists and is not a socket; not replacing it",
                    path.display()
                ))
                .into());
            }
            Ok(_) => {
                // A connection that fails means nobody is behind the file: left over from a
                // run that did not clean up.
                if UnixStream::connect(path).is_ok() {
                    return Err(BindError::InUse(path.to_path_buf()));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let staging = parent.join(format!(
            ".{}.{}.tmp",
            path.file_name().map_or_else(|| "sock".into(), |n| n.to_string_lossy()),
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
        let token: Arc<str> = random_hex(32).into();
        let auth = Arc::new(Auth::new(&token));
        let token_path = token_path_for(path);
        let made = (|| {
            use std::os::unix::fs::OpenOptionsExt;
            let socket = staging.join("s");
            let listener = UnixListener::bind(&socket)?;
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
            // Made private from the first byte, in the private folder, then moved into place
            // (the file of a crashed run is replaced).
            let file = staging.join("t");
            let mut out = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file)?;
            out.write_all(token.as_bytes())?;
            drop(out);
            std::fs::rename(&file, &token_path)?;
            if let Err(error) = std::fs::rename(&socket, path) {
                let _ = std::fs::remove_file(&token_path);
                return Err(error);
            }
            Ok::<_, io::Error>(listener)
        })();
        let _ = std::fs::remove_dir_all(&staging);
        let listener = made?;
        let meta = std::fs::symlink_metadata(path)?;
        let stop = Arc::new(AtomicBool::new(false));
        let accepting = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("tablex-app-channel".into())
                .spawn(move || {
                    accept_loop(
                        || loop {
                            match listener.accept() {
                                Ok((stream, _)) => return Some(stream),
                                // A listener that cannot accept (no descriptors left) still ends
                                // when it is dropped.
                                Err(_) if stop.load(Ordering::SeqCst) => return None,
                                Err(_) => {}
                            }
                        },
                        &stop,
                        &handler,
                        &auth,
                    )
                })?
        };
        Ok(Self {
            path: path.to_path_buf(),
            stop,
            accepting: Some(accepting),
            identity: (meta.dev(), meta.ino()),
            token_file: (token_path, token),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Only the file this listener made is its to remove or to knock on (another tablex may
        // have replaced it since: then it is not touched, and this listener's thread, which
        // nothing can reach any more, ends with the process).
        let ours = std::fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity);
        if !ours {
            return;
        }
        // `accept` only returns for a connection: make one, so the thread sees the flag.
        let _ = UnixStream::connect(&self.path);
        if let Some(thread) = self.accepting.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
        // The token goes too, unless another launch has already written its own.
        let (token_path, token) = &self.token_file;
        if std::fs::read_to_string(token_path).is_ok_and(|text| text == **token) {
            let _ = std::fs::remove_file(token_path);
        }
    }
}
