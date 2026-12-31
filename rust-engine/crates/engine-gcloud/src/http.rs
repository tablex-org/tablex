//! `ureq` (rustls) with a cancel: requests, and replies read piece by piece.
//!
//! * A request runs on a thread of its own, which hands the reply's bytes over a small channel: the
//!   caller stops waiting the moment it is cancelled, and that thread closes its socket (see
//!   [`Guarded`]) and ends. A slow reader holds back the server instead of piling up the reply.
//! * A redirect is never followed. Plain http goes to this computer only and past any proxy, so a
//!   token is never sent in clear to another host.

use std::cell::RefCell;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Buffers, Connector, DefaultConnector, NextTimeout, Transport};
use ureq::Agent;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a waiting caller looks for a cancel.
pub const POLL: Duration = Duration::from_millis(20);
/// What `shutdown` waits for the requests nobody waits for.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const CHUNK: usize = 64 * 1024;

/// Why a request got no whole reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Nothing of the request left this computer.
    NotSent(String),
    /// The request was sent, no whole reply came.
    NoReply(String),
    Cancelled { sent: bool },
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(reason) => write!(f, "cannot reach the server: {reason}"),
            Self::NoReply(reason) => write!(f, "the reply did not arrive: {reason}"),
            Self::Cancelled { .. } => f.write_str("operation cancelled"),
        }
    }
}

/// One request.
pub(crate) struct Call<'a> {
    pub method: &'static str,
    pub url: &'a str,
    pub headers: &'a [(&'static str, &'a str)],
    pub body: Option<Vec<u8>>,
    /// The longest wait for the next byte of the reply.
    pub idle: Duration,
}

/// What a request thread and its caller share.
#[derive(Debug, Default)]
struct Flags {
    /// Raised to end the request.
    abort: AtomicBool,
    /// Some of the request was written to the server.
    sent: AtomicBool,
}

enum Message {
    Head { status: u16, date: Option<String> },
    Data(Vec<u8>),
    /// The reply ended as its framing said it would.
    End,
    Failed(String),
}

/// Threads of requests; those a cancel left behind stay until their request ends.
static WORKERS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// Keeps a thread nobody waits for until [`join_workers`].
pub fn track(worker: JoinHandle<()>) {
    let mut workers = WORKERS.lock().unwrap_or_else(PoisonError::into_inner);
    workers.retain(|worker| !worker.is_finished());
    workers.push(worker);
}

/// Counts the shutdowns, so that a thread can tell there was one since it started.
static SHUTDOWNS: AtomicU64 = AtomicU64::new(0);

/// Whether [`join_workers`] has been called since now: a thread nobody waits for stops then.
pub fn shutdown_flag() -> impl Fn() -> bool + Send + 'static {
    let started = SHUTDOWNS.load(Ordering::Acquire);
    move || SHUTDOWNS.load(Ordering::Acquire) != started
}

/// Waits (bounded) for the requests still running: the host may unload the library afterwards.
pub fn join_workers() {
    SHUTDOWNS.fetch_add(1, Ordering::AcqRel);
    let workers = std::mem::take(&mut *WORKERS.lock().unwrap_or_else(PoisonError::into_inner));
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    for worker in workers {
        while !worker.is_finished() && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
    }
}

thread_local! {
    /// The flags of the request this thread runs.
    static FLAGS: RefCell<Option<Arc<Flags>>> = const { RefCell::new(None) };
}

fn aborted() -> Result<(), ureq::Error> {
    let raised = FLAGS.with(|flags| flags.borrow().as_ref().is_some_and(|flags| flags.abort.load(Ordering::Acquire)));
    if raised {
        return Err(ureq::Error::Io(io::Error::new(io::ErrorKind::ConnectionAborted, "the operation was cancelled")));
    }
    Ok(())
}

/// Puts [`Guarded`] around every connection of the agent.
#[derive(Debug)]
struct Guard;

impl Connector<Box<dyn Transport>> for Guard {
    type Out = Guarded;

    fn connect(
        &self,
        _details: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<Box<dyn Transport>>,
    ) -> Result<Option<Guarded>, ureq::Error> {
        Ok(chained.map(Guarded))
    }
}

/// A connection that fails as soon as the request on it is cancelled, which makes `ureq` drop it and
/// so close its socket, and that says when the request starts to leave.
#[derive(Debug)]
struct Guarded(Box<dyn Transport>);

