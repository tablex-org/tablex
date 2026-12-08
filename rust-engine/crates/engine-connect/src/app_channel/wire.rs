//! The part of the app channel that is the same on every platform: lines out of a byte stream, the
//! connection a listener serves, the question put to the user, the accepting of connections and the
//! client's requests. A platform brings its stream (a [`Duplex`]), how a listener is bound and how
//! a client connects (`unix.rs`, `windows.rs`).

use super::*;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// A connection to the other end of the channel: a Unix socket, a named pipe.
pub(super) trait Duplex: Read + Write + Send + Sync + Sized {
    /// Another handle to the same connection.
    fn try_clone(&self) -> io::Result<Self>;
    /// A read that waits longer than this fails with `WouldBlock` or `TimedOut`.
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    /// Ends reading for every handle of the connection: a blocked or later read sees the end.
    fn shutdown_read(&self);
    /// Whether the process at the other end is not known to be of this user: another user's, or
    /// one whose user the platform does not tell.
    fn peer_is_stranger(&self) -> bool;
}

/// How long a question's reader waits at most between two looks at whether the caller gave up.
pub(super) const ASK_TICK: Duration = Duration::from_millis(100);
/// Lines that are not the answer, in a row, after which the question is given up.
pub(super) const MAX_STRAY_LINES: usize = 8;
/// "No limit" for a line deadline.
pub(super) const NEVER: Duration = Duration::from_secs(u32::MAX as u64);

/// Connections served at once; one more is told it is busy and closed.
pub(super) const MAX_CONNECTIONS: usize = 8;
/// A request line has to arrive within this long of the start of the wait for it (a client that
/// trickles bytes, or says nothing, loses its connection).
pub(super) const LINE_DEADLINE: Duration = Duration::from_secs(10);
/// How often a blocked read wakes to look at the deadline.
pub(super) const READ_TICK: Duration = Duration::from_secs(1);
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a client waits for the answers (the app answers when the UI has taken the request).
pub(super) const CLIENT_TIMEOUT: Duration = Duration::from_secs(40);

/// The longest a connection that has not asked a question stays (a program that pings
/// forever does not hold one of the few places for ever).
const CONNECTION_LIFETIME: Duration = if cfg!(test) { Duration::from_secs(3) } else { Duration::from_secs(30) };

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LineError {
    TooLong,
    Timeout,
    Io(String),
}

impl std::fmt::Display for LineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLong => write!(f, "a line is longer than {MAX_REQUEST_BYTES} bytes"),
            Self::Timeout => write!(f, "no answer in time"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

/// What a connection is checked against: the launch's token, the launch id that goes in a ping's
/// answer, and the nonces already seen (a question that is sent twice is shown once).
pub(super) struct Auth {
    token: String,
    launch: String,
    seen: std::sync::Mutex<std::collections::VecDeque<String>>,
}

impl Auth {
    pub(super) fn new(token: &str) -> Self {
        Self { token: token.to_owned(), launch: launch_id(token), seen: Default::default() }
    }

    /// Records `nonce`; `false` if it was seen (the newest 1024 are remembered).
    fn fresh(&self, nonce: &str) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if seen.iter().any(|old| old == nonce) {
            return false;
        }
        seen.push_back(nonce.to_owned());
        if seen.len() > 1024 {
            seen.pop_front();
        }
        true
    }
}

/// Lines out of a byte stream, with a cap on their length and a deadline for each.
pub(super) struct Lines<R> {
    source: R,
    buffer: Vec<u8>,
}

impl<R: Read> Lines<R> {
    pub(super) fn new(source: R) -> Self {
        Self {
            source,
            buffer: Vec::new(),
        }
    }

    /// The next line without its newline (`None`: the stream ended between lines).
    pub(super) fn next(&mut self, deadline: Duration) -> Result<Option<Vec<u8>>, LineError> {
        let started = Instant::now();
        loop {
            if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                if end > MAX_REQUEST_BYTES {
                    return Err(LineError::TooLong);
                }
                let mut line: Vec<u8> = self.buffer.drain(..=end).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(Some(line));
            }
            if self.buffer.len() > MAX_REQUEST_BYTES {
                return Err(LineError::TooLong);
            }
            if started.elapsed() > deadline {
                return Err(LineError::Timeout);
            }
            let mut chunk = [0u8; 8192];
            match self.source.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(LineError::Io(error.to_string())),
            }
        }
    }
}

