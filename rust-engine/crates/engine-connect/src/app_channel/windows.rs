//! The app channel on Windows: a named pipe, `\\.\pipe\tablex-<hash of the folder of the socket
//! path>` (see the module docs of [`super`]). The pipe is in byte mode with overlapped I/O, so a
//! read or a write can have a time limit and a blocked read can be woken, as on a Unix socket.

use super::wire::{self, accept_loop, Auth, Duplex};
use super::*;
use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND,
    ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, GetLengthSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, RevertToSelf,
    TokenIntegrityLevel, TokenUser, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
    ImpersonateNamedPipeClient, WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken,
    ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// A Windows handle, closed when dropped.
struct Handle(HANDLE);

// SAFETY: a handle is a number the kernel looks up; any thread may use or close it.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value and closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

fn os_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

fn event(manual_reset: bool) -> io::Result<Handle> {
    // SAFETY: no pointers but null ones (no attributes, no name).
    let event = unsafe { CreateEventW(null(), manual_reset.into(), 0, null()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Handle(event))
}

/// The medium integrity level: what a program started by the user runs at, and the lowest level
/// the pipe and the token file are open to (a program of the same user at the low level, as a
/// sandboxed one runs, has no access).
const MEDIUM_INTEGRITY: u32 = 0x2000;

fn open_process_token(process: HANDLE) -> Option<Handle> {
    let mut token: HANDLE = null_mut();
    // SAFETY: `token` is a live variable; the handle it receives is closed by `Handle`.
    (unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } != 0).then(|| Handle(token))
}

/// What `GetTokenInformation` says of `token` for `class`, in a buffer aligned for its structure.
fn token_information(token: &Handle, class: i32) -> Option<Vec<u64>> {
    let mut length = 0;
    // SAFETY: asks only for the size, with no buffer.
    unsafe { GetTokenInformation(token.0, class, null_mut(), 0, &mut length) };
    if length == 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
        return None;
    }
    let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
    // SAFETY: the buffer holds `length` bytes.
    let read = unsafe { GetTokenInformation(token.0, class, buffer.as_mut_ptr().cast(), length, &mut length) };
    (read != 0).then_some(buffer)
}

