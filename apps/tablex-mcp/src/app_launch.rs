//! Opens the tablex app when something has to be shown or asked there and it is not running.
//!
//! A question for the user goes to the app when the MCP client cannot ask (or the user allows
//! approvals only there), and `open_table` / `execute_and_show` act on the app's window. A
//! background or headless session has nobody to open the app, so on [`ClientError::NotRunning`]
//! (and only then: an app that answers wrongly is never restarted) [`AppOpener::reach`] starts it,
//! waits until its channel answers, and the caller goes on as if it had been running.
//!
//! **Which app.** The launcher starts the app *installed for this user*, which uses the platform
//! data dir. It is used only when `TABLEX_DATA_DIR` is not set (see [`SystemLauncher`]): on macOS
//! `open` hands the app a clean environment, so a moved data dir would be silently lost and the
//! app would listen on a socket this process is not looking at; elsewhere a test or a custom data
//! dir must not start the real app. Never a second instance: the app holds `tablex.lock` in its data
//! dir (`single_instance.rs`), a second start exits at once, and one call at a time launches.

use std::fmt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use engine_connect::app_channel::{AppClient, ClientError};

/// How long to wait for the app's channel after starting it (a cold start of the app).
pub const WAIT: Duration = Duration::from_secs(20);
/// How often the channel and the cancel token are looked at while waiting.
const TICK: Duration = Duration::from_millis(250);

/// The bundle id the macOS bundle script gives the app (`scripts/bundle-macos.sh`).
#[cfg(target_os = "macos")]
const BUNDLE_ID: &str = "org.tablex.TableX";

/// Starts the app. Returns when it was *started* (not when it is ready); `Err` says why not.
pub trait AppLauncher: Send + Sync {
    fn launch(&self) -> Result<(), String>;
}

/// A closure is a launcher (tests).
impl<F: Fn() -> Result<(), String> + Send + Sync> AppLauncher for F {
    fn launch(&self) -> Result<(), String> {
        self()
    }
}

/// The installed app of this user, started without a shell: macOS `open -b org.tablex.TableX`
/// (no `-g`: the app brings its own window forward at launch and the question must be seen),
/// Windows and Linux the `tablex` program next to `tablex-mcp` (the installer, the portable zip
/// and the Linux tarball put them in one folder), on Linux else `tablex` on `PATH` (the package
/// links `/usr/bin/tablex`).
pub struct SystemLauncher;

impl AppLauncher for SystemLauncher {
    fn launch(&self) -> Result<(), String> {
        if cfg!(feature = "test-credentials") {
            return Err("a test build never opens the app".to_owned());
        }
        if engine_storage::paths::data_dir_override().is_some() {
            return Err(format!(
                "{} is set, so this is not the app's usual data folder",
                engine_storage::paths::DATA_DIR_ENV
            ));
        }
        if engine_connect::platform::app_data_dir().is_none() {
            return Err("this platform has no data folder for the app".to_owned());
        }
        launch_app()
    }
}

#[cfg(target_os = "macos")]
fn launch_app() -> Result<(), String> {
    let output = Command::new("/usr/bin/open")
        .args(["-b", BUNDLE_ID])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("open: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&output.stderr);
    let why = why.trim();
    Err(if why.is_empty() {
        format!("open {BUNDLE_ID}: {}", output.status)
    } else {
        format!("open {BUNDLE_ID}: {why}")
    })
}

/// The first file `name` in an **absolute** folder of the `PATH` value `path`: an empty or relative
/// entry means the working directory of whoever started this process, which must not pick the
/// program that is started.
#[cfg(not(target_os = "macos"))]
fn in_path(path: &std::ffi::OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(not(target_os = "macos"))]
fn launch_app() -> Result<(), String> {
    let name = if cfg!(windows) { "tablex.exe" } else { "tablex" };
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|path| path.is_file());
    let program: PathBuf = match beside {
        Some(path) => path,
        // Linux packages link `/usr/bin/tablex`; Windows has no such place.
        None if cfg!(windows) => return Err(format!("{name} is not next to tablex-mcp")),
        None => in_path(std::env::var_os("PATH").as_deref().unwrap_or_default(), name)
            .ok_or_else(|| format!("{name} was not found next to tablex-mcp or in PATH"))?,
    };
    let mut command = Command::new(&program);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // Its own process group: the app must outlive this MCP server and its client's session.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
        );
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("{name} was not found next to tablex-mcp or on PATH")
        } else {
            format!("{}: {error}", program.display())
        }
    })?;
    // Reaped when the app ends, so it never lingers as a zombie of this process.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Why the app could not be reached.
