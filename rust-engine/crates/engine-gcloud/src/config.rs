//! The parts of a connection address that decide where a secret may go: the endpoint, and which
//! Google credentials are used with it.

use std::net::IpAddr;
use std::path::PathBuf;
use url::Url;

/// The environment, as a function: the tests give one of their own.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// gcloud's application default credentials, in its configuration directory.
const WELL_KNOWN: &str = "application_default_credentials.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignIn {
    /// The emulator: no `Authorization` header, no file read.
    None,
    /// A credential file.
    File(PathBuf),
}

/// Whether `host` (as a URL writes it) is this computer.
pub fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// `url` if it may carry a secret: `https`, or `http` to this computer.
pub fn secure_url(url: &str) -> Option<Url> {
    let url = Url::parse(url).ok()?;
    let safe = match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => url.host_str().is_some_and(is_loopback),
        _ => false,
    };
    (safe && url.username().is_empty() && url.password().is_none()).then_some(url)
}

/// The `endpoint` of an address as `scheme://host[:port]`, or why it is refused.
pub fn endpoint_of(text: &str) -> Result<String, &'static str> {
    let bad = "`endpoint` is https://host[:port], or http:// to this computer only, with no path or query";
    let url = secure_url(text).ok_or(bad)?;
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err(bad);
    }
    let host = url.host_str().ok_or(bad)?;
    Ok(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

/// Whether `endpoint` (as [`endpoint_of`] writes it) is one of Google's own hosts over TLS.
pub fn is_google(endpoint: &str) -> bool {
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

/// How an address signs in: with the file it names (`credentials`), else not at all over plain http (the emulator), else
/// with the machine's default credentials, which go to Google's hosts only. `endpoint` is as [`endpoint_of`] writes it.
pub fn sign_in(credentials: Option<String>, endpoint: &str, env: Env<'_>) -> Result<SignIn, &'static str> {
    Ok(match credentials {
        Some(path) => SignIn::File(PathBuf::from(path)),
        // `endpoint_of` allows plain http to this computer only.
        None if endpoint.starts_with("http://") => SignIn::None,
        // The machine's own Google sign-in is not handed to whoever an address names.
        None if !is_google(endpoint) => {
            return Err(
                "the default Google credentials go only to https hosts under googleapis.com: to sign in to this \
                 endpoint, name the credential file with `credentials`",
            )
        }
        None => SignIn::File(match env("GOOGLE_APPLICATION_CREDENTIALS") {
            Some(path) => PathBuf::from(path),
            None => well_known(env, cfg!(windows)).filter(|path| path.is_file()).ok_or(
                "no Google credentials: give a service account key file with `credentials`, set \
                 GOOGLE_APPLICATION_CREDENTIALS, or run `gcloud auth application-default login`",
            )?,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(endpoint: &str, variables: &[(&str, &str)]) -> Result<SignIn, &'static str> {
        sign_in(None, endpoint, &|name| variables.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned()))
    }

    #[test]
    fn plain_http_goes_to_this_computer_only() {
        for endpoint in ["http://localhost:9020", "http://127.0.0.1:9020/", "http://[::1]:9020"] {
            let endpoint = endpoint_of(endpoint).expect(endpoint);
            assert!(!endpoint.ends_with('/'));
            assert_eq!(chosen(&endpoint, &[("GOOGLE_APPLICATION_CREDENTIALS", "/never/read.json")]), Ok(SignIn::None));
        }
        for endpoint in [
            "http://bigquery.googleapis.com",
            "http://10.0.0.1:9020",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "http://localhost@example.com",
            "ftp://localhost",
            "localhost:9020",
            "https://host/path",
        ] {
            assert!(endpoint_of(endpoint).is_err(), "{endpoint}");
        }
    }

    #[test]
    fn without_a_path_the_environment_then_the_gcloud_file_is_used() {
        let directory = std::env::temp_dir().join(format!("tablex-gcloud-config-{}", std::process::id()));
        let gcloud = directory.join(".config").join("gcloud");
        std::fs::create_dir_all(&gcloud).unwrap();
        let home = directory.to_str().unwrap();
        let google = "https://bigquery.googleapis.com";
        assert_eq!(chosen(google, &[("GOOGLE_APPLICATION_CREDENTIALS", "/env.json"), ("HOME", home)]), Ok(SignIn::File("/env.json".into())));
        // No file anywhere: a sentence that says what to do.
        if !cfg!(windows) {
            assert!(chosen(google, &[("HOME", home)]).expect_err("no file").contains("application-default login"));
            std::fs::write(gcloud.join(WELL_KNOWN), "{}").unwrap();
            assert_eq!(chosen(google, &[("HOME", home)]), Ok(SignIn::File(gcloud.join(WELL_KNOWN))));
            let own = directory.join("own");
            std::fs::create_dir_all(&own).unwrap();
            std::fs::write(own.join(WELL_KNOWN), "{}").unwrap();
            let found = chosen(google, &[("HOME", home), ("CLOUDSDK_CONFIG", own.to_str().unwrap())]);
            assert_eq!(found, Ok(SignIn::File(own.join(WELL_KNOWN))));
        }
        let windows = well_known(&|name| (name == "APPDATA").then(|| "/appdata".to_owned()), true);
        assert_eq!(windows, Some(PathBuf::from("/appdata").join("gcloud").join(WELL_KNOWN)));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn default_credentials_go_to_google_only() {
        let env: &[(&str, &str)] = &[("GOOGLE_APPLICATION_CREDENTIALS", "/env.json")];
        for endpoint in ["https://SPANNER.GOOGLEAPIS.COM:443/", "https://bigquery.us-central1.rep.googleapis.com", "https://private.googleapis.com"] {
            let endpoint = endpoint_of(endpoint).expect(endpoint);
            assert_eq!(chosen(&endpoint, env), Ok(SignIn::File("/env.json".into())), "{endpoint}");
        }
        for endpoint in [
            "https://bigquery.example.com",
            "https://bigquery.googleapis.com.example.com",
            "https://evilgoogleapis.com",
            "https://googleapis.com.evil.test",
            "https://localhost:9020",
            "https://10.0.0.1",
        ] {
            let error = chosen(&endpoint_of(endpoint).unwrap(), env).expect_err(endpoint);
            assert!(error.contains("`credentials`") && error.contains("googleapis.com"), "{error}");
        }
    }
}