/// The integrity level of `process` (the last part of the SID of its token's label).
fn integrity_of(process: HANDLE) -> Option<u32> {
    let buffer = token_information(&open_process_token(process)?, TokenIntegrityLevel)?;
    // SAFETY: the buffer was filled with a `TOKEN_MANDATORY_LABEL` and the SID it points to.
    unsafe {
        let sid = (*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        (count > 0).then(|| *GetSidSubAuthority(sid, u32::from(count) - 1))
    }
}

/// The user of a process: its `TOKEN_USER` and the SID that points into it.
struct UserSid(Vec<u64>);

impl UserSid {
    /// The user of `process` (a handle with at least `PROCESS_QUERY_LIMITED_INFORMATION`).
    fn of(process: HANDLE) -> Option<Self> {
        Self::of_token(&open_process_token(process)?)
    }

    /// The user of the client at the other end of `pipe` (one end the listener made), from its
    /// identity as the pipe knows it: this works for a client of a higher integrity level (an
    /// elevated program), whose process cannot be opened.
    fn of_pipe_client(pipe: HANDLE) -> Option<Self> {
        let mut token: HANDLE = null_mut();
        // SAFETY: the thread acts as the client only until `RevertToSelf`, which is called before
        // anything else is done; the token handle stays valid after it. The client opened the pipe
        // with `SECURITY_IDENTIFICATION`, so this thread can look at who it is but not act as it.
        let (opened, reverted) = unsafe {
            if ImpersonateNamedPipeClient(pipe) == 0 {
                return None;
            }
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
            (opened, RevertToSelf())
        };
        let token = (opened != 0).then(|| Handle(token));
        // A thread that cannot stop being the client is not used for anything more: nothing is
        // answered on this connection.
        if reverted == 0 {
            return None;
        }
        Self::of_token(&token?)
    }

    fn of_token(token: &Handle) -> Option<Self> {
        token_information(token, TokenUser).map(Self)
    }

    fn this_process() -> Option<Self> {
        // SAFETY: the pseudo handle of the current process needs no closing.
        Self::of(unsafe { GetCurrentProcess() })
    }

    fn sid(&self) -> PSID {
        // SAFETY: the buffer was filled with a `TOKEN_USER` whose SID follows it in the buffer.
        unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn bytes(&self) -> &[u8] {
        sid_bytes(self.sid())
    }
}

fn sid_bytes<'a>(sid: PSID) -> &'a [u8] {
    // SAFETY: the SID is `GetLengthSid` bytes long, and outlives the use of the bytes.
    unsafe { std::slice::from_raw_parts(sid.cast(), GetLengthSid(sid) as usize) }
}

/// Whether process `pid` is run by this user, at an integrity level not below the medium one (or
/// this program's own, if that is lower): a program of the low level, which cannot open the pipe or
/// the token file, must not be the one that answers on a pipe. A process whose user or level
/// cannot be told is not.
fn process_is_ours(pid: u32) -> bool {
    // SAFETY: the pseudo handle of the current process needs no closing.
    let (Some(ours), Some(own_level)) = (UserSid::this_process(), integrity_of(unsafe { GetCurrentProcess() }))
    else {
        return false;
    };
    // SAFETY: plain values; the handle is closed by `Handle`.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return false;
    }
    let process = Handle(process);
    UserSid::of(process.0).is_some_and(|theirs| theirs.bytes() == ours.bytes())
        && integrity_of(process.0).is_some_and(|level| level >= own_level.min(MEDIUM_INTEGRITY))
}

/// Whether the pipe object `pipe` is owned by this user (the process id of its server may have
/// been reused by the time it is looked at).
fn pipe_owner_is_ours(pipe: HANDLE) -> bool {
    let Some(ours) = UserSid::this_process() else {
        return false;
    };
    let (mut owner, mut descriptor) = (null_mut(), null_mut());
    // SAFETY: a live pipe and live variables; the descriptor is freed below.
    let status = unsafe {
        GetSecurityInfo(pipe, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, null_mut(), null_mut(), null_mut(), &mut descriptor)
    };
    if status != 0 {
        return false;
    }
    let same = !owner.is_null() && sid_bytes(owner) == ours.bytes();
    // SAFETY: allocated by `GetSecurityInfo`, which says to free it with `LocalFree`.
    unsafe { LocalFree(descriptor) };
    same
}

/// Why the open file `file` is not private to this user, or `None` when it is: it is owned by this
/// user (or by Administrators or SYSTEM, which a file of an elevated program is), it has an access
/// list, and that list lets in no one but this user, SYSTEM and Administrators (the Windows
/// counterpart of the Unix `0o077` check). Only the entries that allow are looked at; one that
/// denies, audits or labels gives no access. The caller opened the file itself, so this is a check of
/// the file that is read, not of a path that can change.
pub fn file_open_to_others(file: &std::fs::File) -> Option<&'static str> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Security::Authorization::SE_FILE_OBJECT;
    use windows_sys::Win32::Security::{
        GetAce, IsWellKnownSid, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, WinBuiltinAdministratorsSid,
        WinLocalSystemSid,
    };
    let Some(ours) = UserSid::this_process() else {
        return Some("the account running this program could not be told");
    };
    let trusted = |sid: PSID| {
        // SAFETY: a SID inside a descriptor that is alive for the whole check.
        sid_bytes(sid) == ours.bytes()
            || unsafe { IsWellKnownSid(sid, WinLocalSystemSid) != 0 || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0 }
    };
    let (mut owner, mut dacl, mut descriptor): (PSID, *mut ACL, *mut c_void) = (null_mut(), null_mut(), null_mut());
    // SAFETY: a live file handle and live variables; the descriptor is freed below.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Some("its access list could not be read");
    }
    let problem = (|| {
        if owner.is_null() || !trusted(owner) {
            return Some("is owned by another account");
        }
        if dacl.is_null() {
            // No access list at all gives everybody full access.
            return Some("has no access list, so every account can open it");
        }
        // SAFETY: `dacl` points into the live descriptor.
        let count = unsafe { (*dacl).AceCount };
        for index in 0..count {
            let mut entry: *mut c_void = null_mut();
            // SAFETY: `index` is below the entry count of the list.
            if unsafe { GetAce(dacl, u32::from(index), &mut entry) } == 0 || entry.is_null() {
                return Some("its access list could not be read");
            }
            // SAFETY: every entry starts with an `ACE_HEADER`.
            let kind = unsafe { (*entry.cast::<ACE_HEADER>()).AceType };
            match kind {
                // ACCESS_ALLOWED_ACE: header, mask, then the SID.
                0 => {
                    // SAFETY: an allow entry is an `ACCESS_ALLOWED_ACE`, whose SID starts at `SidStart`.
                    let sid = unsafe { std::ptr::addr_of_mut!((*entry.cast::<ACCESS_ALLOWED_ACE>()).SidStart) };
                    if !trusted(sid.cast()) {
                        return Some("lets another account open it");
                    }
                }
                // The other entries that allow (object, callback): not worth reading, never expected.
                5 | 9 | 11 | 0x0d | 0x0f => return Some("has an access entry of a kind this program does not read"),
                // Deny, audit, alarm, label and the like grant nothing.
                _ => {}
            }
        }
        None
    })();
    // SAFETY: allocated by `GetSecurityInfo`, which says to free it with `LocalFree`.
    unsafe { LocalFree(descriptor) };
    problem
}

