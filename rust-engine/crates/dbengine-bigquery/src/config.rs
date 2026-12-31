//! Connection URI.
//!
//! `bigquery://PROJECT[/DATASET][?projects=A,B&credentials=PATH&endpoint=URL&location=LOC&max_bytes_billed=N]`
//!
//! * Every job runs in, and is billed to, `PROJECT`. A project id with a `:` (`example.com:app`) is written `%3A`.
//! * `projects` are other projects to read beside it (`bigquery-public-data`), listed after it in the navigator. Nothing is
//!   written there: that takes a connection to the project itself.
//! * `DATASET` is where unqualified table names are looked up when a statement's tab names none.
//! * `credentials` and `endpoint` (`https://bigquery.googleapis.com` unless given) are read as every Google driver reads
//!   them (`engine_gcloud::sign_in`): plain `http` only to this computer, without a token unless a file is named; the
//!   machine's default credentials only to hosts under `googleapis.com`.
//! * `location` is where jobs run (`EU`, `us-central1` ...); without it BigQuery takes the data's.
//! * `max_bytes_billed` refuses, unbilled, a statement that would be billed for more bytes.
//!
//! Query values are form-encoded as the other drivers read them: write a `+` of a path as `%2B`.

use engine_driver_kit::BackendError;
use engine_gcloud::{endpoint_of, sign_in, Env, SignIn};
use percent_encoding::percent_decode_str;
use url::Url;

pub(crate) const DEFAULT_ENDPOINT: &str = "https://bigquery.googleapis.com";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    pub project: String,
    /// Projects that are read only, each once and never `project`, in the order they were written.
    pub others: Vec<String>,
    pub dataset: Option<String>,
    /// `scheme://host[:port]`, no trailing slash.
    pub endpoint: String,
    pub sign_in: SignIn,
    pub location: Option<String>,
    pub max_bytes_billed: Option<u64>,
}

fn invalid(message: impl Into<String>) -> BackendError {
    BackendError::with_code("connect.bad_request", message)
}

const SHAPE: &str =
    "a BigQuery address is bigquery://PROJECT[/DATASET][?projects=A,B&credentials=PATH&endpoint=URL&location=LOC&max_bytes_billed=N]";

