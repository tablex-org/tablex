//! Building a driver dylib for a live test.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

type Built = Result<PathBuf, String>;

/// One library's build in this process: the first ask runs it, the others wait for its result.
type Cell = Arc<OnceLock<Built>>;

/// Builds `crate_manifest` in release mode with `features` (for example
/// `["abi-v2"]`) and returns the path of a staged copy of the library:
/// `lib<lib_name>.dylib`, `.so` or `<lib_name>.dll`. Symbols are kept
/// (`CARGO_PROFILE_RELEASE_STRIP=none`) so a failing run has useful backtraces.
///
/// Call it with `Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")` from a
/// driver crate's test.
///
/// Every `cargo build` replaces the file it produces (even when nothing changed), so a test
/// loading it could find it missing or half written while another build replaced it. So the
/// library is copied to a path of its own, by an atomic rename, and that copy is returned. The
/// build and the copy of one library are done under a lock file, so they are safe across
/// processes (`cargo nextest` runs a process per test); inside a process the build runs once per
/// feature set. Different libraries have different locks and build side by side (cargo itself
/// still takes turns on the build directory); the feature sets of one library take turns, as
/// they share the one file cargo writes.
pub fn build_release_dylib(
    crate_manifest: &Path,
    lib_name: &str,
    features: &[&str],
) -> Result<PathBuf, String> {
    static BUILT: OnceLock<Mutex<HashMap<String, Cell>>> = OnceLock::new();
    let key = format!("{}|{lib_name}|{}", crate_manifest.display(), features.join(","));
    build_once(BUILT.get_or_init(Default::default), key.clone(), || {
        build_uncached(&key, crate_manifest, lib_name, features)
    })
}

/// Runs `build` the first time `key` is asked for, and answers every later (or concurrent)
/// ask with the first one's result. Only the lookup is under the map's lock, so builds of
/// different keys run at the same time.
fn build_once(built: &Mutex<HashMap<String, Cell>>, key: String, build: impl FnOnce() -> Built) -> Built {
    let cell = Arc::clone(built.lock().unwrap_or_else(PoisonError::into_inner).entry(key).or_default());
    cell.get_or_init(build).clone()
}