/// A security descriptor that makes this user the owner and gives it, and nobody else, full access
/// (the default of a pipe also lets everybody read), and that keeps programs of the same user at a
/// low integrity level out: a label that denies reading, writing and running to every level below
/// medium.
struct PrivateAcl(*mut c_void);

// SAFETY: the descriptor is only read after it is made.
unsafe impl Send for PrivateAcl {}
unsafe impl Sync for PrivateAcl {}

impl PrivateAcl {
    fn new() -> io::Result<Self> {
        let user = UserSid::this_process().ok_or_else(io::Error::last_os_error)?;
        let mut text = null_mut();
        // SAFETY: the SID is valid; the string it makes is freed below.
        if unsafe { ConvertSidToStringSidW(user.sid(), &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `text` is a NUL-terminated string.
        let sid = unsafe {
            let mut length = 0;
            while *text.add(length) != 0 {
                length += 1;
            }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            sid
        };
        // Protected (nothing is inherited), and one entry: this user, all access. The owner is this
        // user whatever the token's default owner is (an elevated program's is the administrators).
        let sddl = wide(format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NWNRNX;;;ME)"));
        let mut descriptor = null_mut();
        // SAFETY: `sddl` is NUL-terminated; the descriptor is freed when `self` is dropped.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for PrivateAcl {
    fn drop(&mut self) {
        // SAFETY: allocated by the conversion, which says to free it with `LocalFree`.
        unsafe { LocalFree(self.0) };
    }
}

/// `\\.\pipe\tablex-<16 hex digits>`: named after the folder of `socket` (resolved, so both ends
/// reach the same name by any spelling of the path) and its file name.
fn pipe_name(socket: &Path) -> Vec<u16> {
    let folder = socket.parent().unwrap_or(Path::new(""));
    let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let name = socket.file_name().unwrap_or_default();
    // Paths on Windows do not differ by case.
    let key = format!("{}|{}", folder.to_string_lossy(), name.to_string_lossy()).to_lowercase();
    let digest = Sha256::digest(frame(&[b"tablex-pipe-v1", key.as_bytes()]));
    wide(format!(r"\\.\pipe\tablex-{}", &hex(&digest)[..16]))
}

fn name_text(name: &[u16]) -> String {
    String::from_utf16_lossy(&name[..name.len() - 1])
}

/// One instance of the pipe. The first one (`first`) fails when another exists: a second tablex.
fn create_instance(name: &[u16], acl: &PrivateAcl, first: bool) -> io::Result<Handle> {
    let attributes = acl.attributes();
    let open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    // SAFETY: `name` is NUL-terminated and `attributes` lives through the call.
    let pipe = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            1 << 16,
            1 << 16,
            0,
            &attributes,
        )
    };
    if pipe == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(Handle(pipe))
}

/// A milliseconds count for a wait.
fn millis(timeout: Option<Duration>) -> u32 {
    timeout.map_or(INFINITE, |timeout| timeout.as_millis().clamp(1, (INFINITE - 1) as u128) as u32)
}

struct Inner {
    pipe: Handle,
    /// Set by [`Duplex::shutdown_read`]: reads end, whichever thread is in one.
    wake: Handle,
    read_event: Handle,
    write_event: Handle,
    read_timeout: AtomicU32,
    write_timeout: AtomicU32,
    /// This is the end the listener made (not the client's).
    server: bool,
    /// The user of the client has been found to be this user (the listener's end, after its first
    /// read: a pipe tells who the client is only once the server has read from it).
    peer_checked: AtomicBool,
}

/// A connected pipe; clones share the connection and its timeouts. One thread reads at a time and
/// one writes at a time (the two share nothing but the pipe): the connection has one event for the
/// reads and one for the writes, as every user of a `Duplex` here keeps to.
pub(super) struct Stream(Arc<Inner>);

impl Stream {
    fn new(pipe: Handle, server: bool) -> io::Result<Self> {
        Ok(Self(Arc::new(Inner {
            pipe,
            wake: event(true)?,
            read_event: event(true)?,
            write_event: event(true)?,
            read_timeout: AtomicU32::new(INFINITE),
            write_timeout: AtomicU32::new(INFINITE),
            server,
            peer_checked: AtomicBool::new(false),
        })))
    }

