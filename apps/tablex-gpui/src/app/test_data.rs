//! Test-only: keeps every `AppRoot` a test builds off the user's tablex data.
//!
//! Real mode (no UI scenario) reads the connection store, saved SQL, the assistant's conversations
//! and the other files under the app data dir, and a scenario app whose test turns the fixture
//! service off (`scenario_ui.service = None`) reaches the connection store too. The stores open
//! once per process, so `TABLEX_DATA_DIR` must name a temporary dir before the first of those
//! reads: every `AppRoot` construction calls `isolate`, and a real-mode one also has to be asked
//! for with `opt_in_real_mode` (`AppRoot::new_isolated`), or `assert_real_mode_isolated` fails it.

use engine_storage::paths::{data_dir_override, DATA_DIR_ENV};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::OnceLock;

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
/// The dir this process made for its data dir and its temp dir (the one that goes at exit).
#[cfg(unix)]
static OWN_ROOT: OnceLock<PathBuf> = OnceLock::new();

thread_local! {
    static REAL_MODE_ASKED_FOR: Cell<bool> = const { Cell::new(false) };
    static TASKS_DB: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Points `TABLEX_DATA_DIR` at a per-process temporary dir (first call only). A value already under
/// the temporary dir is kept: a test that starts this binary as a child names the child's dir so.
pub(super) fn isolate() {
    DATA_DIR.get_or_init(|| {
        if let Some(dir) = data_dir_override().filter(|dir| dir.starts_with(std::env::temp_dir())) {
            return dir;
        }
        let base = std::env::temp_dir();
        // The process gets a temp dir of its own, and its data dir lives in it: the many tests that make a
        // `tablex-*` dir in the temp dir and never remove it leave nothing behind once it goes. (Short: the
        // socket path of a test has to fit in 103 bytes.)
        #[cfg(unix)]
        let base = {
            let own = base.join(format!("txg-{}", &uuid::Uuid::new_v4().to_string()[..8]));
            std::fs::create_dir_all(&own).expect("create the temporary dir of the test");
            std::env::set_var("TMPDIR", &own);
            let _ = OWN_ROOT.set(own.clone());
            own
        };
        let dir = base.join(format!("tablex-gpui-test-data-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create the temporary data dir");
        std::env::set_var(DATA_DIR_ENV, &dir);
        remove_at_exit();
        dir
    });
}

/// Removes the dir this process made when the process exits (a passing or a failing test alike; a
/// killed process still leaves it). The temporary dirs of a test run used to pile up in the temp
/// dir, one per test process.
#[cfg(unix)]
fn remove_at_exit() {
    extern "C" fn remove() {
        if let Some(dir) = OWN_ROOT.get() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    // SAFETY: `remove` is a plain `extern "C" fn()`; `atexit` only stores it.
    unsafe { libc::atexit(remove) };
}

#[cfg(not(unix))]
fn remove_at_exit() {}

/// Every test of this binary runs on the temporary data dir, set before `main` while no thread
/// exists yet. Building an `AppRoot` isolated too late for the plain `#[test]`s that write through
/// `engine_storage` directly: one of them running first opened the user's own `tablex.db`, and as
/// the stores open once per process, the tests after it wrote there as well.
#[ctor::ctor(unsafe)]
fn isolate_before_any_test() {
    isolate();
}

/// A path for a file of one app's own, in the temporary data dir.
pub(super) fn private_file(name: &str) -> PathBuf {
    isolate();
    let dir = DATA_DIR.get().expect("set by isolate").join("private").join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&dir).expect("create the private dir");
    dir.join(name)
}

/// A new app database for the tasks of the `AppRoot` being built on this thread. Under `cargo test` every test
/// shares one `TABLEX_DATA_DIR`, so tasks kept there would be seen (and listed, replaced, run) by every other test.
pub(super) fn new_tasks_db() -> PathBuf {
    let db = private_file(engine_storage::app_db::FILE_NAME);
    TASKS_DB.replace(Some(db.clone()));
    db
}

/// The tasks database of the `AppRoot` this test built last (a test thread builds one).
pub(super) fn tasks_db() -> PathBuf {
    TASKS_DB.with_borrow(Clone::clone).expect("the test built an AppRoot first")
}

/// The next real-mode `AppRoot` built on this thread is deliberate (see `assert_real_mode_isolated`).
pub(super) fn opt_in_real_mode() {
    isolate();
    REAL_MODE_ASKED_FOR.set(true);
}

/// Panics unless the real-mode `AppRoot` being built was asked for with `opt_in_real_mode` and
/// `TABLEX_DATA_DIR` still names the temporary dir.
pub(super) fn assert_real_mode_isolated() {
    let asked_for = REAL_MODE_ASKED_FOR.replace(false);
    assert!(
        asked_for && DATA_DIR.get().is_some() && data_dir_override().as_ref() == DATA_DIR.get(),
        "a test built a real-mode AppRoot on the user's tablex data: use \
         AppRoot::new_for_test (fixture scenario) or AppRoot::new_isolated"
    );
}

#[cfg(test)]
mod tests {
    /// A plain test that never builds an `AppRoot` already writes to the temporary dir.
    #[test]
    fn a_plain_test_opens_the_temporary_app_database() {
        let dir = super::DATA_DIR.get().expect("set before main");
        assert_eq!(engine_storage::paths::data_dir_override().as_ref(), Some(dir));
        assert!(engine_storage::app_db::default_path().starts_with(dir), "{:?}", engine_storage::app_db::default_path());
    }
}
