//! The connection URI:
//!
//! `db2://user:password@host[:port]/DATABASE[?tls=..&ca_cert=..&server_name=..&..]`
//!
//! | parameter | meaning |
//! |---|---|
//! | `tls` | `true` connects over TLS (give the server's SSL port) and checks the certificate against the system roots and `ca_cert` |
//! | `ca_cert` | PEM file with the CA that signed the server certificate (a private CA, a self-signed server) |
//! | `server_name` | the name the certificate must carry when it is not the host of the URI |
//! | `security` | how the user id and password travel: `auto` (the default: in the clear inside TLS; outside TLS always encrypted, SECMEC 9, and the login fails when the server offers no encryption: use `tls` or `plain`), `plain` (in the clear, SECMEC 3: use `tls`), `encrypted` (never in the clear) |
//! | `currentSchema` | `SET CURRENT SCHEMA` for the session (an unquoted name is folded to upper case, `"app"` keeps its case) |
//! | `connect_timeout` | seconds for the connect and the login (default 15) |
//!
//! Anything else is refused with `connect.bad_request` instead of being ignored.

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use std::time::Duration;
use url::Url;

pub(crate) const DEFAULT_PORT: u16 = 50000;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(crate) struct Config {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: String,
    pub tls: bool,
    pub ca_cert: Option<String>,
    pub server_name: Option<String>,
    pub current_schema: Option<String>,
    pub security: engine_drda::Security,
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

fn flag(name: &str, value: &str) -> Result<bool, BackendError> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Ok(true),
        "false" | "no" | "0" | "off" => Ok(false),
        _ => Err(bad(format!("`{name}` must be true or false, not `{value}`"))),
    }
}