    /// One read or write (`start` begins it) that ends within `timeout` milliseconds, and, for a
    /// read, when the connection is woken. Nothing is left running when this returns.
    fn transfer(
        &self,
        event: &Handle,
        timeout: u32,
        interruptible: bool,
        start: impl FnOnce(*mut OVERLAPPED) -> i32,
    ) -> io::Result<usize> {
        let inner = &*self.0;
        // SAFETY: all zeroes is a valid `OVERLAPPED`; it, and the buffer `start` was given, live
        // until the operation is over, which is awaited below whatever happens.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.0;
        unsafe { ResetEvent(event.0) };
        let mut done = start(&mut overlapped) != 0;
        if !done {
            match unsafe { GetLastError() } {
                ERROR_IO_PENDING => {}
                code => return Err(os_error(code)),
            }
        }
        let mut interrupted = None;
        if !done {
            let handles = [event.0, inner.wake.0];
            let count = if interruptible { 2 } else { 1 };
            // SAFETY: `handles` holds `count` live handles.
            let waited = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, timeout) };
            done = waited == WAIT_OBJECT_0;
            if !done {
                interrupted = Some(waited);
                // SAFETY: `overlapped` is the one the operation was started with.
                unsafe { CancelIoEx(inner.pipe.0, &overlapped) };
            }
        }
        let mut transferred = 0;
        // SAFETY: as above; this waits for the operation to end (it is cancelled when `interrupted`).
        let ended = unsafe { GetOverlappedResult(inner.pipe.0, &overlapped, &mut transferred, 1) };
        if ended != 0 {
            // Whatever completed before it was cancelled counts.
            return Ok(transferred as usize);
        }
        match (unsafe { GetLastError() }, interrupted) {
            (ERROR_OPERATION_ABORTED, Some(waited)) if waited == WAIT_OBJECT_0 + 1 => Ok(0),
            (ERROR_OPERATION_ABORTED, Some(_)) => Err(io::ErrorKind::TimedOut.into()),
            (code, _) => Err(os_error(code)),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let length = buffer.len().min(u32::MAX as usize) as u32;
        let result = self.transfer(
            &self.0.read_event,
            self.0.read_timeout.load(Ordering::Relaxed),
            true,
            // SAFETY: the buffer is `length` bytes, and outlives the read.
            |overlapped| unsafe { ReadFile(self.0.pipe.0, buffer.as_mut_ptr(), length, null_mut(), overlapped) },
        );
        if matches!(result, Ok(read) if read > 0) && self.0.server && !self.0.peer_checked.load(Ordering::Relaxed) {
            // Nothing the client sent goes on to be read as a request when it is not this user.
            let ours = UserSid::of_pipe_client(self.0.pipe.0)
                .zip(UserSid::this_process())
                .is_some_and(|(theirs, ours)| theirs.bytes() == ours.bytes());
            if !ours {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.0.peer_checked.store(true, Ordering::Relaxed);
        }
        match result {
            // The other end closed: the end of the stream, as on a socket.
            Err(error) if matches!(error.raw_os_error(), Some(code) if code as u32 == ERROR_BROKEN_PIPE || code as u32 == ERROR_PIPE_NOT_CONNECTED) => {
                Ok(0)
            }
            result => result,
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let length = buffer.len().min(u32::MAX as usize) as u32;
        self.transfer(
            &self.0.write_event,
            self.0.write_timeout.load(Ordering::Relaxed),
            false,
            // SAFETY: the buffer is `length` bytes, and outlives the write.
            |overlapped| unsafe { WriteFile(self.0.pipe.0, buffer.as_ptr(), length, null_mut(), overlapped) },
        )
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Duplex for Stream {
    fn try_clone(&self) -> io::Result<Self> {
        Ok(Self(Arc::clone(&self.0)))
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.read_timeout.store(millis(timeout), Ordering::Relaxed);
        Ok(())
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.write_timeout.store(millis(timeout), Ordering::Relaxed);
        Ok(())
    }

    fn shutdown_read(&self) {
        // SAFETY: a live event.
        unsafe { SetEvent(self.0.wake.0) };
    }

    /// On the client's side the process of the server is looked at. The listener's side finds out
    /// at its first read, which fails for a stranger (see [`Inner::peer_checked`]).
    fn peer_is_stranger(&self) -> bool {
        if self.0.server {
            return false;
        }
        let mut pid = 0;
        // SAFETY: a live pipe and a live variable.
        let told = unsafe { GetNamedPipeServerProcessId(self.0.pipe.0, &mut pid) };
        told == 0 || !process_is_ours(pid) || !pipe_owner_is_ours(self.0.pipe.0)
    }
}

/// How waiting for a client to connect ended.
enum Connected {
    Yes,
    /// The listener was told to stop.
    Stop,
    No,
}

fn wait_for_client(pipe: &Handle, stop: &Handle) -> Connected {
    let Ok(done) = event(true) else {
        return Connected::No;
    };
    // SAFETY: as in `Stream::transfer`: `overlapped` lives until the connect is over.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.hEvent = done.0;
    if unsafe { ConnectNamedPipe(pipe.0, &mut overlapped) } != 0 {
        return Connected::Yes;
    }
    match unsafe { GetLastError() } {
        // The client came before this call.
        ERROR_PIPE_CONNECTED => Connected::Yes,
        ERROR_IO_PENDING => {
            let handles = [done.0, stop.0];
            // SAFETY: two live handles.
            let waited = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            let mut transferred = 0;
            if waited == WAIT_OBJECT_0 {
                // SAFETY: the connect has ended.
                let ended = unsafe { GetOverlappedResult(pipe.0, &overlapped, &mut transferred, 0) };
                return if ended != 0 { Connected::Yes } else { Connected::No };
            }
            // SAFETY: cancels the connect, and waits until it is over, so `overlapped` can go.
            unsafe {
                CancelIoEx(pipe.0, &overlapped);
                GetOverlappedResult(pipe.0, &overlapped, &mut transferred, 1);
            }
            Connected::Stop
        }
        _ => Connected::No,
    }
}

/// A new file at `path` that only this user can open (see [`PrivateAcl`]), open for writing. Fails
/// with `AlreadyExists` when the file is there: nothing is replaced.
fn create_private_file(path: &Path, acl: &PrivateAcl) -> io::Result<std::fs::File> {
    let attributes = acl.attributes();
    let name = wide(path);
    // SAFETY: `name` is NUL-terminated and `attributes` lives through the call.
    let file = unsafe {
        CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, &attributes, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, null_mut())
    };
    if file == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: an open file handle, now owned by the `File`.
    Ok(unsafe { std::fs::File::from_raw_handle(file) })
}

/// [`create_private_file`] with the descriptor made here: for a program that keeps a secret in a
/// file of its own (`tablex-mcp`'s HTTP token), so that its own check of the access list
/// ([`file_open_to_others`]) never refuses a file it has just made.
pub fn create_new_private_file(path: &Path) -> io::Result<std::fs::File> {
    create_private_file(path, &PrivateAcl::new()?)
}

/// Writes `bytes` to a new file at `path` that only this user can open.
fn write_private_file(path: &Path, bytes: &[u8], acl: &PrivateAcl) -> io::Result<()> {
    // A file of an earlier launch is replaced (the new one is made with the access list).
    let _ = std::fs::remove_file(path);
    create_private_file(path, acl)?.write_all(bytes)
}

/// The app's end: the pipe goes, and so does the token file, when dropped. A pipe name is free
/// again once the connections of this listener have ended as well.
pub struct Listener {
    path: PathBuf,
    stop: Arc<(Handle, AtomicBool)>,
    accepting: Option<JoinHandle<()>>,
    /// The token file this listener wrote, and what is in it.
    token_file: (PathBuf, Arc<str>),
}

impl std::fmt::Debug for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listener").field("path", &self.path).finish()
    }
}

/// Why the first instance of the pipe cannot be made: the pipe is there already. When a tablex of this
/// user answers on it that is [`BindError::InUse`]; when it is another program's (another user's,
/// or one that cannot be told to be this user's tablex) the name is taken, which is said as it is.
fn name_taken(name: &[u16]) -> BindError {
    let ours = match open_pipe(name) {
        Ok(pipe) => Stream::new(pipe, false).is_ok_and(|stream| !stream.peer_is_stranger()),
        // Every instance has a client: somebody is serving on it.
        Err(code) => code == ERROR_PIPE_BUSY,
    };
    if ours {
        BindError::InUse(PathBuf::from(name_text(name)))
    } else {
        BindError::Io(io::Error::other(format!(
            "the name of the channel, {}, is taken by a program that is not this user's tablex",
            name_text(name)
        )))
    }
}

impl Listener {
    /// Starts listening on the pipe named after `path` and returns at once; the accepting runs on
    /// its own thread. The launch's token is written to `app.token` beside `path`.
    ///
    /// A pipe that exists already is another tablex's ([`BindError::InUse`]): it is made with
    /// `FILE_FLAG_FIRST_PIPE_INSTANCE`. Pipes do not outlive their process, so there is no leftover
    /// to replace.
    pub fn bind(path: &Path, handler: Handler) -> Result<Self, BindError> {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("the channel path has no folder"))?;
        std::fs::create_dir_all(parent)?;
        let name = pipe_name(path);
        let acl = PrivateAcl::new()?;
        let first = match create_instance(&name, &acl, true) {
            Ok(pipe) => pipe,
            Err(error)
                if matches!(error.raw_os_error(), Some(code) if code as u32 == ERROR_ACCESS_DENIED || code as u32 == ERROR_PIPE_BUSY) =>
            {
                return Err(name_taken(&name));
            }
            Err(error) => return Err(error.into()),
        };
        let token: Arc<str> = random_hex(32).into();
        let token_path = token_path_for(path);
        write_private_file(&token_path, token.as_bytes(), &acl)?;
        let auth = Arc::new(Auth::new(&token));
        let stop = Arc::new((event(true)?, AtomicBool::new(false)));
        let accepting = {
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("tablex-app-channel".into())
                .spawn(move || accept(first, &name, &acl, &stop, &handler, &auth))
        };
        let accepting = match accepting {
            Ok(thread) => thread,
            Err(error) => {
                let _ = std::fs::remove_file(&token_path);
                return Err(error.into());
            }
        };
        Ok(Self {
            path: path.to_path_buf(),
            stop,
            accepting: Some(accepting),
            token_file: (token_path, token),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Accepts until `stop`: `first` listens, and the next instance is made as soon as a client has
/// connected to it, so the pipe is never without one.
fn accept(
    first: Handle,
    name: &[u16],
    acl: &PrivateAcl,
    stop: &(Handle, AtomicBool),
    handler: &Handler,
    auth: &Arc<Auth>,
) {
    let (stop_event, stopped) = stop;
    let mut listening = Some(first);
    // Waits a moment (or until stopped): `true` when stopped.
    let pause = || {
        let handles = [stop_event.0];
        // SAFETY: one live handle.
        unsafe { WaitForMultipleObjects(1, handles.as_ptr(), 0, 100) == WAIT_OBJECT_0 }
    };
    accept_loop(
        || loop {
            if stopped.load(Ordering::SeqCst) {
                return None;
            }
            let pipe = match listening.take() {
                Some(pipe) => pipe,
                None => match create_instance(name, acl, false) {
                    Ok(pipe) => pipe,
                    Err(_) if pause() => return None,
                    Err(_) => continue,
                },
            };
            match wait_for_client(&pipe, stop_event) {
                Connected::Stop => return None,
                Connected::No => {
                    // The instance is kept and made ready again: while there is none, the name is
                    // free for a program that would answer in the app's place.
                    // SAFETY: a live pipe.
                    unsafe { DisconnectNamedPipe(pipe.0) };
                    listening = Some(pipe);
                    if pause() {
                        return None;
                    }
                }
                Connected::Yes => {
                    // If this fails the next turn tries again; the instance in use holds the name.
                    listening = create_instance(name, acl, false).ok();
                    if let Ok(stream) = Stream::new(pipe, true) {
                        return Some(stream);
                    }
                }
            }
        },
        stopped,
        handler,
        auth,
    );
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.1.store(true, Ordering::SeqCst);
        // SAFETY: a live event.
        unsafe { SetEvent(self.stop.0 .0) };
        if let Some(thread) = self.accepting.take() {
            let _ = thread.join();
        }
        // The token goes too, unless another launch has already written its own.
        let (token_path, token) = &self.token_file;
        if std::fs::read_to_string(token_path).is_ok_and(|text| text == **token) {
            let _ = std::fs::remove_file(token_path);
        }
    }
}

/// The token of the app listening at `socket`, if the token file is a file (not a link).
pub(super) fn read_token(socket: &Path) -> Result<String, ClientError> {
    let path = token_path_for(socket);
    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(ClientError::Failed("the approval token is a link".into()));
    }
    let file = std::fs::File::open(&path).map_err(|error| wire::token_error(&error))?;
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(ClientError::Failed("the approval token is not a file".into()));
    }
    // As on Unix: the file that was opened must be this user's alone (owner and access list).
    if let Some(why) = file_open_to_others(&file) {
        return Err(ClientError::Failed(format!("the approval token {why}")));
    }
    wire::parse_token(file)
}

/// Opens the client end of the pipe `name`, or says (as a Windows error code) why not. The pipe is
/// opened so that the server can find out who the client is but not act as it.
fn open_pipe(name: &[u16]) -> Result<Handle, u32> {
    let mut busy = 0;
    loop {
        // SAFETY: `name` is NUL-terminated.
        let pipe = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if pipe != INVALID_HANDLE_VALUE {
            return Ok(Handle(pipe));
        }
        match unsafe { GetLastError() } {
            // Every instance has a client: the app makes the next one at once, so wait for it.
            ERROR_PIPE_BUSY if busy < 3 => {
                busy += 1;
                // SAFETY: `name` is NUL-terminated.
                unsafe { WaitNamedPipeW(name.as_ptr(), 1000) };
            }
            code => return Err(code),
        }
    }
}

/// The connection to the app: the pipe named after `path`, whose server is a process of this user
/// (a program of another user that made a pipe of that name first cannot be talked to).
pub(super) fn connect(path: &Path) -> Result<Stream, ClientError> {
    let pipe = open_pipe(&pipe_name(path)).map_err(|code| match code {
        ERROR_FILE_NOT_FOUND => ClientError::NotRunning,
        ERROR_PIPE_BUSY => ClientError::Failed("tablex is busy: try again".into()),
        ERROR_ACCESS_DENIED => ClientError::Failed("the tablex pipe belongs to another user".into()),
        code => ClientError::Failed(os_error(code).to_string()),
    })?;
    let stream = Stream::new(pipe, false).map_err(|error| ClientError::Failed(error.to_string()))?;
    if stream.peer_is_stranger() {
        return Err(ClientError::Failed(
            "the program behind the tablex pipe is not run by this user".into(),
        ));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::Authorization::{ConvertStringSidToSidW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, EqualSid, GetAce, SetTokenInformation, ACCESS_ALLOWED_ACE, ACL, DACL_SECURITY_INFORMATION,
        LABEL_SECURITY_INFORMATION, SecurityImpersonation, SYSTEM_MANDATORY_LABEL_ACE, TokenImpersonation,
        TOKEN_ADJUST_DEFAULT, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
    };
    use windows_sys::Win32::System::Threading::SetThreadToken;

    #[test]
    fn the_pipe_is_named_after_the_data_folder() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let name = |path: &Path| name_text(&pipe_name(path));
        let socket = dir.path().join("app.sock");
        let text = name(&socket);
        assert!(text.starts_with(r"\\.\pipe\tablex-") && text.len() == r"\\.\pipe\tablex-".len() + 16, "{text}");
        assert_eq!(text, name(&socket), "the app and the MCP server agree");
        assert_eq!(text, name(&dir.path().join(".").join("APP.SOCK")), "however the path is spelled");
        assert_ne!(text, name(&other.path().join("app.sock")), "another data folder, another pipe");
        assert_ne!(text, name(&dir.path().join("other.sock")));
    }

    /// The security descriptor parts of `handle` (a pipe, or a file with `file`) that `info` names: the
    /// descriptor to free, the owner, the DACL and the SACL.
    fn security_of(handle: HANDLE, file: bool, info: u32) -> (*mut c_void, PSID, *mut ACL, *mut ACL) {
        let (mut owner, mut dacl, mut sacl, mut descriptor) = (null_mut(), null_mut(), null_mut(), null_mut());
        let kind = if file { SE_FILE_OBJECT } else { SE_KERNEL_OBJECT };
        // SAFETY: a live handle and live variables; the caller frees the descriptor.
        let status = unsafe {
            GetSecurityInfo(handle, kind, info, &mut owner, null_mut(), &mut dacl, &mut sacl, &mut descriptor)
        };
        assert_eq!(status, 0);
        (descriptor, owner, dacl.cast(), sacl.cast())
    }

    /// Checks that the SACL `sacl` is one label that denies reading, writing and running to every
    /// level below medium (S-1-16-8192).
    fn assert_medium_label(sacl: *mut ACL) {
        // SAFETY: `sacl` is the ACL of a descriptor that is still alive; its entry is a label.
        unsafe {
            assert!(!sacl.is_null(), "there is a label");
            assert_eq!((*sacl).AceCount, 1);
            let mut entry = null_mut();
            assert_ne!(GetAce(sacl, 0, &mut entry), 0);
            let label = entry.cast::<SYSTEM_MANDATORY_LABEL_ACE>();
            assert_eq!((*label).Header.AceType, 0x11, "a mandatory label");
            assert_eq!((*label).Mask, 0b111, "no write up, no read up, no execute up");
            let sid = std::ptr::addr_of_mut!((*label).SidStart);
            assert_eq!(sid_bytes(sid.cast()), [1, 1, 0, 0, 0, 0, 0, 16, 0x00, 0x20, 0, 0]);
        }
    }

    #[test]
    fn only_this_user_is_in_the_access_list_and_the_owner_of_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let name = pipe_name(&dir.path().join("app.sock"));
        let acl = PrivateAcl::new().unwrap();
        let pipe = create_instance(&name, &acl, true).unwrap();
        let (descriptor, owner, dacl, _) = security_of(pipe.0, false, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION);
        let ours = UserSid::this_process().unwrap();
        // SAFETY: `dacl` is the ACL of the descriptor; its first entry is an allowing one.
        unsafe {
            assert_eq!(sid_bytes(owner), ours.bytes(), "owned by this user whatever the token's default owner");
            assert_eq!((*dacl).AceCount, 1, "this user and nobody else");
            let mut entry = null_mut();
            assert_ne!(GetAce(dacl, 0, &mut entry), 0);
            let sid = std::ptr::addr_of_mut!((*entry.cast::<ACCESS_ALLOWED_ACE>()).SidStart);
            assert_ne!(EqualSid(sid.cast(), ours.sid()), 0);
            LocalFree(descriptor);
        }
        // A second first instance is refused whoever asks.
        assert!(create_instance(&name, &acl, true).is_err());
        // A client sees the owner the way the app checks it.
        let client = open_pipe(&name).unwrap();
        assert!(pipe_owner_is_ours(client.0));
    }

