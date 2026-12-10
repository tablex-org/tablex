//! The connection URI:
//!
//! `firebird://user[:password]@host[:port]/<database>[?charset=..&role=..&wire_crypt=..&connect_timeout=..]`
//!
//! `<database>` is what follows the first `/` after the host, percent-decoded: an alias
//! (`firebird://u@h/employee`), a path relative to the server's root, or an absolute path with a
//! second `/` (`firebird://u@h//var/lib/firebird/data/app.fdb`, or `/%2Fvar%2Flib%2F..`). A Windows
//! path is written with `%5C` or `/` (`firebird://u@h/C:%5Cdata%5Capp.fdb`, `firebird://u@h/C:/data/app.fdb`).
//! The parts are read by hand, so a name with `?`, `#`, `%` or `\` is written with `%3F`, `%23`,
//! `%25` and `%5C` and comes back as it was (the tests write names that way with `database_path`).
//!
//! | parameter | meaning |
//! |---|---|
//! | `charset` | the connection's character set (default `UTF8`): `UTF8`, `NONE`, `ASCII`, `WIN1250` to `WIN1258`, `ISO8859_1` to `ISO8859_7` and `ISO8859_13`, `KOI8R`, `KOI8U`, `EUCJ_0208`, `BIG_5` |
//! | `role` | `SQL ROLE` of the attachment |
//! | `wire_crypt` | what the client asks of wire encryption: `required`, `enabled` (the default) or `disabled`; the server refuses a pair that cannot agree. Encryption is Arc4 (no ChaCha). `disabled`, like a server with `WireCrypt = Disabled`, needs Firebird 4 or later: Firebird 3 refuses that login |
//! | `connect_timeout` | seconds for the connect and the login (default 15) |
//!
//! Anything else is refused with `connect.bad_request` instead of being ignored. There is no
//! embedded mode: a host is always needed. Firebird 3.0 or later (wire protocol 13); `Legacy_Auth` is
//! not spoken.

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use rsfbclient::{Charset, WireCrypt};
use std::str::FromStr;
use std::time::Duration;

pub(crate) const DEFAULT_PORT: u16 = 3050;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(crate) struct Config {
    pub host: String,
    pub port: u16,
    /// An alias or a path, as the server is asked for it.
    pub database: String,
    pub user: String,
    pub password: String,
    pub charset: Charset,
    pub role: Option<String>,
    pub wire_crypt: WireCrypt,
    pub connect_timeout: Duration,
}

// Never prints the password.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

fn bad(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.bad_request", message)
}

fn decode(text: &str) -> String {
    percent_decode_str(text).decode_utf8_lossy().into_owned()
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        let rest = match uri.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("firebird") => rest,
            Some(_) => return Err(bad("the scheme must be firebird://")),
            None => return Err(bad("Firebird URI could not be parsed")),
        };
        let rest = rest.split('#').next().unwrap_or_default();
        let (before_query, query) = match rest.split_once('?') {
            Some((before, query)) => (before, query),
            None => (rest, ""),
        };
        let (authority, database) = before_query
            .split_once('/')
            .ok_or_else(|| bad("the Firebird URI names no database (`firebird://user@host:3050/alias`)"))?;
        let (userinfo, host_port) = match authority.rsplit_once('@') {
            Some((userinfo, host_port)) => (userinfo, host_port),
            None => ("", authority),
        };
        let (user, password) = match userinfo.split_once(':') {
            Some((user, password)) => (decode(user), decode(password)),
            None => (decode(userinfo), String::new()),
        };
        let (host, port) = split_host_port(host_port)?;
        let mut config = Self {
            host,
            port,
            database: decode(database),
            user,
            password,
            charset: rsfbclient::charset::UTF_8,
            role: None,
            wire_crypt: WireCrypt::Enabled,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        };
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let (name, value) = (decode(name), decode(value));
            let some = |value: &str| Some(value.to_owned()).filter(|text| !text.is_empty());
            match name.to_ascii_lowercase().replace('_', "").as_str() {
                "charset" => {
                    config.charset = Charset::from_str(&value)
                        .map_err(|_| bad(format!("unknown charset `{value}` (UTF8, NONE, WIN1252, ISO8859_1, ...)")))?;
                }
                "role" => config.role = some(&value),
                "wirecrypt" => {
                    config.wire_crypt = match value.to_ascii_lowercase().as_str() {
                        "" | "enabled" => WireCrypt::Enabled,
                        "required" => WireCrypt::Required,
                        "disabled" => WireCrypt::Disabled,
                        other => return Err(bad(format!("`wire_crypt` must be required, enabled or disabled, not `{other}`"))),
                    }
                }
                "connecttimeout" | "logintimeout" => {
                    let seconds = value
                        .parse::<u64>()
                        .ok()
                        .filter(|seconds| (1..=600).contains(seconds))
                        .ok_or_else(|| bad("the timeout must be 1 to 600 seconds"))?;
                    config.connect_timeout = Duration::from_secs(seconds);
                }
                other => return Err(bad(format!("unknown Firebird URI parameter `{other}`"))),
            }
        }
        if config.host.is_empty() {
            return Err(bad("the Firebird URI has no host (there is no embedded mode)"));
        }
        if config.database.is_empty() {
            return Err(bad("the Firebird URI names no database (`firebird://user@host:3050/alias`)"));
        }
        if config.user.is_empty() {
            return Err(bad("the Firebird URI has no user"));
        }
        Ok(config)
    }

    /// The same settings with another user and password, for a second attachment.
    pub(crate) fn builder(&self) -> rsfbclient::PureRustConnectionBuilder {
        let mut builder = rsfbclient::builder_pure_rust();
        builder
            .host(self.host.clone())
            .port(self.port)
            .db_name(self.database.clone())
            .user(self.user.clone())
            .pass(self.password.clone())
            .charset(self.charset.clone())
            .wire_crypt(self.wire_crypt)
            .connect_timeout(self.connect_timeout);
        if let Some(role) = &self.role {
            builder.role(role.clone());
        }
        builder
    }
}