fn write_reply(stream: &mut impl Write, reply: &Reply) -> io::Result<()> {
    let mut line = serde_json::to_vec(reply).map_err(io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line)
}

fn serve_connection<S: Duplex>(mut stream: S, handler: &Handler, auth: &Auth) {
    // The channel is private to the user, but a peer of another user is never served.
    if stream.peer_is_stranger() {
        return;
    }
    if stream.set_read_timeout(Some(READ_TICK)).is_err()
        || stream.set_write_timeout(Some(WRITE_TIMEOUT)).is_err()
    {
        return;
    }
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    let started = Instant::now();
    let mut lines = Lines::new(reader);
    loop {
        // Whoever has not asked a question has only so long.
        let left = CONNECTION_LIFETIME.saturating_sub(started.elapsed());
        if left.is_zero() {
            return;
        }
        let reply = match lines.next(LINE_DEADLINE.min(left)) {
            Ok(Some(line)) => match serde_json::from_slice::<Request>(&line) {
                Ok(Request::Approval { nonce, mac, ask }) => {
                    // A question is one connection long: whatever happens, it ends it.
                    let reply = if !nonce_ok(&nonce) || !same_secret(&mac, &ask_mac(&auth.token, &ask, &nonce)) {
                        Reply::error("not authorised: the question is not signed with this launch's token")
                    } else if !auth.fresh(&nonce) {
                        Reply::error("this question was already sent")
                    } else if let Err(why) = ask.check() {
                        Reply::error(why)
                    } else {
                        ask_user(&stream, &mut lines, ask, &nonce, handler, auth)
                    };
                    let _ = write_reply(&mut stream, &reply);
                    return;
                }
                Ok(request) => {
                    let ping = matches!(request, Request::Ping { .. });
                    let mut reply = if request.needs_signature() {
                        match request.verified(&auth.token, |nonce| auth.fresh(nonce)) {
                            Ok(request) => handler(request),
                            Err(why) => Reply::error(why),
                        }
                    } else {
                        handle_request(request, handler.as_ref())
                    };
                    if ping && reply.ok {
                        reply.launch = Some(auth.launch.clone());
                    }
                    reply
                }
                Err(error) => Reply::error(format!("not a request: {error}")),
            },
            Ok(None) | Err(LineError::Io(_)) | Err(LineError::Timeout) => return,
            Err(LineError::TooLong) => {
                // The rest of the line cannot be told from the next request: close.
                let _ = write_reply(
                    &mut stream,
                    &Reply::error(format!("request is longer than {MAX_REQUEST_BYTES} bytes")),
                );
                return;
            }
        };
        if write_reply(&mut stream, &reply).is_err() {
            return;
        }
    }
}

/// Hands `ask` to the app and waits for the user's answer, which may take minutes. Meanwhile
/// this thread watches the connection: when the client closes it (a cancelled call, a client
/// that died) the question is withdrawn. The answer is stamped with `ask`'s id and signed over
/// the question, the nonce and the choice.
fn ask_user<S: Duplex>(
    stream: &S,
    lines: &mut Lines<S>,
    ask: ApprovalAsk,
    nonce: &str,
    handler: &Handler,
    auth: &Auth,
) -> Reply {
    let signed = ask.clone();
    let id = ask.id.clone();
    let Ok(wake) = stream.try_clone() else {
        return Reply::error("tablex could not take the question");
    };
    let (done, answered) = std::sync::mpsc::channel();
    let handed = Request::Approval {
        nonce: String::new(),
        mac: String::new(),
        ask,
    };
    let reply = std::thread::scope(|scope| {
        scope.spawn(|| {
            let _ = done.send(handler(handed));
            // Wakes the watching read below; the answer is already in the channel.
            wake.shutdown_read();
        });
        // Anything the client sends meanwhile is not a request this connection answers.
        while let Ok(Some(_)) = lines.next(NEVER) {}
        match answered.try_recv() {
            Ok(reply) => reply,
            Err(_) => {
                // The client went first: take the question down and let the handler finish.
                let _ = handler(Request::Withdraw { id: id.clone() });
                Reply::error("the question was withdrawn")
            }
        }
    });
    match reply.answer {
        Some(answer) if reply.ok => {
            let proof = answer_proof(&auth.token, &signed, nonce, answer.approve);
            Reply {
                answer: Some(ApprovalAnswer { id, approve: answer.approve, proof }),
                note: reply.note,
                ..Reply::ok()
            }
        }
        _ if reply.ok => Reply::error("tablex gave no answer"),
        _ => reply,
    }
}

