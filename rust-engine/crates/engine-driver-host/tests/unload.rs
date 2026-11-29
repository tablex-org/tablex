//! Run with `TABLEX_TEST_DRIVER_UNLOAD=1 cargo test -p engine-driver-host --test unload -- --ignored`.
//!
//! Unloading a driver library must leave the process able to keep working. A driver's runtime
//! workers used to outlive its `dbengine_shutdown`; unmapping the image under them crashed a later,
//! unrelated call (an access violation or a privileged instruction on Windows, when the next copy of
//! the library was mapped at the same address). Drivers now stop and join their runtime in
//! `dbengine_shutdown`, so on Windows their image really goes away; the host also keeps an image
//! mapped while a thread of it is left (see `dynlib.rs`).
//!
//! The limit of what is checked on Windows: `threads_started_in` sees the threads whose start address
//! is inside the image (Rust's `std::thread`); a thread started through the C runtime (DuckDB's) starts
//! in `ucrtbase`, a thread-pool worker in `ntdll`, and neither is seen that way. For those the test
//! looks for threads the process did not have before the load (other than the system's own thread-pool workers) after the unload, and that the
//! OS no longer maps the image (the C runtime keeps a module loaded while a thread it started runs).

mod common;

use engine_driver_host::DriverLoader;
use std::path::{Path, PathBuf};

/// Builds the driver in release mode (once per process) and returns a staged copy of its library.
/// The builds of all the drivers share the one cargo target directory of the workspace, so the
/// dependencies they have in common (arrow, tokio, rustls) are compiled once, and
/// `build_release_dylib` takes its per-library lock, so a build never replaces a file another one reads.
fn build(package: &str, features: &str) -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(package)
        .join("Cargo.toml");
    let features: Vec<&str> = features.split(',').filter(|feature| !feature.is_empty()).collect();
    engine_driver_conformance::build_release_dylib(&manifest, &package.replace('-', "_"), &features)
        .unwrap_or_else(|error| panic!("{package}: {error}"))
}

/// The image of a library the OS has mapped: where it starts and how long it is.
#[cfg(windows)]
fn image_of(path: &Path) -> Option<(usize, usize)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: wide is NUL-terminated; the module information is read into a zeroed struct.
    unsafe {
        let module = GetModuleHandleW(wide.as_ptr());
        if module.is_null() {
            return None;
        }
        let mut info: MODULEINFO = std::mem::zeroed();
        K32GetModuleInformation(
            GetCurrentProcess(),
            module,
            &mut info,
            std::mem::size_of::<MODULEINFO>() as u32,
        );
        Some((module as usize, info.SizeOfImage as usize))
    }
}

/// The threads of this process with the address each was started at.
#[cfg(windows)]
fn process_threads() -> Vec<(u32, usize)> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcessId, OpenThread};

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationThread(
            thread: *mut std::ffi::c_void,
            class: u32,
            out: *mut usize,
            length: u32,
            returned: *mut u32,
        ) -> i32;
    }

    let mut found = Vec::new();
    // SAFETY: plain Win32 queries on this process; every handle opened here is closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let process = GetCurrentProcessId();
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == process {
                // THREAD_QUERY_INFORMATION
                let thread = OpenThread(0x0040, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    let mut start = 0usize;
                    // ThreadQuerySetWin32StartAddress
                    NtQueryInformationThread(thread, 9, &mut start, std::mem::size_of::<usize>() as u32, std::ptr::null_mut());
                    found.push((entry.th32ThreadID, start));
                    CloseHandle(thread);
                }
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    found
}

/// The threads of this process that were started inside `[base, base + size)`.
#[cfg(windows)]
fn threads_started_in(base: usize, size: usize) -> Vec<u32> {
    process_threads()
        .into_iter()
        .filter(|(_, start)| (base..base + size).contains(start))
        .map(|(id, _)| id)
        .collect()
}

