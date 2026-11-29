//! The one place that talks to the OS dynamic loader. Unix uses
//! `dlopen`/`dlsym`/`dlclose`, Windows `LoadLibraryExW`/`GetProcAddress`/
//! `FreeLibrary`; any other OS is a typed `Unsupported`.

use std::ffi::c_void;
use std::path::Path;
use std::ptr::NonNull;
use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum NativeLibraryError {
    #[error("{0}")]
    Open(String),
    #[error("loading driver libraries is not implemented on {0} yet")]
    #[cfg_attr(any(unix, windows), allow(dead_code))]
    Unsupported(&'static str),
}

/// An open driver library; closed when dropped. Symbols resolved from it are
/// only valid until then.
pub(crate) struct NativeLibrary {
    #[cfg(any(unix, windows))]
    raw: NonNull<c_void>,
}

#[cfg(unix)]
impl NativeLibrary {
    pub(crate) fn open(path: &Path) -> Result<Self, NativeLibraryError> {
        use std::ffi::{CStr, CString};

        let c_path = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|error| NativeLibraryError::Open(error.to_string()))?;
        // SAFETY: c_path is a valid NUL-terminated path for this call.
        let raw = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        NonNull::new(raw).map(|raw| Self { raw }).ok_or_else(|| {
            // SAFETY: dlerror returns a thread-local string or null.
            let error = unsafe { libc::dlerror() };
            NativeLibraryError::Open(if error.is_null() {
                "unknown dlopen failure".into()
            } else {
                // SAFETY: error points to a NUL-terminated thread-local string.
                unsafe { CStr::from_ptr(error) }
                    .to_string_lossy()
                    .into_owned()
            })
        })
    }

    pub(crate) fn symbol(&self, name: &std::ffi::CStr) -> Option<NonNull<c_void>> {
        // SAFETY: name is NUL-terminated; self.raw is a live dlopen handle.
        NonNull::new(unsafe { libc::dlsym(self.raw.as_ptr(), name.as_ptr()) })
    }
}

#[cfg(unix)]
impl Drop for NativeLibrary {
    fn drop(&mut self) {
        // SAFETY: self.raw came from dlopen and is closed exactly once, here.
        unsafe { libc::dlclose(self.raw.as_ptr()) };
    }
}

#[cfg(windows)]
impl NativeLibrary {
    pub(crate) fn open(path: &Path) -> Result<Self, NativeLibraryError> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::LibraryLoader::{
            LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        };

        // The search flags need an absolute path; they limit the DLLs the
        // driver depends on to its own directory and the system ones, never
        // the current directory or PATH.
        let absolute = std::path::absolute(path)
            .map_err(|error| NativeLibraryError::Open(error.to_string()))?;
        let mut wide: Vec<u16> = absolute.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(NativeLibraryError::Open(
                "the path contains a NUL character".into(),
            ));
        }
        wide.push(0);
        // SAFETY: wide is a NUL-terminated UTF-16 path that outlives the call;
        // no file handle is passed (the parameter is reserved).
        let raw = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        };
        NonNull::new(raw)
            .map(|raw| Self { raw })
            .ok_or_else(|| NativeLibraryError::Open(std::io::Error::last_os_error().to_string()))
    }

    pub(crate) fn symbol(&self, name: &std::ffi::CStr) -> Option<NonNull<c_void>> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

        // SAFETY: name is NUL-terminated; self.raw is a live module handle.
        let address = unsafe { GetProcAddress(self.raw.as_ptr(), name.as_ptr().cast()) }?;
        NonNull::new(address as *mut c_void)
    }
}

#[cfg(windows)]
impl Drop for NativeLibrary {
    fn drop(&mut self) {
        // A thread that still runs from the image (a driver whose runtime threads outlive its
        // `dbengine_shutdown`: every current driver joins them, a released one may not) would run
        // unmapped code the next time it wakes, or garbage when another image is mapped at the same
        // address: an access violation, or a privileged instruction, in a later, unrelated call. The
        // image then stays mapped for the rest of the process; loading the same file again reuses it.
        //
        // The limit: this sees the threads whose Win32 start address is inside the image, which is
        // what Rust's `std::thread` makes. A thread a driver starts through the C runtime
        // (`_beginthreadex`: DuckDB's) starts in `ucrtbase`, and a thread-pool worker in `ntdll`; they
        // are not seen, and cannot be told from the process's own. (The C runtime holds a reference to
        // the module for the life of the former, so such an image stays mapped by itself, as DuckDB's
        // did while it kept a thread; the latter are not expected to run code of the image after the
        // driver has shut down.)
        if windows_threads::run_in_image(self.raw.as_ptr()) {
            return;
        }
        // SAFETY: self.raw came from LoadLibraryExW and is freed exactly once, here.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.raw.as_ptr()) };
    }
}

#[cfg(windows)]
mod windows_threads {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenThread,
        THREAD_QUERY_INFORMATION,
    };

    /// `ThreadQuerySetWin32StartAddress`: the address a thread was started at.
    const THREAD_WIN32_START_ADDRESS: u32 = 9;

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationThread(
            thread: *mut c_void,
            class: u32,
            out: *mut usize,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }

    /// Whether a thread of this process, the caller included (a thread of the image that is freeing
    /// it is exactly the crash), was started at an address inside the image loaded at `module`;
    /// see the limit in [`NativeLibrary`]'s drop. Anything that cannot be read counts as running: the image is
    /// then kept mapped, which only costs memory.
    pub(super) fn run_in_image(module: *mut c_void) -> bool {
        // SAFETY: plain Win32 queries on this process; every handle opened here is closed.
        unsafe {
            let mut info: MODULEINFO = std::mem::zeroed();
            if K32GetModuleInformation(
                GetCurrentProcess(),
                module,
                &mut info,
                std::mem::size_of::<MODULEINFO>() as u32,
            ) == 0
            {
                return true;
            }
            let start = module as usize;
            let end = start + info.SizeOfImage as usize;
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return true;
            }
            let process = GetCurrentProcessId();
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            let mut running = false;
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more && !running {
                if entry.th32OwnerProcessID == process {
                    let thread = OpenThread(THREAD_QUERY_INFORMATION, 0, entry.th32ThreadID);
                    if thread.is_null() {
                        // Ended meanwhile, or not ours to look at.
                        running = std::io::Error::last_os_error().raw_os_error() != Some(87);
                    } else {
                        let mut address = 0usize;
                        let status = NtQueryInformationThread(
                            thread,
                            THREAD_WIN32_START_ADDRESS,
                            &mut address,
                            std::mem::size_of::<usize>() as u32,
                            std::ptr::null_mut(),
                        );
                        running = status < 0 || (start..end).contains(&address);
                        CloseHandle(thread);
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            running
        }
    }
}

#[cfg(not(any(unix, windows)))]
impl NativeLibrary {
    pub(crate) fn open(_path: &Path) -> Result<Self, NativeLibraryError> {
        Err(NativeLibraryError::Unsupported(std::env::consts::OS))
    }

    pub(crate) fn symbol(&self, _name: &std::ffi::CStr) -> Option<NonNull<c_void>> {
        None
    }
}
