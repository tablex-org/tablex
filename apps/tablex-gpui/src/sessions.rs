//! Runtime connection status shared by the navigator and query tabs: one entry
//! per saved connection, reused until disconnect. The driver session itself
//! lives in `AppRoot::driver_runtime`.

use std::collections::{HashMap, HashSet};

use crate::connections::SavedConnection;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Failed(String),
}

/// Shown for a session that dropped while connected.
pub const CONNECTION_LOST_REASON: &str = "Connection to the database was lost";

/// Whether a stringified driver failure says the session is gone
/// (`driver rejected the request: <area>.not_connected: ...`, or a plain failure whose message
/// says the connection dropped, see [`is_connection_lost_rejection`]).
pub fn is_connection_lost_error(error: &str) -> bool {
    crate::error_log::DriverRejection::parse(error)
        .is_some_and(|rejection| is_connection_lost_rejection(rejection.code, error))
}

/// Whether a driver error code says a write was sent and whether it took effect is not known (`<area>.commit_unknown`). Read this
/// before the words of a lost connection, which such a message often holds: the statement must not be said to have failed, or be
/// offered to run again.
pub fn is_commit_unknown_code(code: &str) -> bool {
    code.ends_with(".commit_unknown")
}

/// Whether a driver error code says the session is gone.
pub fn is_connection_lost_code(code: &str) -> bool {
    code.ends_with(".not_connected")
}

/// Whether a driver's refusal says the session is gone: its code (`<area>.not_connected`), or a
/// plain failure (`query.failed`) whose message is the network's or the client library's word for
/// a dropped connection. An older driver, or a path of a driver that does not tell the two apart,
/// reports a socket the server or the network closed while the app was idle that way; without
/// this the session would stay "connected" and every run and refresh would fail on it until the
/// app restarts. A cancel is never a lost connection.
pub fn is_connection_lost_rejection(code: &str, message: &str) -> bool {
    if is_connection_lost_code(code) {
        return true;
    }
    if code.ends_with(".cancelled") || code.ends_with(".interrupted") {
        return false;
    }
    // Kafka's driver opens a broker's connection when a request needs it, so this is no failure of connecting.
    if code == "connect.io" && message.to_lowercase().contains("cannot connect to ") {
        return true;
    }
    message_says_connection_lost(message)
        || (!code.starts_with("connect") && (message_says_unreachable(message) || message_says_reconnect_failed(message)))
}

/// Whether a failure says that no answer came in time. The server may only be slow, so the session is not lost for it: the
/// connection is checked (see `app::recovery`).
pub fn is_unanswered_error(error: &str) -> bool {
    let Some(rejection) = crate::error_log::DriverRejection::parse(error) else { return false };
    if rejection.code.starts_with("connect") {
        return false;
    }
    let lower = error.to_lowercase();
    rejection.code.ends_with(".timeout") || ["timed out", "no answer in time", "did not answer within", "no reply from"].iter().any(|words| lower.contains(words))
}

/// What cut a connection, as far as the driver's words tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loss {
    /// The server's machine answered, nothing listens there.
    Refused,
    /// Nothing came back.
    NoAnswer,
    /// The server's name has no address (a VPN that is off).
    UnknownHost,
    /// It was closed under the session.
    Closed,
}

/// The cause in the text of a lost connection (see [`is_connection_lost_error`]).
pub fn loss_of(error: &str) -> Loss {
    let lower = error.to_lowercase();
    let says = |words: &[&str]| words.iter().any(|words| lower.contains(words));
    if says(UNKNOWN_HOST_WORDS) {
        Loss::UnknownHost
    } else if says(&["connection refused", "actively refused"]) {
        Loss::Refused
    } else if says(UNREACHABLE_WORDS) || says(&["timed out", "did not finish within", "did not react to the cancel", "did not acknowledge the cancel", "did not answer", "no answer"]) {
        Loss::NoAnswer
    } else {
        Loss::Closed
    }
}

const UNKNOWN_HOST_WORDS: &[&str] = &[
    "failed to lookup address",
    "name or service not known",
    "nodename nor servname",
    "no such host",
    "temporary failure in name resolution",
];