/// `host`, `[::1]` or `host:port`.
fn split_host_port(text: &str) -> Result<(String, u16), BackendError> {
    let port = |text: &str| {
        text.parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| bad(format!("`{text}` is not a port")))
    };
    if let Some(rest) = text.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or_else(|| bad("a `[` without its `]` in the host"))?;
        return Ok(match after.strip_prefix(':') {
            Some(text) => (host.to_owned(), port(text)?),
            None if after.is_empty() => (host.to_owned(), DEFAULT_PORT),
            None => return Err(bad("text after the `]` of the host")),
        });
    }
    Ok(match text.rsplit_once(':') {
        Some((host, text)) => (decode(host), port(text)?),
        None => (decode(text), DEFAULT_PORT),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};

    /// What a database name must have encoded to survive the URI's own separators.
    const DATABASE_SET: &AsciiSet =
        &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'%').add(b'<').add(b'>').add(b'?').add(b'\\').add(b'`').add(b'{').add(b'}');

    /// The part of a URI that names `database` (the text after `host:port/`): a leading `/` of an absolute
    /// path is kept, so the path comes back through [`Config::parse`] unchanged.
    fn database_path(database: &str) -> String {
        utf8_percent_encode(database, DATABASE_SET).to_string()
    }

    fn parse(uri: &str) -> Config {
        Config::parse(uri).expect("parses")
    }

    fn refused(uri: &str) -> String {
        Config::parse(uri).expect_err("refused").message
    }

    #[test]
    fn a_uri_has_the_default_port_charset_and_timeout() {
        let config = parse("firebird://sysdba@db.example.test/employee");
        assert_eq!((config.host.as_str(), config.port, config.database.as_str()), ("db.example.test", 3050, "employee"));
        assert_eq!((config.user.as_str(), config.password.as_str()), ("sysdba", ""));
        assert_eq!(config.charset.on_firebird, "UTF8");
        assert_eq!(config.connect_timeout, Duration::from_secs(15));
        assert_eq!(config.wire_crypt, WireCrypt::Enabled);
        assert!(config.role.is_none());
    }

    #[test]
    fn options_and_credentials() {
        let config = parse("firebird://u%40x:p%3Aw%2Fd@[::1]:3055/app?charset=win1252&role=REPORTS&wire_crypt=required&connect_timeout=5");
        assert_eq!((config.user.as_str(), config.password.as_str()), ("u@x", "p:w/d"));
        assert_eq!((config.host.as_str(), config.port), ("::1", 3055));
        assert_eq!(config.charset.on_firebird, "WIN1252");
        assert_eq!(config.role.as_deref(), Some("REPORTS"));
        assert_eq!(config.wire_crypt, WireCrypt::Required);
        assert_eq!(config.connect_timeout, Duration::from_secs(5));
        assert_eq!(parse("firebird://u@h/d?wire_crypt=disabled").wire_crypt, WireCrypt::Disabled);
        assert_eq!(parse("firebird://u@h/d?charset=none").charset.on_firebird, "NONE");
        // A password that holds an `@` and a `:`.
        let config = parse("firebird://u:a%40b%3Ac@h/d");
        assert_eq!(config.password, "a@b:c");
    }

    #[test]
    fn a_database_name_round_trips_through_the_uri() {
        for name in [
            "employee",
            "/var/lib/firebird/data/app.fdb",
            r"C:\Data\My App\app.fdb",
            "C:/data/app.fdb",
            "d:\\x?y#z%w.fdb",
            "/data/\u{e9}t\u{e9}.fdb",
        ] {
            let uri = format!("firebird://u@h:3050/{}", database_path(name));
            assert_eq!(parse(&uri).database, name, "{uri}");
        }
        assert_eq!(parse("firebird://u@h//var/lib/x.fdb").database, "/var/lib/x.fdb");
        assert_eq!(parse("firebird://u@h/%2Fvar%2Flib%2Fx.fdb").database, "/var/lib/x.fdb");
        assert_eq!(parse("firebird://u@h/C:%5Cdata%5Cx.fdb").database, r"C:\data\x.fdb");
    }

    #[test]
    fn what_cannot_be_honoured_is_refused_not_ignored() {
        assert!(refused("firebird://u@h").contains("no database"));
        assert!(refused("firebird://u@h/").contains("no database"));
        assert!(refused("firebird://h/db").contains("no user"));
        assert!(refused("firebird://u@/db").contains("no host"));
        assert!(refused("firebird://u@h/db?bogus=1").contains("unknown"));
        assert!(refused("postgres://u@h/db").contains("scheme"));
        assert!(refused("firebird://u@h/db?wire_crypt=maybe").contains("required, enabled or disabled"));
        assert!(refused("firebird://u@h/db?connect_timeout=0").contains("timeout"));
        assert!(refused("firebird://u@h/db?charset=klingon").contains("charset"));
        assert!(refused("firebird://u@h:99999/db").contains("port"));
        assert!(refused("not a uri").contains("could not be parsed"));
    }

    #[test]
    fn debug_never_shows_the_password() {
        let text = format!("{:?}", parse("firebird://u:hunter2@h/db"));
        assert!(!text.contains("hunter2"), "{text}");
    }
}
