//! Connection URI.
//!
//! `spanner://PROJECT/INSTANCE/DATABASE[?credentials=PATH&endpoint=URL]`
//!
//! * One connection is one database. A project id with a `:` (`example.com:app`) is written `%3A`.
//! * `credentials` is the path of a service account key or an `authorized_user` file. Without it, and
//!   only for an https host under `googleapis.com`: `GOOGLE_APPLICATION_CREDENTIALS`, then gcloud's application default credentials
//!   (`CLOUDSDK_CONFIG`, else `~/.config/gcloud`, on Windows `%APPDATA%\gcloud`). No key material goes
//!   in the URI.
//! * `endpoint` is `https://spanner.googleapis.com` unless given. Plain `http` only to this computer
//!   (loopback): without `credentials` that is the emulator, which gets no `Authorization` header and no
//!   file is read; with `credentials` the token is sent.
//!
//! Query values are form-encoded as the other drivers read them: write a `+` of a path as `%2B`.

use engine_driver_kit::BackendError;
use percent_encoding::percent_decode_str;
use std::net::IpAddr;
use std::path::PathBuf;
use url::Url;

/// The environment, as a function: the tests give one of their own.
pub(crate) type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

pub(crate) const DEFAULT_ENDPOINT: &str = "https://spanner.googleapis.com";
/// gcloud's application default credentials, in its configuration directory.
const WELL_KNOWN: &str = "application_default_credentials.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SignIn {
    /// The emulator: no `Authorization` header, no file read.
    None,
    /// A credential file.
    File(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    /// `projects/P/instances/I/databases/D`.
    pub database_path: String,
    pub database: String,
    /// `scheme://host[:port]`, no trailing slash.
    pub endpoint: String,
    pub sign_in: SignIn,
}

fn invalid(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.bad_request", message)
}

const SHAPE: &str = "a Spanner address is spanner://PROJECT/INSTANCE/DATABASE[?credentials=PATH&endpoint=URL]";

/// One part of the resource name: it goes into the request path, so only the characters Google's
/// ids have.
fn part(text: &str, what: &str) -> Result<String, BackendError> {
    let decoded = percent_decode_str(text).decode_utf8_lossy().into_owned();
    let good = !decoded.is_empty()
        && decoded.len() <= 128
        && decoded.chars().any(|c| c.is_ascii_alphanumeric())
        && decoded.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if good {
        Ok(decoded)
    } else {
        Err(invalid(format!("the {what} of the address is missing or has a character an id cannot have; {SHAPE}")))
    }
}

/// Whether `host` (as a URL writes it) is this computer.
pub(crate) fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// `url` if it may carry a secret: `https`, or `http` to this computer.
pub(crate) fn secure_url(url: &str) -> Option<Url> {
    let url = Url::parse(url).ok()?;
    let safe = match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => url.host_str().is_some_and(is_loopback),
        _ => false,
    };
    (safe && url.username().is_empty() && url.password().is_none()).then_some(url)
}