/// The schema a `currentSchema` value names, by Db2's rule for identifiers: written in double quotes it is
/// taken as is (`""` is one `"`), otherwise it is folded to upper case.
fn schema_name(value: &str) -> String {
    match value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\"\"", "\""),
        None => value.to_uppercase(),
    }
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        let url = Url::parse(uri).map_err(|_| bad("Db2 URI could not be parsed"))?;
        if url.scheme() != "db2" {
            return Err(bad("the scheme must be db2://"));
        }
        let host = url
            .host_str()
            .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
            .unwrap_or_default()
            .to_owned();
        let database = url
            .path_segments()
            .and_then(|mut segments| segments.next())
            .map(decode)
            .unwrap_or_default();
        let mut config = Self {
            host,
            port: url.port().unwrap_or(DEFAULT_PORT),
            database,
            user: decode(url.username()),
            password: url.password().map(decode).unwrap_or_default(),
            tls: false,
            ca_cert: None,
            server_name: None,
            current_schema: None,
            security: engine_drda::Security::Auto,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        };
        for (name, value) in url.query_pairs() {
            let value = value.as_ref();
            let some = |value: &str| Some(value.to_owned()).filter(|text| !text.is_empty());
            match name.to_ascii_lowercase().replace('_', "").as_str() {
                "tls" | "ssl" => config.tls = flag("tls", value)?,
                "cacert" => config.ca_cert = some(value),
                "servername" => config.server_name = some(value),
                "currentschema" => config.current_schema = some(value).map(|name| schema_name(&name)),
                "security" => {
                    config.security = match value.to_ascii_lowercase().as_str() {
                        "" | "auto" => engine_drda::Security::Auto,
                        "plain" | "password" => engine_drda::Security::Plain,
                        "encrypted" => engine_drda::Security::Encrypted,
                        other => {
                            return Err(bad(format!(
                                "`security` must be auto, plain or encrypted, not `{other}`"
                            )))
                        }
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
                other => return Err(bad(format!("unknown Db2 URI parameter `{other}`"))),
            }
        }
        if config.host.is_empty() {
            return Err(bad("the Db2 URI has no host"));
        }
        if config.database.is_empty() {
            return Err(bad("the Db2 URI names no database (`db2://user:password@host:50000/DATABASE`)"));
        }
        if config.user.is_empty() {
            return Err(bad("the Db2 URI has no user"));
        }
        if !config.tls && (config.ca_cert.is_some() || config.server_name.is_some()) {
            return Err(bad("`ca_cert` and `server_name` need `tls=true`"));
        }
        Ok(config)
    }

    /// The settings of the DRDA client.
    pub(crate) fn drda(&self) -> engine_drda::Config {
        let mut config = engine_drda::Config::new(&self.host, self.port, &self.database, &self.user, &self.password);
        config.connect_timeout = self.connect_timeout;
        config.security = self.security;
        if self.tls {
            config.tls = Some(engine_drda::TlsConfig {
                ca_file: self.ca_cert.as_ref().map(Into::into),
                server_name: self.server_name.clone(),
            });
        }
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(uri: &str) -> Config {
        Config::parse(uri).expect("parses")
    }

    fn refused(uri: &str) -> String {
        Config::parse(uri).expect_err("refused").message
    }

    #[test]
    fn a_uri_has_the_default_port_and_timeout() {
        let config = parse("db2://db2inst1:secret@db.example.test/SAMPLE");
        assert_eq!((config.host.as_str(), config.port, config.database.as_str()), ("db.example.test", 50000, "SAMPLE"));
        assert_eq!((config.user.as_str(), config.password.as_str()), ("db2inst1", "secret"));
        assert_eq!(config.connect_timeout, Duration::from_secs(15));
        assert!(!config.tls && config.current_schema.is_none());
    }

    #[test]
    fn tls_schema_and_timeout_options() {
        let config = parse(
            "db2://u:p@h:50443/DB?tls=true&ca_cert=/ca.pem&server_name=db.internal&currentSchema=APP&connect_timeout=5&security=plain",
        );
        assert_eq!(config.port, 50443);
        let drda = config.drda();
        let tls = drda.tls.expect("tls");
        assert_eq!(tls.ca_file.as_deref(), Some(std::path::Path::new("/ca.pem")));
        assert_eq!(tls.server_name.as_deref(), Some("db.internal"));
        assert_eq!(config.current_schema.as_deref(), Some("APP"));
        assert_eq!(drda.connect_timeout, Duration::from_secs(5));
        assert_eq!(drda.security, engine_drda::Security::Plain);
        assert_eq!(parse("db2://u:p@h/DB").drda().security, engine_drda::Security::Auto);
        assert_eq!(parse("db2://u:p@h/DB?security=encrypted").drda().security, engine_drda::Security::Encrypted);
        assert!(parse("db2://u:p@[::1]/DB").drda().tls.is_none());
        assert_eq!(parse("db2://u:p@[::1]/DB").host, "::1");
    }

    #[test]
    fn the_current_schema_follows_the_identifier_rule() {
        let schema = |option: &str| parse(&format!("db2://u:p@h/DB?currentSchema={option}")).current_schema;
        assert_eq!(schema("app").as_deref(), Some("APP"));
        assert_eq!(schema("App").as_deref(), Some("APP"));
        assert_eq!(schema("%22app%22").as_deref(), Some("app"));
        assert_eq!(schema("%22a%22%22b%22").as_deref(), Some("a\"b"));
        assert_eq!(schema(""), None);
    }

    #[test]
    fn credentials_are_percent_decoded() {
        let config = parse("db2://us%40er:p%3Aw%2Fd@h/DB");
        assert_eq!((config.user.as_str(), config.password.as_str()), ("us@er", "p:w/d"));
    }

    #[test]
    fn what_cannot_be_honoured_is_refused_not_ignored() {
        assert!(refused("db2://u:p@h").contains("no database"));
        assert!(refused("db2://h/DB").contains("no user"));
        assert!(refused("db2://u@h/DB?bogus=1").contains("unknown"));
        assert!(refused("postgres://u@h/DB").contains("scheme"));
        assert!(refused("db2://u@h/DB?tls=maybe").contains("true or false"));
        assert!(refused("db2://u@h/DB?connect_timeout=0").contains("timeout"));
        assert!(refused("db2://u@h/DB?security=kerberos").contains("security"));
        assert!(refused("db2://u@h/DB?ca_cert=/ca.pem").contains("tls=true"));
    }

    #[test]
    fn debug_never_shows_the_password() {
        let text = format!("{:?}", parse("db2://u:hunter2@h/DB"));
        assert!(!text.contains("hunter2"), "{text}");
    }
}