    #[test]
    fn the_pipe_and_the_token_file_are_closed_to_low_integrity_programs() {
        let dir = tempfile::tempdir().unwrap();
        let acl = PrivateAcl::new().unwrap();
        let pipe = create_instance(&pipe_name(&dir.path().join("app.sock")), &acl, true).unwrap();
        let (descriptor, _, _, sacl) = security_of(pipe.0, false, LABEL_SECURITY_INFORMATION);
        assert_medium_label(sacl);
        // SAFETY: allocated by `GetSecurityInfo`.
        unsafe { LocalFree(descriptor) };
        let token = dir.path().join("app.token");
        write_private_file(&token, b"ab", &acl).unwrap();
        let file = std::fs::File::open(&token).unwrap();
        let (descriptor, owner, dacl, sacl) = security_of(
            std::os::windows::io::AsRawHandle::as_raw_handle(&file),
            true,
            LABEL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
        );
        assert_medium_label(sacl);
        // SAFETY: the descriptor is alive until freed below.
        unsafe {
            assert_eq!(sid_bytes(owner), UserSid::this_process().unwrap().bytes());
            assert_eq!((*dacl).AceCount, 1, "this user and nobody else");
            LocalFree(descriptor);
        }
    }

    /// Runs `body` on this thread as a program of this user at the low integrity level (a sandbox).
    fn as_low_integrity<T>(body: impl FnOnce() -> T) -> T {
        let mut token: HANDLE = null_mut();
        let mut low: PSID = null_mut();
        // SAFETY: live variables throughout; the duplicate token is the thread's until it is reverted,
        // and both handles are closed by `Handle`.
        unsafe {
            let own = open_process_token_for(TOKEN_DUPLICATE | TOKEN_QUERY);
            assert_ne!(
                DuplicateTokenEx(own.0, TOKEN_IMPERSONATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT, null(), SecurityImpersonation, TokenImpersonation, &mut token),
                0
            );
            let token = Handle(token);
            assert_ne!(ConvertStringSidToSidW(wide("S-1-16-4096").as_ptr(), &mut low), 0);
            let label = TOKEN_MANDATORY_LABEL { Label: windows_sys::Win32::Security::SID_AND_ATTRIBUTES { Sid: low, Attributes: 0x20 } };
            let size = std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(low);
            assert_ne!(SetTokenInformation(token.0, TokenIntegrityLevel, std::ptr::addr_of!(label).cast(), size), 0);
            assert_ne!(SetThreadToken(null(), token.0), 0);
            let result = body();
            assert_ne!(SetThreadToken(null(), null_mut()), 0);
            LocalFree(low);
            result
        }
    }