#[derive(Debug)]
pub enum OpenError {
    /// Not "not running" (or there is no launcher): the channel's own error, nothing was started.
    Unreachable(ClientError),
    /// The launcher said no.
    CouldNotOpen(String),
    /// Started, but the channel did not answer in time (the last error is the detail).
    NotUp(String),
    /// The call was cancelled while the app was starting.
    Cancelled,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(error) => write!(f, "{error}"),
            Self::CouldNotOpen(why) => {
                write!(f, "could not open the tablex app ({why}); ask the user to open it and try again")
            }
            Self::NotUp(detail) => write!(
                f,
                "could not open the tablex app ({detail}); ask the user to open it and try again"
            ),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

/// Reaches the app's channel, starting the app first when it is not running.
#[derive(Clone)]
pub struct AppOpener {
    launcher: Option<Arc<dyn AppLauncher>>,
    wait: Duration,
    tick: Duration,
    /// Held from the first launch decision to the end of the wait: calls that run at once start
    /// the app once and then all find it up.
    gate: Arc<Mutex<()>>,
}

impl fmt::Debug for AppOpener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppOpener").field("launcher", &self.launcher.is_some()).finish()
    }
}

impl AppOpener {
    /// Never starts anything: a channel that is not up stays an [`OpenError::Unreachable`].
    pub fn none() -> Self {
        Self { launcher: None, wait: WAIT, tick: TICK, gate: Arc::default() }
    }

    /// Starts the app with `launcher`.
    pub fn with_launcher(launcher: Arc<dyn AppLauncher>) -> Self {
        Self { launcher: Some(launcher), ..Self::none() }
    }

    /// The installed app of this user ([`SystemLauncher`]); a test build starts nothing.
    pub fn system() -> Self {
        if cfg!(feature = "test-credentials") {
            return Self::none();
        }
        Self::with_launcher(Arc::new(SystemLauncher))
    }

    /// Another wait and polling interval (tests).
    #[must_use]
    pub fn timed(mut self, wait: Duration, tick: Duration) -> Self {
        self.wait = wait;
        self.tick = tick;
        self
    }

    /// Whether the app could be reached, or opened when a question needs it: the same answer as
    /// [`reach`](Self::reach) without starting anything (`Ok(true)`: it is closed and would be
    /// opened).
    pub fn check(&self, client: &AppClient) -> Result<bool, OpenError> {
        match client.reachable() {
            Ok(()) => Ok(false),
            Err(ClientError::NotRunning) if self.launcher.is_some() => Ok(true),
            Err(error) => Err(OpenError::Unreachable(error)),
        }
    }

