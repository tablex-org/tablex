//! The connection URI:
//!
//! `oracle://user:password@host[:port]/service_name[?tls=..&ca_cert=..&..]`
//!
//! | parameter | meaning |
//! |---|---|
//! | `sid` | connect to this SID instead of a service name (`oracle://u:p@host/?sid=ORCL`) |
//! | `connect_string` | a full Easy Connect string or a `(DESCRIPTION=...)` descriptor used as it is; the host, port and path of the URI are then not used (a URI needs a host: write any) |
//! | `tls` | `true` connects over TCPS (give the listener's TCPS port) and checks the server certificate against the public roots, `ca_cert` and `wallet` |
//! | `ca_cert` | PEM file with the CA that signed the server certificate (a private CA, a self-signed server) |
//! | `wallet` | an Oracle wallet directory with `ewallet.pem`, or a PEM file; `wallet_password` unlocks an encrypted key |
//! | `role` | `sysdba` or `sysoper` |
//! | `application` | shown as the session's module (default `tablex`) |
//! | `connect_timeout` | seconds for the connect and the login (default 15) |
//!
//! Anything else is refused with `connect.bad_request` instead of being ignored.

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use std::time::Duration;
use url::Url;

pub(crate) const DEFAULT_PORT: u16 = 1521;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(crate) struct Config {
    pub host: String,
    pub port: u16,
    pub service: Option<String>,
    pub sid: Option<String>,
    pub connect_string: Option<String>,
    pub user: String,
    pub password: String,
    pub tls: bool,
    pub ca_cert: Option<String>,
    pub wallet: Option<String>,
    pub wallet_password: Option<String>,
    pub role: Option<Role>,
    pub application: String,
    pub connect_timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Sysdba,
    Sysoper,
}