/// A part of the address that goes into a request: only the characters such a name has.
fn part(text: &str, what: &str, extra: &[u8]) -> Result<String, BackendError> {
    let decoded = percent_decode_str(text).decode_utf8_lossy().into_owned();
    let good = !decoded.is_empty()
        && decoded.len() <= 1024
        && decoded.bytes().any(|b| b.is_ascii_alphanumeric() || b == b'_')
        && decoded.bytes().all(|b| b.is_ascii_alphanumeric() || extra.contains(&b));
    if good {
        Ok(decoded)
    } else {
        Err(invalid(format!("the {what} of the address is missing or has a character it cannot have; {SHAPE}")))
    }
}

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, BackendError> {
        Self::resolve(uri, &|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
    }

    pub(crate) fn resolve(uri: &str, env: Env<'_>) -> Result<Self, BackendError> {
        let url = Url::parse(uri.trim()).map_err(|_| invalid(SHAPE))?;
        if url.scheme() != "bigquery" {
            return Err(invalid("unsupported URI scheme (use bigquery://)"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid("a BigQuery address has no user or password: give a credential file with `credentials`"));
        }
        if url.port().is_some() || url.fragment().is_some() {
            return Err(invalid(SHAPE));
        }
        let project = part(url.host_str().unwrap_or_default(), "project", b"-_.:")?;
        let mut segments = url.path().trim_start_matches('/').split('/');
        let dataset = match segments.next().unwrap_or_default() {
            "" => None,
            text => Some(part(text, "dataset", b"_")?),
        };
        if segments.any(|segment| !segment.is_empty()) {
            return Err(invalid(SHAPE));
        }
        let (mut projects, mut credentials, mut endpoint, mut location, mut bytes) = (None, None, None, None, None);
        for (name, value) in url.query_pairs() {
            let value = value.into_owned();
            let slot = match name.as_ref() {
                "projects" => &mut projects,
                "credentials" => &mut credentials,
                "endpoint" => &mut endpoint,
                "location" => &mut location,
                "max_bytes_billed" => &mut bytes,
                other => {
                    // A name only: its value may be a secret.
                    let shown: String = other.chars().take(40).collect();
                    return Err(invalid(format!(
                        "unknown URI option `{shown}` (known: projects, credentials, endpoint, location, max_bytes_billed)"
                    )));
                }
            };
            *slot = Some(value).filter(|value| !value.is_empty());
        }
        let mut others: Vec<String> = Vec::new();
        for name in projects.as_deref().unwrap_or_default().split(',').map(str::trim).filter(|name| !name.is_empty()) {
            let other = part(name, "list of other projects", b"-_.:")?;
            if other != project && !others.contains(&other) {
                others.push(other);
            }
        }
        let location = location.map(|location| part(&location, "location", b"-")).transpose()?;
        let max_bytes_billed = bytes
            .map(|text| match text.parse::<i64>() {
                Ok(bytes) if bytes > 0 => Ok(bytes as u64),
                _ => Err(invalid("`max_bytes_billed` is a number of bytes above 0")),
            })
            .transpose()?;
        let endpoint = endpoint_of(endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT)).map_err(invalid)?;
        let sign_in = sign_in(credentials, &endpoint, env).map_err(invalid)?;
        Ok(Self { project, others, dataset, endpoint, sign_in, location, max_bytes_billed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(uri: &str, variables: &[(&str, &str)]) -> Result<Config, BackendError> {
        Config::resolve(uri, &|name| variables.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned()))
    }

    #[test]
    fn the_address_names_a_project_and_what_to_run_with() {
        let config = resolve("bigquery://my-project?credentials=/keys/sa.json", &[]).unwrap();
        assert_eq!((config.project.as_str(), config.dataset.as_deref()), ("my-project", None));
        assert_eq!((config.endpoint.as_str(), config.location, config.max_bytes_billed), (DEFAULT_ENDPOINT, None, None));
        assert_eq!(config.sign_in, SignIn::File("/keys/sa.json".into()));
        let full = resolve(
            "bigquery://example.com%3Aapp/sales_2024?credentials=C%3A%5Ck%20y%2B.json&location=europe-west4&max_bytes_billed=1000000000",
            &[],
        )
        .unwrap();
        assert_eq!((full.project.as_str(), full.dataset.as_deref()), ("example.com:app", Some("sales_2024")));
        assert_eq!((full.location.as_deref(), full.max_bytes_billed), (Some("europe-west4"), Some(1_000_000_000)));
        assert_eq!(full.sign_in, SignIn::File("C:\\k y+.json".into()));
        assert!(config.others.is_empty());
    }

    #[test]
    fn other_projects_are_listed_once_and_without_the_own_one() {
        let others = |list: &str| resolve(&format!("bigquery://own?projects={list}"), &[("GOOGLE_APPLICATION_CREDENTIALS", "/env.json")]).map(|config| config.others);
        assert_eq!(others("bigquery-public-data,%20example.com:app%20,,own,bigquery-public-data").unwrap(), ["bigquery-public-data", "example.com:app"]);
        for bad in ["a/b", "a%2Fb", "..", "a%3Fb"] {
            assert_eq!(others(bad).unwrap_err().code.as_deref(), Some("connect.bad_request"), "{bad}");
        }
    }

    #[test]
    fn incomplete_or_dangerous_addresses_are_refused_without_being_echoed() {
        for uri in [
            "bigquery://",
            "bigquery:///dataset",
            "bigquery://p/d/extra",
            "bigquery://p/..",
            "bigquery://p/a%2Fb",
            "bigquery://p%2Fq/d",
            "bigquery://user:secret@p",
            "bigquery://p:5/d",
            "bigquery://p?password=secret",
            "bigquery://p?max_bytes_billed=0",
            "bigquery://p?max_bytes_billed=secret",
            "bigquery://p?location=a%20b",
            "spanner://p/d",
        ] {
            let error = resolve(uri, &[]).expect_err(uri);
            assert_eq!(error.code.as_deref(), Some("connect.bad_request"), "{uri}");
            assert!(!error.message.contains("secret"), "{}", error.message);
        }
        let unknown = resolve("bigquery://p?dataset=d", &[]).unwrap_err();
        assert!(unknown.message.contains("unknown URI option `dataset`"), "{}", unknown.message);
    }

    #[test]
    fn the_sign_in_follows_the_endpoint() {
        let env: &[(&str, &str)] = &[("GOOGLE_APPLICATION_CREDENTIALS", "/env.json")];
        assert_eq!(resolve("bigquery://p", env).unwrap().sign_in, SignIn::File("/env.json".into()));
        let emulator = resolve("bigquery://p?endpoint=http://localhost:9050", env).unwrap();
        assert_eq!((emulator.sign_in, emulator.endpoint.as_str()), (SignIn::None, "http://localhost:9050"));
        for endpoint in ["http://example.com", "https://bigquery.example.com", "https://host/path"] {
            assert!(resolve(&format!("bigquery://p?endpoint={endpoint}"), env).is_err(), "{endpoint}");
        }
    }
}