    /// `Ok(true)`: the app was not running and this call started it; `Ok(false)`: it was up.
    /// `cancelled` is looked at every tick of the wait.
    pub fn reach(&self, client: &AppClient, cancelled: &dyn Fn() -> bool) -> Result<bool, OpenError> {
        match client.reachable() {
            Ok(()) => return Ok(false),
            Err(ClientError::NotRunning) => {}
            Err(error) => return Err(OpenError::Unreachable(error)),
        }
        let Some(launcher) = &self.launcher else {
            return Err(OpenError::Unreachable(ClientError::NotRunning));
        };
        let deadline = Instant::now() + self.wait;
        let _gate = loop {
            match self.gate.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    if cancelled() {
                        return Err(OpenError::Cancelled);
                    }
                    if Instant::now() >= deadline {
                        return Err(OpenError::NotUp(format!("it did not answer within {} s", self.wait.as_secs())));
                    }
                    std::thread::sleep(self.tick);
                }
            }
        };
        // A call that held the gate before this one may have started it.
        match client.reachable() {
            Ok(()) => return Ok(false),
            Err(ClientError::NotRunning) => {}
            Err(error) => return Err(OpenError::Unreachable(error)),
        }
        if cancelled() {
            return Err(OpenError::Cancelled);
        }
        launcher.launch().map_err(OpenError::CouldNotOpen)?;
        loop {
            if cancelled() {
                return Err(OpenError::Cancelled);
            }
            // The channel is made a moment after the process starts: any error is "not yet".
            let error = match client.reachable() {
                Ok(()) => return Ok(true),
                Err(error) => error,
            };
            if Instant::now() >= deadline {
                let detail = match error {
                    ClientError::NotRunning => String::new(),
                    error => format!(": {error}"),
                };
                return Err(OpenError::NotUp(format!(
                    "it did not answer within {} s{detail}",
                    self.wait.as_secs()
                )));
            }
            std::thread::sleep(self.tick);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approver::{no_way_to_ask, refusal, ElicitingApprover};
    use crate::app_port::AppChannel;
    use engine_agent::{
        AgentError, AppShow, ApprovalDecision, CancelToken, Language, WriteApproval, WriteApprover,
    };
    use engine_connect::app_channel::{ApprovalAsk, Listener, Reply, Request};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fake app that starts listening only when its launcher is called.
    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
        launches: Arc<AtomicUsize>,
        up: Arc<Mutex<Option<Listener>>>,
        seen: Arc<Mutex<Vec<Request>>>,
        asks: Arc<Mutex<Vec<ApprovalAsk>>>,
    }

    impl Fixture {
        fn new() -> Self {
            let mut builder = tempfile::Builder::new();
            builder.prefix("tx");
            #[cfg(unix)]
            builder.permissions(<std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700));
            let dir = builder.tempdir().unwrap();
            let path = dir.path().join("app.sock");
            Self {
                _dir: dir,
                path,
                launches: Arc::default(),
                up: Arc::default(),
                seen: Arc::default(),
                asks: Arc::default(),
            }
        }

        fn client(&self) -> AppClient {
            AppClient::new(self.path.clone())
        }

        fn listen(
            path: &std::path::Path,
            seen: &Arc<Mutex<Vec<Request>>>,
            asks: &Arc<Mutex<Vec<ApprovalAsk>>>,
        ) -> Listener {
            let (seen, asks) = (Arc::clone(seen), Arc::clone(asks));
            Listener::bind(
                path,
                Arc::new(move |request| match request {
                    Request::Approval { ask, .. } => {
                        asks.lock().unwrap().push(ask);
                        Reply::approval(true)
                    }
                    other => {
                        seen.lock().unwrap().push(other);
                        Reply::ok()
                    }
                }),
            )
            .unwrap()
        }

        /// A launcher that brings the app up (after `delay`).
        fn starts_the_app(&self, delay: Duration) -> Arc<dyn AppLauncher> {
            let (launches, up) = (Arc::clone(&self.launches), Arc::clone(&self.up));
            let (path, seen, asks) = (self.path.clone(), Arc::clone(&self.seen), Arc::clone(&self.asks));
            Arc::new(move || {
                launches.fetch_add(1, Ordering::SeqCst);
                // The launcher returns at once; the app's channel appears a moment later.
                let (path, up, seen, asks) = (path.clone(), Arc::clone(&up), Arc::clone(&seen), Arc::clone(&asks));
                std::thread::spawn(move || {
                    std::thread::sleep(delay);
                    *up.lock().unwrap() = Some(Fixture::listen(&path, &seen, &asks));
                });
                Ok(())
            })
        }

        /// A launcher that counts and does nothing else.
        fn counts(&self, outcome: Result<(), String>) -> Arc<dyn AppLauncher> {
            let launches = Arc::clone(&self.launches);
            Arc::new(move || {
                launches.fetch_add(1, Ordering::SeqCst);
                outcome.clone()
            })
        }

        fn launched(&self) -> usize {
            self.launches.load(Ordering::SeqCst)
        }
    }

    fn quick(opener: AppOpener) -> AppOpener {
        opener.timed(Duration::from_secs(5), Duration::from_millis(10))
    }

    fn allowing() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"schema_version": 7, "ai": {"agent_access": "read_write", "ask_every_change": true}}"#).unwrap();
        (dir, path)
    }

    fn write() -> WriteApproval<'static> {
        WriteApproval {
            connection_id: "c1",
            connection_name: "Warehouse",
            connection_type: "Development",
            production: false,
            language: Language::Sql,
            database: None,
            collection: None,
            statement: "UPDATE t SET x = 1",
            script: None,
            dangerous: None,
            approval: engine_agent::ApprovalLevel::Every,
            change: engine_agent::ChangeKind::Data,
            transaction: None,
        }
    }

    fn approver(fixture: &Fixture, opener: AppOpener) -> (tempfile::TempDir, ElicitingApprover) {
        let (dir, settings) = allowing();
        (dir, ElicitingApprover::new(Some(settings)).with_app(Some(fixture.client())).with_opener(quick(opener)))
    }

    #[test]
    fn a_closed_app_is_started_once_and_then_asked_the_question() {
        let fixture = Fixture::new();
        let (_dir, approver) = approver(&fixture, AppOpener::with_launcher(fixture.starts_the_app(Duration::from_millis(100))));
        assert_eq!(approver.approve(&write(), &CancelToken::new()), ApprovalDecision::Approve);
        assert_eq!(fixture.launched(), 1);
        assert_eq!(fixture.asks.lock().unwrap().len(), 1, "the question was asked in the app");
        // Up now: no second launch.
        assert_eq!(approver.approve(&write(), &CancelToken::new()), ApprovalDecision::Approve);
        assert_eq!(fixture.launched(), 1);
    }

    #[test]
    fn a_launcher_that_fails_is_a_plain_refusal() {
        let fixture = Fixture::new();
        let (_dir, approver) = approver(&fixture, AppOpener::with_launcher(fixture.counts(Err("no bundle".into()))));
        let ApprovalDecision::Refuse { reason } = approver.approve(&write(), &CancelToken::new()) else {
            panic!("refused");
        };
        assert!(
            reason.contains("could not open the tablex app (no bundle); ask the user to open it and try again"),
            "{reason}"
        );
        assert_eq!(fixture.launched(), 1);
    }

    #[test]
    fn an_app_that_never_comes_up_is_a_refusal_without_a_second_launch() {
        let fixture = Fixture::new();
        let opener = AppOpener::with_launcher(fixture.counts(Ok(()))).timed(Duration::from_millis(150), Duration::from_millis(10));
        let (_dir, settings) = allowing();
        let approver = ElicitingApprover::new(Some(settings)).with_app(Some(fixture.client())).with_opener(opener);
        let ApprovalDecision::Refuse { reason } = approver.approve(&write(), &CancelToken::new()) else {
            panic!("refused");
        };
        assert!(reason.contains("could not open the tablex app (it did not answer within"), "{reason}");
        assert_eq!(fixture.launched(), 1);
    }

    #[test]
    fn a_cancel_during_the_wait_stops_it() {
        let fixture = Fixture::new();
        let (_dir, approver) = approver(&fixture, AppOpener::with_launcher(fixture.counts(Ok(()))));
        let cancel = CancelToken::new();
        let stop = cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            stop.cancel();
        });
        let started = Instant::now();
        let ApprovalDecision::Refuse { reason } = approver.approve(&write(), &cancel) else {
            panic!("refused");
        };
        canceller.join().unwrap();
        assert!(reason.contains("cancelled"), "{reason}");
        assert!(started.elapsed() < Duration::from_secs(4), "did not wait the whole timeout");
        assert_eq!(fixture.launched(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn an_app_that_answers_wrongly_is_not_started_again() {
        // A socket whose peer is not the app: a regular file where the socket should be.
        let fixture = Fixture::new();
        std::fs::write(&fixture.path, b"not a socket").unwrap();
        let (_dir, approver) = approver(&fixture, AppOpener::with_launcher(fixture.counts(Ok(()))));
        let ApprovalDecision::Refuse { reason } = approver.approve(&write(), &CancelToken::new()) else {
            panic!("refused");
        };
        assert!(!reason.contains("could not open"), "{reason}");
        assert_eq!(fixture.launched(), 0);
    }

    #[test]
    fn without_a_launcher_the_old_refusal_stays() {
        let fixture = Fixture::new();
        let (_dir, approver) = approver(&fixture, AppOpener::none());
        assert_eq!(
            approver.approve(&write(), &CancelToken::new()),
            ApprovalDecision::Refuse { reason: refusal(&no_way_to_ask(Some(&ClientError::NotRunning))) }
        );
    }

    #[test]
    fn calls_at_once_start_the_app_once() {
        let fixture = Fixture::new();
        let opener = quick(AppOpener::with_launcher(fixture.starts_the_app(Duration::from_millis(150))));
        let client = fixture.client();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (opener, client) = (opener.clone(), client.clone());
                std::thread::spawn(move || opener.reach(&client, &|| false).map_err(|error| error.to_string()))
            })
            .collect();
        for thread in threads {
            thread.join().unwrap().unwrap();
        }
        assert_eq!(fixture.launched(), 1);
    }

    #[test]
    fn open_table_and_execute_and_show_start_the_app_too() {
        let fixture = Fixture::new();
        let channel = AppChannel::at(fixture.client())
            .with_opener(quick(AppOpener::with_launcher(fixture.starts_the_app(Duration::from_millis(50)))));
        channel.open_object("c1", "shop", None, "orders").unwrap();
        assert_eq!(fixture.launched(), 1);
        assert!(matches!(fixture.seen.lock().unwrap().as_slice(), [Request::OpenObject { .. }]));
        // Up now: the second tool does not launch.
        channel.show_query("c1", None, "SELECT 1", false).unwrap();
        assert_eq!(fixture.launched(), 1);
        assert!(matches!(fixture.seen.lock().unwrap().last(), Some(Request::ShowQuery { .. })));

        let closed = Fixture::new();
        let channel = AppChannel::at(closed.client())
            .with_opener(quick(AppOpener::with_launcher(closed.counts(Err("no bundle".into())))));
        let Err(AgentError::AppUnavailable(why)) = channel.show_query("c1", None, "SELECT 1", false) else {
            panic!("unavailable");
        };
        assert!(why.contains("could not open the tablex app (no bundle)"), "{why}");
        assert_eq!(closed.launched(), 1);
        // No launcher: as before.
        let plain = AppChannel::at(closed.client());
        assert!(matches!(plain.open_object("c1", "shop", None, "orders"), Err(AgentError::AppUnavailable(_))));
        assert_eq!(closed.launched(), 1);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn only_an_absolute_folder_of_the_path_is_searched_for_the_app() {
        let absolute = tempfile::tempdir().unwrap();
        let relative = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "tablex.exe" } else { "tablex" };
        std::fs::write(absolute.path().join(name), b"").unwrap();
        std::fs::write(relative.path().join(name), b"").unwrap();
        let cwd = std::env::current_dir().unwrap();
        // The folder of the relative entry, as seen from the working directory.
        let up = relative.path().strip_prefix(&cwd).map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("."));
        let join = |entries: &[&std::path::Path]| std::env::join_paths(entries).unwrap();
        // An empty and a relative entry come first and are skipped.
        let path = join(&[std::path::Path::new(""), std::path::Path::new("."), up.as_path(), absolute.path()]);
        assert_eq!(in_path(&path, name), Some(absolute.path().join(name)));
        assert_eq!(in_path(&join(&[std::path::Path::new(""), std::path::Path::new("."), up.as_path()]), name), None);
        assert_eq!(in_path(std::ffi::OsStr::new(""), name), None);
    }

    #[test]
    fn the_system_launcher_never_starts_a_real_app_in_a_test_build() {
        assert!(SystemLauncher.launch().is_err());
        assert!(AppOpener::system().launcher.is_none());
    }
}