// Never prints the password.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("service", &self.service)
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

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        let url = Url::parse(uri).map_err(|_| bad("Oracle URI could not be parsed"))?;
        if url.scheme() != "oracle" {
            return Err(bad("the scheme must be oracle://"));
        }
        let host = url
            .host_str()
            .map(|host| host.trim_start_matches('[').trim_end_matches(']'))
            .unwrap_or_default()
            .to_owned();
        let service = url
            .path_segments()
            .and_then(|mut segments| segments.next())
            .map(decode)
            .filter(|name| !name.is_empty());
        let mut config = Self {
            host,
            port: url.port().unwrap_or(DEFAULT_PORT),
            service,
            sid: None,
            connect_string: None,
            user: decode(url.username()),
            password: url.password().map(decode).unwrap_or_default(),
            tls: false,
            ca_cert: None,
            wallet: None,
            wallet_password: None,
            role: None,
            application: "tablex".to_owned(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        };
        for (name, value) in url.query_pairs() {
            let value = value.as_ref();
            match name.to_ascii_lowercase().replace('_', "").as_str() {
                "sid" => config.sid = Some(value.to_owned()).filter(|sid| !sid.is_empty()),
                "connectstring" => {
                    config.connect_string = Some(value.to_owned()).filter(|text| !text.is_empty());
                }
                "tls" | "ssl" => config.tls = flag("tls", value)?,
                "cacert" => config.ca_cert = Some(value.to_owned()).filter(|path| !path.is_empty()),
                "wallet" => config.wallet = Some(value.to_owned()).filter(|path| !path.is_empty()),
                "walletpassword" => {
                    config.wallet_password = Some(value.to_owned()).filter(|text| !text.is_empty());
                }
                "role" => {
                    config.role = match value.to_ascii_lowercase().as_str() {
                        "" | "default" => None,
                        "sysdba" => Some(Role::Sysdba),
                        "sysoper" => Some(Role::Sysoper),
                        _ => return Err(bad("`role` must be sysdba or sysoper")),
                    }
                }
                "application" | "applicationname" => config.application = value.to_owned(),
                "connecttimeout" | "logintimeout" => {
                    let seconds = value
                        .parse::<u64>()
                        .ok()
                        .filter(|seconds| (1..=600).contains(seconds))
                        .ok_or_else(|| bad("the timeout must be 1 to 600 seconds"))?;
                    config.connect_timeout = Duration::from_secs(seconds);
                }
                other => return Err(bad(format!("unknown Oracle URI parameter `{other}`"))),
            }
        }
        if config.connect_string.is_none() {
            if config.host.is_empty() {
                return Err(bad("the Oracle URI has no host"));
            }
            if config.service.is_none() && config.sid.is_none() {
                return Err(bad(
                    "the Oracle URI names no service (`oracle://user:password@host:1521/service`) and no `sid`",
                ));
            }
            if config.service.is_some() && config.sid.is_some() {
                return Err(bad("name either a service (the path) or a `sid`, not both"));
            }
        }
        if config.user.is_empty() {
            return Err(bad("the Oracle URI has no user"));
        }
        if config.wallet.is_some() && config.ca_cert.is_some() {
            return Err(bad(
                "use either `wallet` or `ca_cert`, not both: the client reads one location for the trusted certificates",
            ));
        }
        Ok(config)
    }

    /// The connect string handed to the client: the URI's own `connect_string`, an Easy Connect
    /// string for a service name, or a descriptor for a SID (Easy Connect has no SID form).
    pub(crate) fn connect_string(&self) -> String {
        if let Some(text) = &self.connect_string {
            return text.clone();
        }
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match (&self.service, &self.sid) {
            (Some(service), _) => {
                format!("{}{host}:{}/{service}", if self.tls { "tcps://" } else { "" }, self.port)
            }
            (None, sid) => format!(
                "(DESCRIPTION=(ADDRESS=(PROTOCOL={})(HOST={})(PORT={}))(CONNECT_DATA=(SID={})))",
                if self.tls { "tcps" } else { "tcp" },
                self.host,
                self.port,
                sid.as_deref().unwrap_or_default()
            ),
        }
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
    fn a_service_uri_becomes_an_easy_connect_string() {
        let config = parse("oracle://scott:tiger@db.example.test/ORCLPDB1");
        assert_eq!(config.port, 1521);
        assert_eq!((config.user.as_str(), config.password.as_str()), ("scott", "tiger"));
        assert_eq!(config.connect_string(), "db.example.test:1521/ORCLPDB1");
        assert_eq!(config.application, "tablex");
        assert_eq!(config.connect_timeout, Duration::from_secs(15));
    }

    #[test]
    fn tls_a_sid_and_a_full_descriptor() {
        let tls = parse("oracle://u:p@h:2484/svc?tls=true&ca_cert=/ca.pem&role=sysdba&connect_timeout=5");
        assert_eq!(tls.connect_string(), "tcps://h:2484/svc");
        assert_eq!((tls.ca_cert.as_deref(), tls.role), (Some("/ca.pem"), Some(Role::Sysdba)));
        assert_eq!(tls.connect_timeout, Duration::from_secs(5));
        let sid = parse("oracle://u:p@h:1522/?sid=XE");
        assert_eq!(
            sid.connect_string(),
            "(DESCRIPTION=(ADDRESS=(PROTOCOL=tcp)(HOST=h)(PORT=1522))(CONNECT_DATA=(SID=XE)))"
        );
        let own = parse("oracle://u:p@h/?connect_string=%28DESCRIPTION%3D%28X%29%29");
        assert_eq!(own.connect_string(), "(DESCRIPTION=(X))");
        let v6 = parse("oracle://u:p@[::1]:1521/svc");
        assert_eq!(v6.connect_string(), "[::1]:1521/svc");
    }

    #[test]
    fn credentials_are_percent_decoded() {
        let config = parse("oracle://us%40er:p%3Aw%2Fd@h/s");
        assert_eq!((config.user.as_str(), config.password.as_str()), ("us@er", "p:w/d"));
    }

    #[test]
    fn what_cannot_be_honoured_is_refused_not_ignored() {
        assert!(refused("oracle://u:p@h").contains("no service"));
        assert!(refused("oracle://u:p@h/s?sid=X").contains("not both"));
        assert!(refused("oracle://h/s").contains("no user"));
        assert!(refused("oracle://u@h/s?bogus=1").contains("unknown"));
        assert!(refused("postgres://u@h/s").contains("scheme"));
        assert!(refused("oracle://u@h/s?tls=maybe").contains("true or false"));
        assert!(refused("oracle://u@h/s?connect_timeout=0").contains("timeout"));
        assert!(refused("oracle://u@h/s?role=root").contains("sysdba"));
        assert!(refused("oracle://u@h/s?wallet=/w&ca_cert=/ca.pem").contains("not both"));
        assert!(Config::parse("oracle://u@h/s?wallet=/w").is_ok());
    }

    #[test]
    fn the_wallet_password_the_app_adds_at_connect_time_is_read_as_it_was_encoded() {
        // The app form-encodes the saved wallet password into the connect URI (`walletpassword=`).
        let config = parse("oracle://u:p@h:2484/s?tls=true&wallet=/w&walletpassword=a%26b%3Dc+d%25%C3%A9%2B");
        assert_eq!(config.wallet_password.as_deref(), Some("a&b=c d%é+"));
        assert_eq!(parse("oracle://u:p@h/s?wallet=/w&wallet_password=x").wallet_password.as_deref(), Some("x"));
        assert_eq!(parse("oracle://u:p@h/s?wallet=/w").wallet_password, None);
    }

    #[test]
    fn debug_never_shows_the_password() {
        let config = parse("oracle://u:hunter2@h/s?wallet=/w&walletpassword=sesame");
        let text = format!("{config:?}");
        assert!(!text.contains("hunter2") && !text.contains("sesame"), "{text}");
    }
}