impl Transport for Guarded {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        // A cancel while the connection was being made: the request is not sent after all.
        aborted()?;
        FLAGS.with(|flags| {
            if let Some(flags) = flags.borrow().as_ref() {
                flags.sent.store(true, Ordering::Release);
            }
        });
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let started = Instant::now();
        loop {
            aborted()?;
            let remaining = (!timeout.after.is_not_happening()).then(|| (*timeout.after).saturating_sub(started.elapsed()));
            if remaining == Some(Duration::ZERO) {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            let slice = remaining.map_or(POLL, |remaining| remaining.min(POLL));
            match self.0.await_input(NextTimeout { after: slice.into(), reason: timeout.reason }) {
                Err(ureq::Error::Timeout(_)) => {}
                other => return other,
            }
        }
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

/// A reply, its body still arriving.
pub struct Reply {
    pub status: u16,
    pub date: Option<String>,
    receiver: Receiver<Message>,
    flags: Arc<Flags>,
    idle: Duration,
    done: bool,
}

/// The next message, or why there will be none.
fn receive(
    receiver: &Receiver<Message>,
    flags: &Flags,
    idle: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<Message, Failure> {
    let deadline = Instant::now() + idle;
    loop {
        if cancelled() {
            flags.abort.store(true, Ordering::Release);
            return Err(Failure::Cancelled { sent: flags.sent.load(Ordering::Acquire) });
        }
        let failure = match receiver.recv_timeout(POLL) {
            Ok(Message::Failed(reason)) => reason,
            Ok(message) => return Ok(message),
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
            Err(RecvTimeoutError::Timeout) => {
                flags.abort.store(true, Ordering::Release);
                "timed out".to_owned()
            }
            Err(RecvTimeoutError::Disconnected) => "the request failed".to_owned(),
        };
        return Err(if flags.sent.load(Ordering::Acquire) {
            Failure::NoReply(failure)
        } else {
            Failure::NotSent(failure)
        });
    }
}

impl Reply {
    /// The next piece of the body; `None` once the whole of it has arrived.
    pub fn chunk(&mut self, cancelled: &dyn Fn() -> bool) -> Result<Option<Vec<u8>>, Failure> {
        if self.done {
            return Ok(None);
        }
        match receive(&self.receiver, &self.flags, self.idle, cancelled)? {
            Message::Data(data) => Ok(Some(data)),
            Message::End => {
                self.done = true;
                Ok(None)
            }
            _ => Err(Failure::NoReply("the request failed".into())),
        }
    }

    /// The whole body, at most `cap` bytes of it.
    pub fn read_all(&mut self, cap: usize, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, Failure> {
        let mut body = Vec::new();
        while let Some(data) = self.chunk(cancelled)? {
            if body.len() + data.len() > cap {
                return Err(Failure::NoReply(format!("the reply is larger than {} MiB", cap / (1024 * 1024))));
            }
            body.extend_from_slice(&data);
        }
        Ok(body)
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        // A body left unread is not waited for.
        if !self.done {
            self.flags.abort.store(true, Ordering::Release);
        }
    }
}

pub(crate) struct Http {
    /// The driver's name, for the request threads.
    name: &'static str,
    /// For `https`: the system's proxy settings apply (a CONNECT tunnel keeps TLS end to end).
    secure: Agent,
    /// For `http`, which is loopback only: never through a proxy.
    local: Agent,
}

fn agent(name: &str, proxy: bool) -> Agent {
    let mut settings = Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .user_agent(format!("tablex-{name}-driver"));
    if !proxy {
        settings = settings.proxy(None);
    }
    Agent::with_parts(settings.build(), DefaultConnector::new().chain(Guard), DefaultResolver::default())
}

fn work(agent: &Agent, request: ureq::http::Request<Vec<u8>>, sender: &SyncSender<Message>) -> Result<(), String> {
    // A GET carries no body; `ureq` refuses one.
    let response = if request.method() == ureq::http::Method::GET {
        let (parts, _) = request.into_parts();
        agent.run(ureq::http::Request::from_parts(parts, ()))
    } else {
        agent.run(request)
    }
    .map_err(|error| error.to_string())?;
    let date = response.headers().get("date").and_then(|value| value.to_str().ok()).map(str::to_owned);
    let head = Message::Head { status: response.status().as_u16(), date };
    if sender.send(head).is_err() {
        return Ok(());
    }
    let mut body = response.into_body().into_with_config().limit(u64::MAX).reader();
    let mut buffer = vec![0; CHUNK];
    loop {
        match body.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if sender.send(Message::Data(buffer[..read].to_vec())).is_err() {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let _ = sender.send(Message::End);
    Ok(())
}

impl Http {
    pub(crate) fn new(name: &'static str) -> Self {
        Self { name, secure: agent(name, true), local: agent(name, false) }
    }

    /// Sends `call` and waits for the status of the reply.
    pub(crate) fn send(&self, call: Call<'_>, cancelled: &dyn Fn() -> bool) -> Result<Reply, Failure> {
        if cancelled() {
            return Err(Failure::Cancelled { sent: false });
        }
        let agent = if call.url.starts_with("https://") { &self.secure } else { &self.local }.clone();
        let mut request = ureq::http::Request::builder().method(call.method).uri(call.url);
        for (name, value) in call.headers {
            request = request.header(*name, *value);
        }
        // The builder's own message could echo a header value.
        let request = request
            .body(call.body.unwrap_or_default())
            .map_err(|_| Failure::NotSent("the address or a header holds a character HTTP cannot carry".into()))?;
        let flags = Arc::new(Flags::default());
        let shared = Arc::clone(&flags);
        let (sender, receiver) = sync_channel(4);
        let worker = std::thread::Builder::new()
            .name(format!("dbengine-{}", self.name))
            .spawn(move || {
                FLAGS.with(|flags| *flags.borrow_mut() = Some(shared));
                if let Err(reason) = work(&agent, request, &sender) {
                    let _ = sender.send(Message::Failed(reason));
                }
            })
            .map_err(|error| Failure::NotSent(format!("cannot start a request thread: {error}")))?;
        track(worker);
        match receive(&receiver, &flags, call.idle, cancelled)? {
            Message::Head { status, date } => Ok(Reply { status, date, receiver, flags, idle: call.idle, done: false }),
            _ => Err(Failure::NoReply("the request failed".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_sees_a_shutdown_that_came_after_it_started() {
        let before = shutdown_flag();
        assert!(!before());
        join_workers();
        assert!(before() && !shutdown_flag()());
    }
}