fn build_uncached(key: &str, crate_manifest: &Path, lib_name: &str, features: &[&str]) -> Built {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let metadata = Command::new(&cargo)
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(crate_manifest)
        .output()
        .map_err(|error| format!("cargo metadata: {error}"))?;
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout)
        .map_err(|error| format!("cargo metadata output: {error}"))?;
    let target = Path::new(
        metadata["target_directory"]
            .as_str()
            .ok_or("cargo metadata has no target_directory")?,
    );
    // The same names in every process for the same library. Cargo writes one file,
    // `target/release/<lib>`, whatever the features, so the lock is the library's alone: two
    // feature sets build and stage one after the other, never one over the other's half-written
    // build. The staged copy is per feature set, so one never replaces the other's.
    let hash = |text: &str| {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    };
    let lock_name = format!("{lib_name}-{}", hash(&format!("{}|{lib_name}", crate_manifest.display())));
    let stem = format!("{lib_name}-{}", hash(key));
    let staging = target.join("conformance-staged");
    let _lock = lock_exclusive(&staging.join(format!("{lock_name}.lock")))
        .map_err(|error| format!("lock the build of {lib_name}: {error}"))?;

    let mut build = Command::new(&cargo);
    build
        .args(["build", "--release", "--manifest-path"])
        .arg(crate_manifest)
        .env("CARGO_PROFILE_RELEASE_STRIP", "none");
    if !features.is_empty() {
        build.arg("--features").arg(features.join(","));
    }
    let output = build
        .output()
        .map_err(|error| format!("cargo build: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "driver build failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let dll = format!("{DLL_PREFIX}{lib_name}{DLL_SUFFIX}");
    let path = target.join("release").join(&dll);
    if !path.exists() {
        return Err(format!("{} was not produced", path.display()));
    }
    let staged = staging.join(&stem).join(dll);
    stage(&path, &staged).map_err(|error| format!("stage {}: {error}", path.display()))?;
    Ok(staged)
}

/// Takes the exclusive lock on the file `path` (made when missing), waiting for whoever holds
/// it, in this process or another. It is let go when the returned file is dropped, or the
/// process ends.
fn lock_exclusive(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = File::options().create(true).truncate(false).write(true).open(path)?;
    file.lock()?;
    Ok(file)
}

/// Copies `built` to `staged` so that the path is never seen half written: a copy beside it
/// under a name of its own, then a rename over it. A library another process has loaded stays
/// as it was for that process.
fn stage(built: &Path, staged: &Path) -> io::Result<()> {
    let dir = staged.parent().ok_or_else(|| io::Error::other("no folder"))?;
    fs::create_dir_all(dir)?;
    let copy = staged.with_extension(format!("{}.tmp", std::process::id()));
    fs::copy(built, &copy)?;
    match fs::rename(&copy, staged) {
        Ok(()) => Ok(()),
        Err(error) => {
            // Windows cannot replace a library that is loaded. The staged copy then is the one
            // to use, when it is this very build.
            let same = fs::read(&copy).ok().zip(fs::read(staged).ok()).is_some_and(|(new, old)| new == old);
            let _ = fs::remove_file(&copy);
            if same { Ok(()) } else { Err(error) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn concurrent_asks_for_one_library_build_it_once() {
        let built = Mutex::new(HashMap::new());
        let builds = AtomicUsize::new(0);
        let paths: Vec<Built> = std::thread::scope(|scope| {
            let asks: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        build_once(&built, "driver".into(), || {
                            builds.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(20));
                            Ok(PathBuf::from("libdriver"))
                        })
                    })
                })
                .collect();
            asks.into_iter().map(|ask| ask.join().unwrap()).collect()
        });
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert!(paths.iter().all(|path| path.as_deref() == Ok(Path::new("libdriver"))));
        // Another library is its own build.
        build_once(&built, "other".into(), || {
            builds.fetch_add(1, Ordering::SeqCst);
            Ok(PathBuf::from("libother"))
        })
        .unwrap();
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn builds_of_different_libraries_run_at_the_same_time() {
        let built = Mutex::new(HashMap::new());
        let (a_in, a_seen) = mpsc::channel::<()>();
        let (b_in, b_seen) = mpsc::channel::<()>();
        // Each build says it has begun and then waits for the other to have begun: a lock
        // around both would leave each waiting for the other until the timeout.
        let built = &built;
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(move || {
                build_once(built, "a".into(), || {
                    a_in.send(()).unwrap();
                    b_seen.recv_timeout(Duration::from_secs(10)).map_err(|_| "b never began".to_owned())?;
                    Ok(PathBuf::from("liba"))
                })
            });
            let b = scope.spawn(move || {
                build_once(built, "b".into(), || {
                    b_in.send(()).unwrap();
                    a_seen.recv_timeout(Duration::from_secs(10)).map_err(|_| "a never began".to_owned())?;
                    Ok(PathBuf::from("libb"))
                })
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_eq!(a.as_deref(), Ok(Path::new("liba")));
        assert_eq!(b.as_deref(), Ok(Path::new("libb")));
    }

    /// The child of [`two_processes_never_hold_one_lock_at_once`]: takes the lock named by the
    /// environment, logs that it began and ended around a pause, and lets go. A normal run of
    /// the suite has no such variable and this does nothing.
    #[test]
    fn lock_child() {
        let Ok(spec) = std::env::var("TABLEX_LOCK_CHILD") else { return };
        let (lock, log) = spec.split_once('|').unwrap();
        let _held = lock_exclusive(Path::new(lock)).unwrap();
        let mut log = File::options().append(true).open(log).unwrap();
        io::Write::write_all(&mut log, format!("start {}\n", std::process::id()).as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        io::Write::write_all(&mut log, format!("end {}\n", std::process::id()).as_bytes()).unwrap();
    }

    #[test]
    fn two_processes_never_hold_one_lock_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let (lock, log) = (dir.path().join("sub/x.lock"), dir.path().join("log"));
        File::create(&log).unwrap();
        let spec = format!("{}|{}", lock.display(), log.display());
        let me = std::env::current_exe().unwrap();
        let spawn = || {
            Command::new(&me)
                .args(["--exact", "build::tests::lock_child", "--nocapture", "--test-threads=1"])
                .env("TABLEX_LOCK_CHILD", &spec)
                .output()
                .unwrap()
        };
        let outputs = std::thread::scope(|scope| {
            let children: Vec<_> = (0..3).map(|_| scope.spawn(spawn)).collect();
            children.into_iter().map(|child| child.join().unwrap()).collect::<Vec<_>>()
        });
        for output in &outputs {
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        }
        // start, end, start, end, start, end: no other process began while one held the lock.
        let log = fs::read_to_string(&log).unwrap();
        let lines: Vec<Vec<&str>> = log.lines().map(|line| line.split(' ').collect()).collect();
        assert_eq!(lines.len(), 6, "{log}");
        for pair in lines.chunks(2) {
            assert_eq!((pair[0][0], pair[1][0]), ("start", "end"), "{log}");
            assert_eq!(pair[0][1], pair[1][1], "one process between a start and its end: {log}");
        }
        // A lock of another library is another file: held, it does not stop this one.
        let _held = lock_exclusive(&dir.path().join("other.lock")).unwrap();
        drop(lock_exclusive(&lock).unwrap());
    }

    #[test]
    fn staging_replaces_the_copy_whole_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let built = dir.path().join("release/libx.so");
        fs::create_dir_all(built.parent().unwrap()).unwrap();
        let staged = dir.path().join("staged/key/libx.so");
        fs::write(&built, b"one").unwrap();
        stage(&built, &staged).unwrap();
        // Somebody has the first copy open while the next build is staged.
        let mut open = File::open(&staged).unwrap();
        fs::write(&built, b"second build").unwrap();
        stage(&built, &staged).unwrap();
        assert_eq!(fs::read(&staged).unwrap(), b"second build");
        let mut seen = String::new();
        io::Read::read_to_string(&mut open, &mut seen).unwrap();
        assert_eq!(seen, "one", "what was open is what it was");
        let names: Vec<_> = fs::read_dir(staged.parent().unwrap()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["libx.so"], "{names:?}");
    }
}