fn endpoint_of(text: &str) -> Result<String, BackendError> {
    let bad = || invalid("`endpoint` is https://host[:port], or http:// to this computer only, with no path or query");
    let url = secure_url(text).ok_or_else(bad)?;
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(bad());
    }
    let host = url.host_str().ok_or_else(bad)?;
    Ok(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

/// Whether `endpoint` (as [`endpoint_of`] writes it) is one of Google's own hosts over TLS.
fn is_google(endpoint: &str) -> bool {
    endpoint
        .strip_prefix("https://")
        .map(|host| host.split(':').next().unwrap_or_default())
        .is_some_and(|host| host == "googleapis.com" || host.ends_with(".googleapis.com"))
}

/// gcloud's application default credentials file, where it would be.
fn well_known(env: Env<'_>, windows: bool) -> Option<PathBuf> {
    if let Some(directory) = env("CLOUDSDK_CONFIG") {
        return Some(PathBuf::from(directory).join(WELL_KNOWN));
    }
    let base = if windows {
        PathBuf::from(env("APPDATA")?)
    } else {
        env("HOME").map(PathBuf::from).or_else(dirs::home_dir)?.join(".config")
    };
    Some(base.join("gcloud").join(WELL_KNOWN))
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        Self::resolve(uri, &|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
    }

    pub(crate) fn resolve(uri: &str, env: Env<'_>) -> Result<Self, BackendError> {
        let url = Url::parse(uri.trim()).map_err(|_| invalid(SHAPE))?;
        if url.scheme() != "spanner" {
            return Err(invalid("unsupported URI scheme (use spanner://)"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid("a Spanner address has no user or password: give a credential file with `credentials`"));
        }
        if url.port().is_some() || url.fragment().is_some() {
            return Err(invalid(SHAPE));
        }
        let project = part(url.host_str().unwrap_or_default(), "project")?;
        let mut segments = url.path().trim_start_matches('/').split('/');
        let instance = part(segments.next().unwrap_or_default(), "instance")?;
        let database = part(segments.next().unwrap_or_default(), "database")?;
        if segments.any(|segment| !segment.is_empty()) {
            return Err(invalid(SHAPE));
        }
        let (mut credentials, mut endpoint) = (None, None);
        for (name, value) in url.query_pairs() {
            let value = value.into_owned();
            let slot = match name.as_ref() {
                "credentials" => &mut credentials,
                "endpoint" => &mut endpoint,
                _ => return Err(invalid("unknown URI option (known: credentials, endpoint)")),
            };
            *slot = Some(value).filter(|value| !value.is_empty());
        }
        let endpoint = endpoint_of(endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT))?;
        let sign_in = match credentials {
            Some(path) => SignIn::File(PathBuf::from(path)),
            // `endpoint_of` allows plain http to this computer only.
            None if endpoint.starts_with("http://") => SignIn::None,
            // The machine's own Google sign-in is not handed to whoever an address names.
            None if !is_google(&endpoint) => {
                return Err(invalid(
                    "the default Google credentials go only to https hosts under googleapis.com: to sign in to this \
                     endpoint, name the credential file with `credentials`",
                ))
            }
            None => SignIn::File(match env("GOOGLE_APPLICATION_CREDENTIALS") {
                Some(path) => PathBuf::from(path),
                None => well_known(env, cfg!(windows)).filter(|path| path.is_file()).ok_or_else(|| {
                    invalid(
                        "no Google credentials: give a service account key file with `credentials`, set \
                         GOOGLE_APPLICATION_CREDENTIALS, or run `gcloud auth application-default login`",
                    )
                })?,
            }),
        };
        Ok(Self {
            database_path: format!("projects/{project}/instances/{instance}/databases/{database}"),
            database,
            endpoint,
            sign_in,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(uri: &str, variables: &[(&str, &str)]) -> Result<Config, BackendError> {
        Config::resolve(uri, &|name| variables.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned()))
    }

    #[test]
    fn the_address_names_one_database() {
        let config = resolve("spanner://my-project/main/orders_db?credentials=/keys/sa.json", &[]).unwrap();
        assert_eq!(config.database_path, "projects/my-project/instances/main/databases/orders_db");
        assert_eq!((config.database.as_str(), config.endpoint.as_str()), ("orders_db", DEFAULT_ENDPOINT));
        assert_eq!(config.sign_in, SignIn::File("/keys/sa.json".into()));
        let scoped = resolve("spanner://example.com%3Aapp/i1/db?credentials=C%3A%5Ck%20y%2B.json", &[]).unwrap();
        assert_eq!(scoped.database_path, "projects/example.com:app/instances/i1/databases/db");
        assert_eq!(scoped.sign_in, SignIn::File("C:\\k y+.json".into()));
    }

    #[test]
    fn incomplete_or_dangerous_addresses_are_refused_without_being_echoed() {
        for uri in [
            "spanner://p/i",
            "spanner://p/i/d/extra",
            "spanner:///i/d",
            "spanner://p/i/..",
            "spanner://p/i/a%2Fb",
            "spanner://user:secret@p/i/d",
            "spanner://p:5/i/d",
            "spanner://p/i/d?password=secret",
            "mysql://p/i/d",
        ] {
            let error = resolve(uri, &[]).expect_err(uri);
            assert_eq!(error.code.as_deref(), Some("connect.bad_request"), "{uri}");
            assert!(!error.message.contains("secret"), "{}", error.message);
        }
    }

    #[test]
    fn plain_http_goes_to_this_computer_only_and_there_without_a_token_unless_a_file_is_named() {
        for endpoint in ["http://localhost:9020", "http://127.0.0.1:9020/", "http://[::1]:9020"] {
            let config = resolve(
                &format!("spanner://p/i/d?endpoint={endpoint}"),
                &[("GOOGLE_APPLICATION_CREDENTIALS", "/never/read.json")],
            )
            .unwrap();
            assert_eq!(config.sign_in, SignIn::None, "{endpoint}");
            assert!(!config.endpoint.ends_with('/'));
        }
        let config = resolve("spanner://p/i/d?endpoint=http://localhost:9020&credentials=/k.json", &[]).unwrap();
        assert_eq!(config.sign_in, SignIn::File("/k.json".into()));
        for endpoint in [
            "http://spanner.googleapis.com",
            "http://10.0.0.1:9020",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "http://localhost@example.com",
            "ftp://localhost",
            "localhost:9020",
            "https://host/path",
        ] {
            let error = resolve(&format!("spanner://p/i/d?endpoint={endpoint}&credentials=/k.json"), &[]).expect_err(endpoint);
            assert!(error.message.contains("endpoint"), "{endpoint}: {}", error.message);
        }
    }

    #[test]
    fn without_a_path_the_environment_then_the_gcloud_file_is_used() {
        let directory = std::env::temp_dir().join(format!("tablex-spanner-config-{}", std::process::id()));
        let gcloud = directory.join(".config").join("gcloud");
        std::fs::create_dir_all(&gcloud).unwrap();
        let home = directory.to_str().unwrap();
        let env_file = resolve("spanner://p/i/d", &[("GOOGLE_APPLICATION_CREDENTIALS", "/env.json"), ("HOME", home)]).unwrap();
        assert_eq!(env_file.sign_in, SignIn::File("/env.json".into()));
        // No file anywhere: a sentence that says what to do.
        let missing = resolve("spanner://p/i/d", &[("HOME", home)]).map(|config| config.sign_in);
        if !cfg!(windows) {
            assert!(missing.expect_err("no file").message.contains("application-default login"));
            std::fs::write(gcloud.join(WELL_KNOWN), "{}").unwrap();
            let found = resolve("spanner://p/i/d", &[("HOME", home)]).unwrap();
            assert_eq!(found.sign_in, SignIn::File(gcloud.join(WELL_KNOWN)));
            let own = directory.join("own");
            std::fs::create_dir_all(&own).unwrap();
            std::fs::write(own.join(WELL_KNOWN), "{}").unwrap();
            let own_config = resolve("spanner://p/i/d", &[("HOME", home), ("CLOUDSDK_CONFIG", own.to_str().unwrap())]).unwrap();
            assert_eq!(own_config.sign_in, SignIn::File(own.join(WELL_KNOWN)));
        }
        let windows = well_known(&|name| (name == "APPDATA").then(|| "/appdata".to_owned()), true);
        assert_eq!(windows, Some(PathBuf::from("/appdata").join("gcloud").join(WELL_KNOWN)));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn default_credentials_go_to_google_only() {
        let env: &[(&str, &str)] = &[("GOOGLE_APPLICATION_CREDENTIALS", "/env.json")];
        for endpoint in [
            "https://spanner.googleapis.com",
            "https://SPANNER.GOOGLEAPIS.COM:443/",
            "https://spanner.us-central1.rep.googleapis.com",
            "https://private.googleapis.com",
        ] {
            let config = resolve(&format!("spanner://p/i/d?endpoint={endpoint}"), env).expect(endpoint);
            assert_eq!(config.sign_in, SignIn::File("/env.json".into()), "{endpoint}");
        }
        for endpoint in [
            "https://spanner.example.com",
            "https://spanner.googleapis.com.example.com",
            "https://evilgoogleapis.com",
            "https://googleapis.com.evil.test",
            "https://localhost:9020",
            "https://10.0.0.1",
        ] {
            let uri = format!("spanner://p/i/d?endpoint={endpoint}");
            let error = resolve(&uri, env).expect_err(endpoint);
            assert!(error.message.contains("`credentials`") && error.message.contains("googleapis.com"), "{}", error.message);
            let named = resolve(&format!("{uri}&credentials=/k.json"), env).expect("named");
            assert_eq!(named.sign_in, SignIn::File("/k.json".into()));
        }
    }
}
