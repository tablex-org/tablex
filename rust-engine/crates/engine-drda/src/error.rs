//! Errors of the DRDA client: transport, protocol, authentication, DDM reply messages and SQL errors.

use std::fmt;
use std::io;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// The settings are unusable (bad port, missing host, unreadable CA file).
    Config(String),
    /// A socket error (connect, read, write).
    Io(io::Error),
    /// The TLS handshake or the certificate check failed.
    Tls(String),
    /// A read or write did not finish within the configured time.
    Timeout,
    /// The statement was aborted by a [`Canceller`](crate::Canceller) (SQLSTATE 57014, SQLCODE -952). The
    /// connection is still usable.
    Cancelled(Box<SqlError>),
    /// The interrupt flag was raised while waiting for the server.
    Interrupted,
    /// The server closed the connection.
    Closed,
    /// The bytes do not follow the protocol, or the server answered something unexpected.
    Protocol(String),
    /// The server refused the user id or password (SECCHKCD).
    Auth(AuthError),
    /// The database name is unknown to the server (RDBNFNRM).
    DatabaseNotFound(String),
    /// The server offers none of the security mechanisms `Security::Auto` may use (ACCSECRD lists them): none
    /// this client implements, or, outside TLS, no encrypted one.
    UnsupportedSecurity(Vec<u16>),
    /// `Config::security` asks for a way to send the credentials that the server does not offer.
    SecurityMismatch { wanted: crate::Security, offered: Vec<u16> },
    /// A DDM reply message other than the ones above (SYNTAXRM, PRCCNVRM, CMDNSPRM, ...).
    Reply(ReplyError),
    /// An SQL error or a failed statement: the SQLCARD of the reply.
    Sql(Box<SqlError>),
    /// A bound value that cannot be sent (not a date, too many digits) or a wrong number of values.
    Param(String),
    /// The connection was used after an error that left it unusable, or after `close`.
    Broken(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError {
    /// SECCHKCD value (0x0F password invalid, 0x13 user invalid, 0x0E password expired, ...).
    pub code: u8,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyError {
    /// Code point of the reply message.
    pub codepoint: u16,
    /// Its architected name (`SYNTAXRM`, `PRCCNVRM`, ...) or `RM x1234` when unknown.
    pub name: String,
    /// SVRCOD, when the message carries one.
    pub severity: Option<u16>,
    /// The code of the parameter that explains the failure (SYNERRCD, PRCCNVCD, ...), by name.
    pub detail: Option<(&'static str, u16)>,
    /// The code point of the parameter or object the message is about (CODPNTDR), when present.
    pub about: Option<u16>,
}

/// The SQLCARD of a failed (or warning) statement. Db2 sends no message text: the tokens in SQLERRMC
/// are what the application formats into the message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SqlError {
    pub sqlcode: i32,
    pub sqlstate: String,
    /// SQLERRMC split at its 0xFF separators.
    pub tokens: Vec<String>,
    /// SQLERRP, the name of the server module that raised it.
    pub sqlerrp: String,
    /// SQLERRD1..6.
    pub sqlerrd: [i32; 6],
    /// SQLWARN0..SQLWARNA as the characters the server sent (` ` or `W` and so on).
    pub sqlwarn: String,
}

impl SqlError {
    /// `SQL0204N`, `SQL0100W`: the message id Db2 documents for a SQLCODE.
    pub fn message_id(&self) -> String {
        let suffix = if self.sqlcode < 0 { 'N' } else { 'W' };
        format!("SQL{:04}{}", self.sqlcode.unsigned_abs(), suffix)
    }
}

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} SQLSTATE={}", self.message_id(), self.sqlstate)?;
        if !self.tokens.is_empty() {
            write!(f, ": {}", self.tokens.join(", "))?;
        }
        Ok(())
    }
}

impl fmt::Display for ReplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)?;
        if let Some(severity) = self.severity {
            write!(f, " (severity {severity})")?;
        }
        if let Some((name, value)) = self.detail {
            write!(f, " {name}=x{value:02X}")?;
        }
        if let Some(cp) = self.about {
            write!(f, " about x{cp:04X}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(m) => write!(f, "invalid connection settings: {m}"),
            Error::Io(e) => write!(f, "network error: {e}"),
            Error::Tls(m) => write!(f, "TLS error: {m}"),
            Error::Timeout => write!(f, "the server did not answer in time"),
            Error::Cancelled(e) => write!(f, "statement cancelled ({e})"),
            Error::Interrupted => write!(f, "interrupted"),
            Error::Closed => write!(f, "the server closed the connection"),
            Error::Protocol(m) => write!(f, "DRDA protocol error: {m}"),
            Error::Auth(a) => write!(f, "authentication failed: {} (SECCHKCD x{:02X})", a.reason, a.code),
            Error::DatabaseNotFound(name) => write!(f, "database {name} not found on the server (RDBNFNRM)"),
            Error::UnsupportedSecurity(list) => {
                let list: Vec<String> = list.iter().map(|m| m.to_string()).collect();
                write!(f, "the server does not offer encrypted authentication (security mechanisms offered: {}), and without TLS the password is not sent in the clear unless asked: use TLS (tls=true) or set security=plain", list.join(", "))
            }
            Error::SecurityMismatch { wanted, offered } => {
                let list: Vec<String> = offered.iter().map(|m| m.to_string()).collect();
                let offers = list.join(", ");
                match wanted {
                    crate::Security::Plain => write!(f, "the server requires encrypted authentication (it offers security mechanisms {offers}), but the security setting is Plain: use Auto or Encrypted"),
                    crate::Security::Encrypted => write!(f, "the server does not offer encrypted authentication (it offers security mechanisms {offers}), and the security setting is Encrypted: use Auto or Plain (on TLS) to send the credentials unencrypted"),
                    crate::Security::Auto => write!(f, "the server offers no security mechanism this client can use ({offers})"),
                }
            }
            Error::Reply(r) => write!(f, "the server rejected the request: {r}"),
            Error::Sql(e) => write!(f, "{e}"),
            Error::Param(m) => write!(f, "invalid parameter: {m}"),
            Error::Broken(why) => write!(f, "the connection cannot be used: {why}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl Error {
    /// The error of a failed statement's SQLCARD: `Cancelled` for SQLSTATE 57014, `Sql` otherwise.
    pub(crate) fn from_sqlca(ca: crate::sqlca::Sqlca) -> Error {
        let cancelled = ca.sqlstate == "57014";
        let e = Box::new(ca.into_error());
        if cancelled {
            Error::Cancelled(e)
        } else {
            Error::Sql(e)
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub(crate) fn protocol(msg: impl Into<String>) -> Error {
    Error::Protocol(msg.into())
}

/// Why SECCHKCD refused the credentials.
pub(crate) fn secchk_reason(code: u8) -> &'static str {
    match code {
        0x01 => "security mechanism not supported",
        0x0E => "password expired",
        0x0F => "user id or password invalid",
        0x10 => "password missing",
        0x12 => "user id missing",
        0x13 => "user id invalid",
        0x14 => "user id revoked",
        0x15 => "new password invalid",
        0x08..=0x0A => "local security service refused the credentials",
        _ => "the server refused the credentials",
    }
}