/// The threads that were not there in `before` (ids from [`process_threads`]) and that the system
/// did not start: a thread-pool worker (`ntdll`) or Winsock's helper thread (`mswsock`, made on the
/// process's first network use and kept) comes and goes with the process's own network and file use
/// and is not a driver's. What is left was started by a driver, through Rust or the C runtime.
#[cfg(windows)]
fn new_threads_not_from_the_system(before: &[(u32, usize)]) -> Vec<(u32, usize)> {
    process_threads()
        .into_iter()
        .filter(|(id, _)| !before.iter().any(|(old, _)| old == id))
        .filter(|(_, start)| {
            let module = module_of(*start).to_ascii_lowercase();
            !["\\ntdll.dll", "\\mswsock.dll"].iter().any(|system| module.ends_with(system))
        })
        .collect()
}

/// The module a thread start address is in, for a failure message.
#[cfg(windows)]
fn module_of(address: usize) -> String {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleExW};
    let mut module = std::ptr::null_mut();
    let mut name = [0u16; 260];
    // SAFETY: FROM_ADDRESS | UNCHANGED_REFCOUNT looks the address up and takes no reference.
    unsafe {
        if GetModuleHandleExW(0x6, address as _, &mut module) == 0 {
            return "no module".into();
        }
        let length = GetModuleFileNameW(module, name.as_mut_ptr(), 260) as usize;
        String::from_utf16_lossy(&name[..length])
    }
}