/// Serves the connections `accept` brings, each on a thread of its own, until `accept` has no more
/// or `stop` is set; one over [`MAX_CONNECTIONS`] is told it is busy and closed.
pub(super) fn accept_loop<S: Duplex + 'static>(
    mut accept: impl FnMut() -> Option<S>,
    stop: &AtomicBool,
    handler: &Handler,
    auth: &Arc<Auth>,
) {
    let active = Arc::new(AtomicUsize::new(0));
    while let Some(mut stream) = accept() {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
            let _ = write_reply(&mut stream, &Reply::error("tablex is busy: try again"));
            continue;
        }
        let (handler, active, auth) = (Arc::clone(handler), Arc::clone(&active), Arc::clone(auth));
        let spawned = std::thread::Builder::new()
            .name("tablex-app-channel-conn".into())
            .spawn({
                let active = Arc::clone(&active);
                move || {
                    serve_connection(stream, &handler, &auth);
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// The token in `file`, if it is one: 32 or more hex digits.
pub(super) fn parse_token(file: impl Read) -> Result<String, ClientError> {
    let mut token = String::new();
    file.take(256)
        .read_to_string(&mut token)
        .map_err(|error| ClientError::Failed(format!("the approval token cannot be read: {error}")))?;
    let token = token.trim().to_owned();
    if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ClientError::Failed("the approval token is not one".into()));
    }
    Ok(token)
}

/// The error for a token file that is not there (an app of before the token).
pub(super) fn token_error(error: &io::Error) -> ClientError {
    match error.kind() {
        io::ErrorKind::NotFound => {
            ClientError::Failed("this tablex has no approval token: update tablex, then try again".into())
        }
        _ => ClientError::Failed(format!("the approval token cannot be read: {error}")),
    }
}

/// The MCP server's end.
#[derive(Debug, Clone)]
pub struct AppClient {
    path: PathBuf,
}

impl AppClient {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// The client for the channel of the app in the app data dir.
    pub fn at_default_location() -> Option<Self> {
        socket_path().map(Self::new)
    }

    /// Writes the ping and reads its answer. With `launch`, the app has to be that launch of it
    /// (the one whose token was read); nothing else is written before that is known.
    fn start<S: Duplex>(
        stream: &mut S,
        tick: Duration,
        launch: Option<&str>,
    ) -> Result<Lines<S>, ClientError> {
        let failed = |error: io::Error| ClientError::Failed(error.to_string());
        stream.set_read_timeout(Some(tick)).map_err(failed)?;
        stream
            .set_write_timeout(Some(WRITE_TIMEOUT))
            .map_err(failed)?;
        let mut out = serde_json::to_vec(&Request::Ping { protocol: PROTOCOL })
            .map_err(|error| ClientError::Failed(error.to_string()))?;
        out.push(b'\n');
        stream.write_all(&out).map_err(failed)?;
        let mut lines = Lines::new(stream.try_clone().map_err(failed)?);
        let hello = Self::read(&mut lines, CLIENT_TIMEOUT)?;
        if !hello.ok || hello.protocol != Some(PROTOCOL) {
            return Err(ClientError::Failed(hello.error.unwrap_or_else(|| {
                format!(
                    "tablex speaks protocol {}, this program protocol {PROTOCOL}: update the older one",
                    hello.protocol.map_or_else(|| "none".to_owned(), |protocol| protocol.to_string())
                )
            })));
        }
        if launch.is_some_and(|launch| hello.launch.as_deref() != Some(launch)) {
            return Err(ClientError::Failed(
                "tablex was restarted while this program was connecting: try again".into(),
            ));
        }
        Ok(lines)
    }

    fn read<S: Duplex>(lines: &mut Lines<S>, deadline: Duration) -> Result<Reply, ClientError> {
        let line = lines
            .next(deadline)
            .map_err(|error| ClientError::Failed(error.to_string()))?
            .ok_or_else(|| ClientError::Failed("tablex closed the connection".into()))?;
        serde_json::from_slice(&line)
            .map_err(|error| ClientError::Failed(format!("unreadable reply: {error}")))
    }

    /// Sends `request` (after a ping that checks the protocol) and returns tablex's answer.
    ///
    /// A request that acts on the app's window (`open_object`, `show_query`) is signed with the
    /// token of the launch (never sent), and sent only once the app has said it is that launch.
    pub fn send(&self, request: &Request) -> Result<Reply, ClientError> {
        let mut stream = imp::connect(&self.path)?;
        let mut signed = request.clone();
        let launch = if signed.needs_signature() {
            let token = imp::read_token(&self.path)?;
            signed.sign(&token);
            Some(launch_id(&token))
        } else {
            None
        };
        let mut lines = Self::start(&mut stream, READ_TICK, launch.as_deref())?;
        // Only now: the app has said it is the launch whose token signed the request.
        let mut line = serde_json::to_vec(&signed).map_err(|error| ClientError::Failed(error.to_string()))?;
        line.push(b'\n');
        stream.write_all(&line).map_err(|error| ClientError::Failed(error.to_string()))?;
        let reply = Self::read(&mut lines, CLIENT_TIMEOUT)?;
        if reply.ok {
            Ok(reply)
        } else {
            Err(ClientError::Refused(refusal_text(
                reply.error.unwrap_or_else(|| "no reason given".into()),
            )))
        }
    }

    /// Whether a tablex that can take a question answers here: the connection and the peer are
    /// trusted ([`imp::connect`]), the token file is the app's own, and a ping is answered.
    pub fn reachable(&self) -> Result<(), ClientError> {
        let mut stream = imp::connect(&self.path)?;
        let token = imp::read_token(&self.path)?;
        Self::start(&mut stream, ASK_TICK, Some(&launch_id(&token))).map(drop)
    }

    /// Puts `ask` to the user in the app and returns whether they approved. Waits for as long
    /// as the user takes; `cancelled` is looked at about every [`ASK_TICK`], and when it says
    /// so the connection is closed, which takes the question off the app's screen
    /// ([`ClientError::Cancelled`]). An app that closes, or a connection that drops, is an
    /// error: never an approval.
    ///
    /// The token is never sent: the request carries a fresh nonce and a MAC over the question
    /// ([`ask_mac`]), and an answer counts only if it is for `ask.id` and carries the proof
    /// ([`answer_proof`]) over the same question, this nonce and its choice. One that is not is
    /// ignored, and [`MAX_STRAY_LINES`] of them end the question. The question is sent only once
    /// the app has said it is the launch whose token was read.
    pub fn ask_approval(
        &self,
        ask: &ApprovalAsk,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, ClientError> {
        self.ask_with_note(ask, cancelled).map(|(approved, _)| approved)
    }

    /// [`ask_approval`](Self::ask_approval), and the note the app put in its reply (for a settings
    /// question: what it did). The note is not signed: it is for the audit line and the agent, never
    /// something that decides.
    pub fn ask_with_note(
        &self,
        ask: &ApprovalAsk,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(bool, Option<String>), ClientError> {
        let mut stream = imp::connect(&self.path)?;
        let token = imp::read_token(&self.path)?;
        let mut lines = Self::start(&mut stream, ASK_TICK, Some(&launch_id(&token)))?;
        let nonce = random_hex(16);
        let request = Request::Approval {
            mac: ask_mac(&token, ask, &nonce),
            nonce: nonce.clone(),
            ask: ask.clone(),
        };
        let mut line = serde_json::to_vec(&request).map_err(|error| ClientError::Failed(error.to_string()))?;
        line.push(b'\n');
        stream.write_all(&line).map_err(|error| ClientError::Failed(error.to_string()))?;
        let mut stray = 0;
        loop {
            if cancelled() {
                return Err(ClientError::Cancelled);
            }
            let reply = match lines.next(ASK_TICK) {
                Ok(Some(line)) => serde_json::from_slice::<Reply>(&line).ok(),
                Ok(None) => {
                    return Err(ClientError::Failed("tablex closed the connection".into()))
                }
                Err(LineError::Timeout) => continue,
                Err(error) => return Err(ClientError::Failed(error.to_string())),
            };
            match reply {
                Some(Reply { ok: false, error, .. }) => {
                    return Err(ClientError::Refused(
                        error.unwrap_or_else(|| "no reason given".into()),
                    ))
                }
                Some(Reply { answer: Some(answer), note, .. })
                    if answer.id == ask.id
                        && same_secret(&answer.proof, &answer_proof(&token, ask, &nonce, answer.approve)) =>
                {
                    return Ok((answer.approve, note));
                }
                _ => {
                    stray += 1;
                    if stray >= MAX_STRAY_LINES {
                        return Err(ClientError::Failed(
                            "tablex sent answers that are not for this question".into(),
                        ));
                    }
                }
            }
        }
    }
}