/// A driver that opens another connection for a live session (a listing, each request of an HTTP database) and cannot. Its own
/// words, then the network's: "connection refused" alone may be the server's, about another server it was asked to reach, and a
/// login that is refused is not a lost connection.
fn message_says_reconnect_failed(message: &str) -> bool {
    let lower = message.to_lowercase();
    if ["cannot reach clickhouse:", "cannot reach trino:", "cannot reach dynamodb:", "cannot reach the server:"].iter().any(|words| lower.contains(words)) {
        return true;
    }
    lower.contains("connect failed")
        && (UNKNOWN_HOST_WORDS.iter().chain(UNREACHABLE_WORDS).any(|words| lower.contains(words))
            || ["connection refused", "actively refused", "error connecting to server", "timed out", "did not finish within", "did not answer in time", "stream operation failed"].iter().any(|words| lower.contains(words)))
}

/// Words for a server a live session can no longer reach (the network or a VPN went away). While connecting they
/// are that attempt's own failure, not a lost session.
const UNREACHABLE_WORDS: &[&str] = &[
    "server selection timeout",
    "no available servers",
    // What the MongoDB client says first, while a server it was talking to stops answering.
    "server monitor timeout",
    "connection pool for",
    "i/o error: timed out",
    "network is unreachable",
    "no route to host",
    "host is unreachable",
    "host is down",
];

fn message_says_unreachable(message: &str) -> bool {
    let lower = message.to_lowercase();
    UNREACHABLE_WORDS.iter().any(|words| lower.contains(words))
}

/// Words of drivers and operating systems for a connection that dropped (not one that was never
/// made: "connection refused" belongs to connecting).
const LOST_CONNECTION_WORDS: &[&str] = &[
    "connection closed",
    "connection is closed",
    "connection was closed",
    "connection reset",
    "connection lost",
    "connection aborted",
    "connection was lost",
    "closed the connection",
    "server closed the connection",
    "broken pipe",
    "reset by peer",
    "socket closed",
    "socket is not connected",
    "unexpected eof",
    "unexpected end of file",
    "communications link failure",
    "not connected",
];

/// [`is_connection_lost_rejection`]'s message test (case-insensitive); also `os error 32`
/// (EPIPE), `54` / `104` (ECONNRESET on macOS / Linux), `57` / `107` (ENOTCONN), `10053` /
/// `10054` (Windows aborted / reset).
pub fn message_says_connection_lost(message: &str) -> bool {
    let lower = message.to_lowercase();
    if LOST_CONNECTION_WORDS.iter().any(|words| lower.contains(words)) {
        return true;
    }
    lower.match_indices("os error ").any(|(at, prefix)| {
        let digits: String = lower[at + prefix.len()..].chars().take_while(char::is_ascii_digit).collect();
        matches!(digits.as_str(), "32" | "54" | "104" | "57" | "107" | "10053" | "10054")
    })
}

/// Pure session map: saved-connection UUID -> runtime status.
#[derive(Debug, Default)]
pub struct ConnectionSessions {
    statuses: HashMap<String, ConnectionStatus>,
    generations: HashMap<String, u64>,
    next_generation: u64,
    /// Connections that were live and then disconnected (user action or
    /// teardown), until the next connect attempt. Tells "was connected, now
    /// gone" from "never connected" (both read `Disconnected`).
    dropped: HashSet<String>,
    /// Live sessions the computer slept under: nothing says they died, nothing vouches that they
    /// did not. The next use reconnects them first (see `app::recovery`).
    stale: HashSet<String>,
    /// When each live session finished connecting (the quick preview of a connection row says it).
    connected_at: HashMap<String, std::time::SystemTime>,
    /// Counts the changes of what a connection shows (its status, and being dropped): a view that draws
    /// them knows it is out of date when this moved.
    revision: u64,
}

