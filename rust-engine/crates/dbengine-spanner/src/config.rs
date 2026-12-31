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
use engine_gcloud::{endpoint_of, sign_in, Env, SignIn};
use percent_encoding::percent_decode_str;
use url::Url;

pub(crate) const DEFAULT_ENDPOINT: &str = "https://spanner.googleapis.com";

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
        let endpoint = endpoint_of(endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT)).map_err(invalid)?;
        let sign_in = sign_in(credentials, &endpoint, env).map_err(invalid)?;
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
    fn without_a_path_the_environment_is_used() {
        let config = resolve("spanner://p/i/d", &[("GOOGLE_APPLICATION_CREDENTIALS", "/env.json")]).unwrap();
        assert_eq!(config.sign_in, SignIn::File("/env.json".into()));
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