#[cfg(windows)]
fn wide_name(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// Other work the process does after a driver went away: threads that start and end, allocations,
/// and time for a thread that was left behind to wake.
fn keep_working() {
    for _ in 0..4 {
        let workers: Vec<_> = (0..16)
            .map(|index| {
                std::thread::spawn(move || {
                    thread_local!(static SLOT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) });
                    SLOT.with(|slot| slot.borrow_mut().resize(1024 * (index + 1), 7));
                    std::thread::sleep(std::time::Duration::from_millis(10));
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("worker");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Loads a copy of the driver at `copy`, uses it, shuts it down and drops it.
fn load_use_and_drop(source: &Path, copy: &Path, uri: &str, sql: Option<&str>) {
    let _ = std::fs::remove_file(copy);
    std::fs::copy(source, copy).expect("copy the driver");
    #[cfg(windows)]
    let threads_before = process_threads();
    let handle = DriverLoader.load(copy).expect("load");
    let request = format!(r#"{{"uri":"{uri}","name":"unload"}}"#);
    match handle.connect(&request) {
        Ok(mut session) => {
            if let Some(sql) = sql {
                let query = format!(
                    r#"{{"kind":"sql","operation_id":1,"database":null,"object":null,"offset":0,"limit":10,"payload":{{"sql":"{sql}"}}}}"#
                );
                let page = session.open_query(&query).expect("query");
                session.release_page(page.page_id).expect("release page");
            }
            session.disconnect().expect("disconnect");
        }
        Err(_) => assert!(sql.is_none(), "connect to a local file must work"),
    }
    handle.shutdown().expect("shutdown");
    // A call after the shutdown is an error, not a call into a driver that stopped.
    assert!(handle.connect(&request).is_err(), "a call after the shutdown fails");
    #[cfg(windows)]
    let image = image_of(copy);
    drop(handle);
    // The image goes away (the library is deletable): the driver left no thread of its own running, and
    // so no thread is left in an image that is gone.
    #[cfg(windows)]
    assert!(
        image_of(copy).is_none(),
        "the image of {} is still mapped after the last owner dropped it",
        copy.display()
    );
    // The threads the driver started are gone, whoever started them (Rust or the C runtime; a
    // thread-pool worker of the system is not one of them, see the function). They are given a moment
    // to end.
    #[cfg(windows)]
    {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut left = new_threads_not_from_the_system(&threads_before);
        while !left.is_empty() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(50));
            left = new_threads_not_from_the_system(&threads_before);
        }
        let described: Vec<String> = left.iter().map(|(id, start)| format!("{id}: {start:#x} in {}", module_of(*start))).collect();
        assert!(
            left.is_empty(),
            "threads {described:?} left after the unload of {}",
            copy.display()
        );
    }
    #[cfg(windows)]
    if let Some((base, size)) = image.filter(|_| image_of(copy).is_none()) {
        let left = threads_started_in(base, size);
        assert!(left.is_empty(), "threads {left:?} run in the unmapped image of {}", copy.display());
    }
}

/// Loads, uses and drops copies of a driver one after the other (each copy of a library is a new
/// image, mapped at the address the last one had), with other work in between.
fn unload_then_keep_working(package: &str, features: &str, uri: &str, sql: Option<&str>) {
    let source = build(package, features);
    let directory = common::helper_target_dir("unload-copies");
    std::fs::create_dir_all(&directory).expect("copies directory");
    for cycle in 0..3 {
        let copy = directory.join(format!("{package}-{cycle}{}", std::env::consts::DLL_SUFFIX));
        load_use_and_drop(&source, &copy, uri, sql);
        keep_working();
    }
}

/// Every driver, one after the other in this one test: the thread count of the process is read around
/// each cycle, so no other test thread may exist in this binary (libtest would run separate tests on
/// threads of their own, and those come and go). Every failure is reported, not only the first.
///
/// Heavy (it builds every driver in release mode), so it is `#[ignore]`d and a plain
/// `cargo test --workspace` does not run it. CI runs it as its own step:
/// `TABLEX_TEST_DRIVER_UNLOAD=1 cargo test -p engine-driver-host --test unload -- --ignored`.
#[test]
#[ignore = "builds every driver in release mode; needs TABLEX_TEST_DRIVER_UNLOAD=1 and --ignored"]
fn drivers_unload_and_the_process_keeps_working() {
    assert!(
        std::env::var_os("TABLEX_TEST_DRIVER_UNLOAD").is_some(),
        "set TABLEX_TEST_DRIVER_UNLOAD=1 to run this test"
    );
    // (package, features, uri, a query to run). Nothing listens on port 1: the connect of a network
    // driver fails, but the driver has started its runtime by then.
    let drivers: [(&str, &str, &str, Option<&str>); 9] = [
        ("dbengine-duckdb", "", "duckdb://:memory:", Some("SELECT 1 AS a")),
        ("dbengine-sqlite", "", "sqlite://:memory:", Some("SELECT 1 AS a")),
        ("dbengine-mysql", "abi-v2", "mysql://u:p@127.0.0.1:1/db", None),
        ("dbengine-mariadb", "abi-v2", "mariadb://u:p@127.0.0.1:1/db", None),
        ("dbengine-mssql", "", "sqlserver://u:p@127.0.0.1:1/db", None),
        ("dbengine-postgres", "abi-v2", "postgresql://u:p@127.0.0.1:1/db", None),
        ("dbengine-redis", "abi-v2", "redis://127.0.0.1:1", None),
        ("dbengine-clickhouse", "", "clickhouse://u:p@127.0.0.1:1/db", None),
        // Its connect fails (or is refused) within the timeouts in the URI.
        (
            "dbengine-mongo",
            "abi-v2",
            "mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=500&connectTimeoutMS=500",
            None,
        ),
    ];
    let mut failures = Vec::new();
    for (package, features, uri, sql) in drivers {
        let started = std::time::Instant::now();
        let outcome = std::panic::catch_unwind(|| unload_then_keep_working(package, features, uri, sql));
        eprintln!("{package}: {:?} (build included)", started.elapsed());
        if let Err(panic) = outcome {
            let reason = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("panicked");
            failures.push(format!("{package}: {reason}"));
        }
    }
    assert!(failures.is_empty(), "{} driver(s) failed:\n{}", failures.len(), failures.join("\n"));
}