    fn open_process_token_for(access: u32) -> Handle {
        let mut token: HANDLE = null_mut();
        // SAFETY: live variables.
        assert_ne!(unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) }, 0);
        Handle(token)
    }

    #[test]
    fn a_program_at_the_low_integrity_level_cannot_open_the_pipe_or_read_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let name = pipe_name(&dir.path().join("app.sock"));
        let acl = PrivateAcl::new().unwrap();
        let _pipe = create_instance(&name, &acl, true).unwrap();
        let token = dir.path().join("app.token");
        write_private_file(&token, b"ab", &acl).unwrap();
        // The same user, at the medium level (this program), can.
        assert!(open_pipe(&name).is_ok());
        assert!(std::fs::File::open(&token).is_ok());
        let (pipe, file) = as_low_integrity(|| (open_pipe(&name).err(), std::fs::File::open(&token).err()));
        assert_eq!(pipe, Some(ERROR_ACCESS_DENIED));
        assert_eq!(file.map(|error| error.kind()), Some(io::ErrorKind::PermissionDenied));
    }

    #[test]
    fn a_process_is_ours_when_it_is_run_by_this_user() {
        assert!(process_is_ours(std::process::id()));
        // SAFETY: the pseudo handle of the current process needs no closing.
        assert!(integrity_of(unsafe { GetCurrentProcess() }).unwrap() >= MEDIUM_INTEGRITY);
        // The System process (4) is the system's, or cannot be looked at.
        assert!(!process_is_ours(4));
    }
}