impl ConnectionSessions {
    /// See the field: changes whenever a connection's status changes.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn status(&self, connection: &str) -> ConnectionStatus {
        self.statuses
            .get(connection)
            .cloned()
            .unwrap_or(ConnectionStatus::Disconnected)
    }

    pub fn is_connected(&self, connection: &str) -> bool {
        self.status(connection) == ConnectionStatus::Connected
    }

    pub fn begin_connect(&mut self, connection: &str) -> Option<u64> {
        match self.status(connection) {
            ConnectionStatus::Disconnected | ConnectionStatus::Failed(_) => {
                self.dropped.remove(connection);
                self.stale.remove(connection);
                self.connected_at.remove(connection);
                self.next_generation = self.next_generation.wrapping_add(1);
                let generation = self.next_generation;
                self.generations.insert(connection.to_string(), generation);
                self.statuses
                    .insert(connection.to_string(), ConnectionStatus::Connecting);
                self.revision += 1;
                Some(generation)
            }
            _ => None,
        }
    }

    pub fn finish_connect(
        &mut self,
        connection: &str,
        generation: u64,
        result: Result<(), String>,
    ) -> bool {
        if self.generations.get(connection).copied() != Some(generation) {
            return false;
        }
        match self.statuses.get_mut(connection) {
            Some(status) if matches!(status, ConnectionStatus::Connecting) => {
                *status = match result {
                    Ok(()) => {
                        self.connected_at.insert(connection.to_string(), std::time::SystemTime::now());
                        ConnectionStatus::Connected
                    }
                    Err(error) => ConnectionStatus::Failed(redact_secrets(&error)),
                };
                self.revision += 1;
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    /// Flips a live session to `Failed` after a driver reported
    /// `*.not_connected`, so every tab of the connection shows the
    /// reconnect state. `false` when the session was not connected (nothing
    /// changes then).
    pub fn mark_lost(&mut self, connection: &str) -> bool {
        self.mark_lost_because(connection, CONNECTION_LOST_REASON.to_string())
    }

    /// [`Self::mark_lost`] with the reason the banner shows (a dead SSH tunnel names itself).
    pub fn mark_lost_because(&mut self, connection: &str, reason: String) -> bool {
        if !self.is_connected(connection) {
            return false;
        }
        self.generations.remove(connection);
        self.stale.remove(connection);
        self.connected_at.remove(connection);
        self.statuses
            .insert(connection.to_string(), ConnectionStatus::Failed(reason));
        self.revision += 1;
        true
    }

    /// Marks every live session stale (the system woke); returns how many there were.
    pub fn mark_all_stale(&mut self) -> usize {
        let live: Vec<String> = self.connected().map(str::to_string).collect();
        let count = live.len();
        self.stale.extend(live);
        count
    }

    /// The session was live when the system slept, and nothing has reconnected it since.
    pub fn is_stale(&self, connection: &str) -> bool {
        self.stale.contains(connection) && self.is_connected(connection)
    }

    /// The connection was live and has been disconnected since.
    pub fn was_dropped(&self, connection: &str) -> bool {
        self.dropped.contains(connection)
    }

    /// When the live session of `connection` finished connecting.
    pub fn connected_since(&self, connection: &str) -> Option<std::time::SystemTime> {
        self.connected_at.get(connection).copied().filter(|_| self.is_connected(connection))
    }

    pub fn generation(&self, connection: &str) -> Option<u64> {
        self.generations.get(connection).copied()
    }

    /// Forgets the connection's status; `true` when it was live (it is then
    /// remembered as dropped).
    pub fn disconnect(&mut self, connection: &str) -> bool {
        self.generations.remove(connection);
        self.stale.remove(connection);
        self.connected_at.remove(connection);
        let removed = self.statuses.remove(connection);
        if removed.is_some() {
            self.revision += 1;
        }
        let was_connected = removed == Some(ConnectionStatus::Connected);
        if was_connected {
            self.dropped.insert(connection.to_string());
        }
        was_connected
    }

    /// The saved-connection ids of every live session.
    pub fn connected(&self) -> impl Iterator<Item = &str> {
        self.statuses
            .iter()
            .filter(|(_, status)| **status == ConnectionStatus::Connected)
            .map(|(key, _)| key.as_str())
    }

    pub fn status_keys(&self) -> Vec<String> {
        self.statuses.keys().cloned().collect()
    }
}

pub use engine_connect::records::redact_secrets;

/// Chooses the engine URI for a connection from its persisted state,
/// rehydrating the Keychain password when the user saved one.
pub fn engine_uri(conn: &SavedConnection) -> Result<engine_connect::records::RuntimeUri, String> {
    crate::connections::resolve_runtime_uri(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONN: &str = "conn-1";

    #[test]
    fn begin_connect_only_from_disconnected_or_failed() {
        let mut sessions = ConnectionSessions::default();

        let generation = sessions
            .begin_connect(CONN)
            .expect("first connect should start");
        assert!(
            sessions.begin_connect(CONN).is_none(),
            "connecting blocks re-entry"
        );

        sessions.finish_connect(CONN, generation, Ok(()));
        assert!(
            sessions.begin_connect(CONN).is_none(),
            "connected blocks re-entry"
        );

        sessions.disconnect(CONN);
        assert!(
            sessions.begin_connect(CONN).is_some(),
            "disconnected allows reconnect"
        );
    }

    #[test]
    fn a_session_knows_since_when_it_is_connected() {
        let mut sessions = ConnectionSessions::default();
        assert!(sessions.connected_since(CONN).is_none());
        let generation = sessions.begin_connect(CONN).expect("connect should start");
        assert!(sessions.connected_since(CONN).is_none(), "not connected yet");
        sessions.finish_connect(CONN, generation, Ok(()));
        assert!(sessions.connected_since(CONN).is_some());
        assert!(sessions.mark_lost(CONN));
        assert!(sessions.connected_since(CONN).is_none(), "a lost session has no time");
        let generation = sessions.begin_connect(CONN).expect("reconnect");
        sessions.finish_connect(CONN, generation, Err("refused".into()));
        assert!(sessions.connected_since(CONN).is_none());
    }

    #[test]
    fn finish_connect_applies_only_to_connecting_sessions() {
        let mut sessions = ConnectionSessions::default();

        assert!(!sessions.finish_connect(CONN, 1, Ok(())), "never began");
        assert_eq!(sessions.status(CONN), ConnectionStatus::Disconnected);

        let generation = sessions.begin_connect(CONN).expect("connect should start");
        assert!(sessions.finish_connect(CONN, generation, Ok(())));
        assert_eq!(sessions.status(CONN), ConnectionStatus::Connected);
    }

    #[test]
    fn failures_allow_retry_and_are_redacted() {
        let mut sessions = ConnectionSessions::default();

        let generation = sessions.begin_connect(CONN).expect("connect should start");
        let applied = sessions.finish_connect(
            CONN,
            generation,
            Err("could not connect: postgres://user:secret@host/db refused".into()),
        );
        assert!(applied);

        let status = sessions.status(CONN);
        let ConnectionStatus::Failed(message) = status else {
            panic!("expected failure, got {status:?}");
        };
        assert!(!message.contains("secret"), "password redacted: {message}");
        assert!(
            !message.contains("postgres://user"),
            "uri redacted: {message}"
        );
        assert!(
            sessions.begin_connect(CONN).is_some(),
            "failure allows retry"
        );
    }

    #[test]
    fn mark_lost_fails_only_connected_sessions() {
        let mut sessions = ConnectionSessions::default();
        assert!(!sessions.mark_lost(CONN), "never connected");
        let generation = sessions.begin_connect(CONN).expect("connect should start");
        assert!(!sessions.mark_lost(CONN), "connecting is untouched");
        sessions.finish_connect(CONN, generation, Ok(()));

        assert!(sessions.mark_lost(CONN));
        assert_eq!(
            sessions.status(CONN),
            ConnectionStatus::Failed(CONNECTION_LOST_REASON.into())
        );
        assert!(!sessions.mark_lost(CONN), "already lost");
        assert!(sessions.begin_connect(CONN).is_some(), "lost allows reconnect");
        assert!(!sessions.was_dropped(CONN));
    }

    /// Some drivers (and older builds) report a dropped socket as a plain `query.failed`: its
    /// words count, a server's refusal or a cancel does not.
    #[test]
    fn a_plain_failure_that_says_the_connection_dropped_is_a_lost_connection() {
        for lost in [
            "driver rejected the request: query.failed: connection closed",
            "Could not list: driver rejected the request: metadata.failed: Connection reset by peer (os error 54)",
            "driver rejected the request: query.failed: error communicating with database: Broken pipe (os error 32)",
            "driver rejected the request: query.failed: unexpected EOF",
            "driver rejected the request: query.failed: io error: os error 104",
            "driver rejected the request: query.failed: Kind: Server selection timeout: No available servers.",
            "driver rejected the request: metadata.failed: No route to host (os error 65)",
            "driver rejected the request: query.failed: Kind: Connection to h:27017 interrupted due to server monitor timeout, labels: {}",
            "driver rejected the request: query.failed: Kind: I/O error: timed out, labels: {}",
        ] {
            assert!(is_connection_lost_error(lost), "{lost}");
        }
        // What each driver was heard to say when its server went away under a live session (`engine-driver-conformance`, test `cut`).
        for (lost, cause) in [
            ("navigator.failed: Postgres connect failed: error connecting to server", Loss::Closed),
            ("query.not_connected: the server did not react to the cancel; the connection was dropped, reconnect", Loss::NoAnswer),
            ("navigator.failed: metadata connect failed: Input/output error: Input/output error: Connection refused (os error 111)", Loss::Refused),
            ("query.failed: cannot reach ClickHouse: io: Connection refused (os error 111)", Loss::Refused),
            ("query.failed: cannot reach ClickHouse: io: Peer disconnected", Loss::Closed),
            ("connect.io: cannot connect to 127.0.0.1:9092: Connection refused (os error 111)", Loss::Refused),
            ("navigator.failed: metadata SQL Server connect failed: An error occurred during the attempt of performing I/O: Connection refused (os error 111)", Loss::Refused),
            ("query.not_connected: the server did not acknowledge the cancel (timed out); the connection was dropped, reconnect", Loss::NoAnswer),
            ("navigator.failed: cannot reach Trino: io: Connection refused (os error 111)", Loss::Refused),
            ("query.failed: cannot reach DynamoDB: io: Connection refused (os error 111)", Loss::Refused),
            ("query.failed: cannot reach the server: io: Connection refused (os error 111)", Loss::Refused),
            ("navigator.failed: metadata Oracle connect failed: stream operation failed", Loss::Closed),
            ("navigator.failed: metadata Db2 connect failed: network error: Connection refused (os error 111)", Loss::Refused),
            ("navigator.failed: metadata Db2 connect failed: the server did not answer in time", Loss::NoAnswer),
            ("query.not_connected: the connection to the server was lost: the server closed the connection", Loss::Closed),
            ("query.failed: Redis command failed: broken pipe", Loss::Closed),
            ("navigator.failed: metadata Firebird connect failed: network error: the connect and login did not finish within 14 s", Loss::NoAnswer),
            ("navigator.failed: metadata connect failed: failed to lookup address information: nodename nor servname provided", Loss::UnknownHost),
        ] {
            let text = format!("driver rejected the request: {lost}");
            assert!(is_connection_lost_error(&text), "{lost}");
            assert_eq!(loss_of(&text), cause, "{lost}");
        }
        // The connection of a live session is refused for a reason of its own, or the server speaks of another server.
        for kept in [
            "navigator.failed: metadata connect failed: Access denied for user 'app'",
            "navigator.failed: metadata connect failed: Too many connections",
            "query.failed: could not connect to server \"other\": Connection refused",
        ] {
            assert!(!is_connection_lost_error(&format!("driver rejected the request: {kept}")), "{kept}");
        }
        for (text, unanswered) in [
            ("navigator.failed: navigator request timed out", true),
            ("operation.timeout: Redis did not answer within 60s", true),
            ("operation.timeout: JetStream: no answer in time", true),
            ("query.timeout: Request execution exceeded a client timeout of 30000ms", true),
            ("connect.failed: connection timed out", false),
            ("query.failed: syntax error", false),
        ] {
            assert_eq!(is_unanswered_error(&format!("driver rejected the request: {text}")), unanswered, "{text}");
        }
        for kept in [
            "driver rejected the request: query.failed: syntax error at or near \"selec\"",
            "driver rejected the request: query.failed: relation \"orders\" does not exist",
            "driver rejected the request: query.cancelled: connection closed by the user",
            "driver rejected the request: connect.failed: Connection refused (os error 61)",
            "driver rejected the request: connect.failed: Kind: Server selection timeout: No available servers.",
            "plain text that mentions a connection closed but is not a driver rejection",
        ] {
            assert!(!is_connection_lost_error(kept), "{kept}");
        }
        assert!(is_connection_lost_rejection("query.failed", "Connection is closed"));
        assert!(!is_connection_lost_rejection("query.interrupted", "connection closed"));
    }

    #[test]
    fn not_connected_driver_codes_are_detected_even_when_wrapped() {
        for text in [
            "driver rejected the request: query.not_connected: gone",
            "driver rejected the request: session.not_connected: gone",
            "Could not list: driver rejected the request: session.not_connected: gone",
        ] {
            assert!(is_connection_lost_error(text), "{text}");
        }
        for text in [
            "driver rejected the request: query.cancelled: stopped",
            "driver rejected the request: query.not_pageable: needs sort",
            "connection refused",
            "session.not_connected: no prefix",
        ] {
            assert!(!is_connection_lost_error(text), "{text}");
        }
    }

    #[test]
    fn a_wake_marks_live_sessions_stale_until_they_reconnect() {
        let mut sessions = ConnectionSessions::default();
        let generation = sessions.begin_connect("a").expect("connect should start");
        sessions.finish_connect("a", generation, Ok(()));
        sessions.begin_connect("b");

        assert_eq!(sessions.mark_all_stale(), 1, "only the live session");
        assert!(sessions.is_stale("a"));
        assert!(!sessions.is_stale("b"), "a connect under way is fresh");
        assert!(sessions.is_connected("a"), "stale is not lost: nothing changes on screen");

        assert!(sessions.mark_lost("a"));
        assert!(!sessions.is_stale("a"), "lost replaces stale");
        let generation = sessions.begin_connect("a").expect("lost allows reconnect");
        sessions.finish_connect("a", generation, Ok(()));
        assert!(!sessions.is_stale("a"), "a fresh session is not stale");

        sessions.mark_all_stale();
        sessions.disconnect("a");
        assert!(!sessions.is_stale("a"));
    }

    #[test]
    fn disconnect_reports_a_live_session_once() {
        let mut sessions = ConnectionSessions::default();
        let generation = sessions.begin_connect(CONN).expect("connect should start");
        sessions.finish_connect(CONN, generation, Ok(()));

        assert!(!sessions.was_dropped(CONN));
        assert!(sessions.disconnect(CONN));
        assert!(sessions.was_dropped(CONN), "a live session that was disconnected");
        assert!(!sessions.disconnect(CONN));
        assert_eq!(sessions.status(CONN), ConnectionStatus::Disconnected);
    }

    #[test]
    fn connected_lists_every_live_session() {
        let mut sessions = ConnectionSessions::default();
        let a_generation = sessions.begin_connect("a").expect("connect should start");
        sessions.finish_connect("a", a_generation, Ok(()));
        let b_generation = sessions.begin_connect("b").expect("connect should start");
        sessions.finish_connect("b", b_generation, Ok(()));
        sessions.begin_connect("c");

        let mut ids: Vec<_> = sessions.connected().collect();
        ids.sort();
        assert_eq!(ids, vec!["a", "b"]);
        assert!(
            sessions.status_keys().contains(&"c".to_string()),
            "refresh must cancel pending connections too"
        );
    }

    #[test]
    fn stale_connect_completion_cannot_replace_a_newer_attempt() {
        let mut sessions = ConnectionSessions::default();

        let first_attempt = sessions
            .begin_connect(CONN)
            .expect("first attempt should start");
        sessions.disconnect(CONN);
        let second_attempt = sessions
            .begin_connect(CONN)
            .expect("second attempt should start");

        assert_ne!(first_attempt, second_attempt);
        assert!(!sessions.finish_connect(CONN, first_attempt, Ok(())));
        assert_eq!(sessions.status(CONN), ConnectionStatus::Connecting);
        assert!(sessions.finish_connect(CONN, second_attempt, Ok(())));
        assert_eq!(sessions.status(CONN), ConnectionStatus::Connected);
    }
}
