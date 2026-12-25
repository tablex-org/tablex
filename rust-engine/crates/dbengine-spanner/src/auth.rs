//! Sign-in: a service account key or an `authorized_user` file (gcloud's application default
//! credentials) becomes a short-lived access token at the file's `token_uri`.
//!
//! * `service_account`: a JWT signed with RS256 (`ring`) is exchanged for the token, for the scopes
//!   `spanner.data` (sessions, queries, DML) and `spanner.admin` (the database resource, DDL and its
//!   operations).
//! * `authorized_user`: the refresh token is exchanged. No `scope` is sent: the token has what was
//!   granted at sign-in (`cloud-platform`), and asking for a scope that was not granted by name is
//!   refused.
//! * Every other type is refused. No program is run and no metadata server is asked.
//! * The token is kept until shortly before it expires; one renewal runs at a time, and a 401 renews
//!   once (`TokenSource::rejected`).
//! * No error, log or `Debug` output holds key material or a token.

use crate::config::secure_url;
use crate::http::{Call, Failure, Http, POLL};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const SCOPES: &str = "https://www.googleapis.com/auth/spanner.data https://www.googleapis.com/auth/spanner.admin";
pub(crate) const GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
/// A credential file is a few kilobytes.
const MAX_FILE: u64 = 64 * 1024;
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
/// How long before its end a token is renewed (at most a fifth of its life).
const RENEW_BEFORE: Duration = Duration::from_secs(300);
/// A difference between the two clocks that explains a refused sign-in.
const CLOCK_SKEW_SECONDS: i64 = 180;

enum Kind {
    ServiceAccount { email: String, key_id: Option<String>, key: Box<RsaKeyPair> },
    User { client_id: String, client_secret: String, refresh_token: String },
}

pub(crate) struct Credentials {
    kind: Kind,
    token_uri: String,
    /// Sent as `x-goog-user-project`.
    pub quota_project: Option<String>,
}

#[derive(Deserialize)]
struct File {
    #[serde(rename = "type")]
    kind: Option<String>,
    client_email: Option<String>,
    private_key_id: Option<String>,
    private_key: Option<String>,
    token_uri: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    refresh_token: Option<String>,
    quota_project_id: Option<String>,
}

/// The DER of a PEM private key: PKCS#8 (what Google writes) or PKCS#1.
fn private_key(pem: &str) -> Option<RsaKeyPair> {
    let body = |label: &str| {
        let start = pem.find(&format!("-----BEGIN {label}-----"))? + label.len() + 16;
        let end = pem[start..].find("-----END")? + start;
        let base64: String = pem[start..end].chars().filter(|c| !c.is_whitespace()).collect();
        STANDARD.decode(base64).ok()
    };
    match body("PRIVATE KEY") {
        Some(der) => RsaKeyPair::from_pkcs8(&der).ok(),
        None => RsaKeyPair::from_der(&body("RSA PRIVATE KEY")?).ok(),
    }
}

/// Reads a credential file. The sentences name the file and never a value of it.
pub(crate) fn load(path: &Path) -> Result<Credentials, String> {
    let shown = path.display();
    let metadata = std::fs::metadata(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("no credential file at {shown}"),
        _ => format!("cannot read the credential file {shown}: {error}"),
    })?;
    if !metadata.is_file() || metadata.len() > MAX_FILE {
        return Err(format!("{shown} is not a Google credential file"));
    }
    let text = std::fs::read(path).map_err(|error| format!("cannot read the credential file {shown}: {error}"))?;
    // The parser's own message can quote a value of the file.
    let file: File = serde_json::from_slice(&text).map_err(|_| format!("{shown} is not a JSON credential file"))?;
    let kind_name = file.kind.unwrap_or_default();
    let need = |value: Option<String>, name: &str| {
        value.filter(|value| !value.is_empty()).ok_or_else(|| format!("the {kind_name} file {shown} has no `{name}`"))
    };
    let kind = match kind_name.as_str() {
        "service_account" => {
            let email = need(file.client_email, "client_email")?;
            let pem = need(file.private_key, "private_key")?;
            let key = private_key(&pem).ok_or_else(|| {
                format!("the private key in {shown} cannot be read (it must be an RSA key of 2048 bits or more): download a new key file")
            })?;
            Kind::ServiceAccount { email, key_id: file.private_key_id, key: Box::new(key) }
        }
        "authorized_user" => Kind::User {
            client_id: need(file.client_id, "client_id")?,
            client_secret: need(file.client_secret, "client_secret")?,
            refresh_token: need(file.refresh_token, "refresh_token")?,
        },
        other => {
            let named = match other {
                "" => "it has no `type`".to_owned(),
                "external_account" | "external_account_authorized_user" | "impersonated_service_account" | "gdch_service_account" => {
                    format!("credentials of type `{other}` are not supported (tablex runs no program and asks no metadata server)")
                }
                _ => "its `type` is not one tablex knows".to_owned(),
            };
            return Err(format!(
                "cannot use {shown}: {named}. Use a service account key file, or run `gcloud auth application-default login`"
            ));
        }
    };
    let token_uri = file.token_uri.filter(|uri| !uri.is_empty()).unwrap_or_else(|| GOOGLE_TOKEN_URI.to_owned());
    if secure_url(&token_uri).is_none() {
        return Err(format!("the `token_uri` of {shown} must be an https address (or http to this computer)"));
    }
    let quota_project = file.quota_project_id.filter(|project| !project.is_empty());
    if quota_project.as_ref().is_some_and(|project| !project.bytes().all(|b| b.is_ascii_graphic())) {
        return Err(format!("the `quota_project_id` of {shown} is not a project id"));
    }
    Ok(Credentials { kind, token_uri, quota_project })
}

/// Why there is no token.
#[derive(Debug)]
pub(crate) enum SignInError {
    /// The token server said no, or answered nonsense: a whole sentence.
    Refused(String),
    Transport(Failure),
}

/// A token and which renewal made it.
#[derive(Clone)]
pub(crate) struct Token {
    pub value: Arc<str>,
    pub generation: u64,
}

#[derive(Default)]
struct Cache {
    token: Option<(Arc<str>, Instant)>,
    generation: u64,
}

pub(crate) struct TokenSource {
    pub credentials: Credentials,
    cache: Mutex<Cache>,
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs())
}

/// `application/x-www-form-urlencoded`.
fn form(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body = url::form_urlencoded::Serializer::new(String::new());
    body.extend_pairs(fields);
    body.finish().into_bytes()
}

impl TokenSource {
    pub(crate) fn new(credentials: Credentials) -> Self {
        Self { credentials, cache: Mutex::default() }
    }

    /// Who signs in, for messages: the service account's address.
    pub(crate) fn account(&self) -> Option<&str> {
        match &self.credentials.kind {
            Kind::ServiceAccount { email, .. } => Some(email),
            Kind::User { .. } => None,
        }
    }

    fn lock(&self, cancelled: &dyn Fn() -> bool) -> Result<MutexGuard<'_, Cache>, SignInError> {
        loop {
            match self.cache.try_lock() {
                Ok(cache) => return Ok(cache),
                // The cache is two plain values.
                Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) if cancelled() => {
                    return Err(SignInError::Transport(Failure::Cancelled { sent: false }))
                }
                Err(TryLockError::WouldBlock) => std::thread::sleep(POLL),
            }
        }
    }

    /// The cached token, else a new one. Callers that come while one is being fetched wait for it.
    pub(crate) fn token(&self, http: &Http, cancelled: &dyn Fn() -> bool) -> Result<Token, SignInError> {
        let mut cache = self.lock(cancelled)?;
        if let Some((value, renew_at)) = &cache.token {
            if Instant::now() < *renew_at {
                return Ok(Token { value: Arc::clone(value), generation: cache.generation });
            }
        }
        let asked = Instant::now();
        let (value, lifetime) = self.exchange(http, cancelled)?;
        let value: Arc<str> = value.into();
        let renew_at = asked + lifetime.saturating_sub(RENEW_BEFORE.min(lifetime / 5));
        cache.token = Some((Arc::clone(&value), renew_at));
        cache.generation += 1;
        Ok(Token { value, generation: cache.generation })
    }

    /// The server refused `generation`'s token: forget it, unless another caller already renewed.
    pub(crate) fn rejected(&self, generation: u64, cancelled: &dyn Fn() -> bool) {
        // Another caller may be at the token server: this wait ends with a cancel too.
        let Ok(mut cache) = self.lock(cancelled) else {
            return;
        };
        if cache.generation == generation {
            cache.token = None;
        }
    }

    /// The service account's JWT, signed.
    fn assertion(&self, email: &str, key_id: Option<&str>, key: &RsaKeyPair, now: u64) -> Result<String, SignInError> {
        let mut header = json!({ "typ": "JWT", "alg": "RS256" });
        if let Some(key_id) = key_id {
            header["kid"] = key_id.into();
        }
        // The audience is Google's token endpoint wherever the file sends the request, as Google's
        // documentation and libraries have it.
        let claims = json!({ "iss": email, "scope": SCOPES, "aud": GOOGLE_TOKEN_URI, "iat": now, "exp": now + 3600 });
        let mut jwt = URL_SAFE_NO_PAD.encode(header.to_string());
        jwt.push('.');
        jwt.push_str(&URL_SAFE_NO_PAD.encode(claims.to_string()));
        let mut signature = vec![0; key.public().modulus_len()];
        key.sign(&RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), jwt.as_bytes(), &mut signature)
            .map_err(|_| SignInError::Refused("cannot sign with the private key of the credential file".into()))?;
        jwt.push('.');
        jwt.push_str(&URL_SAFE_NO_PAD.encode(signature));
        Ok(jwt)
    }

    /// One request to the token server: the token and how long it lives.
    fn exchange(&self, http: &Http, cancelled: &dyn Fn() -> bool) -> Result<(String, Duration), SignInError> {
        let (body, secrets) = match &self.credentials.kind {
            Kind::ServiceAccount { email, key_id, key } => {
                let jwt = self.assertion(email, key_id.as_deref(), key, unix_now())?;
                let body = form(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &jwt)]);
                (body, vec![jwt])
            }
            Kind::User { client_id, client_secret, refresh_token } => {
                let body = form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", client_id),
                    ("client_secret", client_secret),
                    ("refresh_token", refresh_token),
                ]);
                (body, vec![client_secret.clone(), refresh_token.clone()])
            }
        };
        let call = Call {
            method: "POST",
            url: &self.credentials.token_uri,
            headers: &[("content-type", "application/x-www-form-urlencoded")],
            body: Some(body),
            idle: TOKEN_TIMEOUT,
        };
        let mut reply = http.send(call, cancelled).map_err(SignInError::Transport)?;
        let body = reply.read_all(1 << 20, cancelled).map_err(SignInError::Transport)?;
        let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if reply.status == 200 {
            let token = value["access_token"].as_str().filter(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()));
            return match token {
                Some(token) => {
                    let lifetime = value["expires_in"].as_u64().unwrap_or(3600).clamp(1, 86_400);
                    Ok((token.to_owned(), Duration::from_secs(lifetime)))
                }
                None => Err(SignInError::Refused("the sign-in server answered without an access token".into())),
            };
        }
        let mut sentence = self.refusal(reply.status, &value, reply.date.as_deref());
        for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
            if sentence.contains(secret.as_str()) {
                sentence = sentence.replace(secret.as_str(), "***");
            }
        }
        Err(SignInError::Refused(sentence))
    }

    /// The sentence for a refused sign-in.
    fn refusal(&self, status: u16, value: &Value, date: Option<&str>) -> String {
        let error = value["error"].as_str().unwrap_or_default();
        let description = value["error_description"].as_str().unwrap_or_default();
        let lower = description.to_ascii_lowercase();
        let skew = date
            .and_then(|date| chrono::DateTime::parse_from_rfc2822(date).ok())
            .map(|server| unix_now() as i64 - server.timestamp())
            .filter(|skew| skew.abs() > CLOCK_SKEW_SECONDS);
        if let Some(skew) = skew {
            let direction = if skew > 0 { "ahead" } else { "behind" };
            return format!(
                "sign-in failed: this computer's clock is {} minutes {direction}; set the time and try again",
                skew.unsigned_abs() / 60
            );
        }
        if error == "invalid_grant" && (lower.contains("timeframe") || lower.contains("iat") || lower.contains("clock")) {
            return format!("sign-in failed: this computer's clock is wrong; set the time and try again ({description})");
        }
        match (&self.credentials.kind, error) {
            (Kind::ServiceAccount { email, .. }, "invalid_grant") if lower.contains("account not found") => {
                format!("sign-in failed: account not found. Google does not know the service account {email}: it was deleted, or the key file is of another account")
            }
            (Kind::ServiceAccount { email, .. }, "invalid_grant") if lower.contains("signature") => {
                format!("sign-in failed: Google refused the key of {email} (it was deleted or disabled): create a new key file")
            }
            (Kind::User { .. }, "invalid_grant") => format!(
                "sign-in failed: the saved Google sign-in was revoked or has expired; run `gcloud auth application-default login` again ({description})"
            ),
            (Kind::User { .. }, "invalid_client" | "unauthorized_client") => format!(
                "sign-in failed: Google does not know the OAuth client of the file; run `gcloud auth application-default login` again ({description})"
            ),
            _ if error.is_empty() => format!("sign-in failed: the sign-in server answered HTTP {status}"),
            _ => format!("sign-in failed: {error}: {description} (HTTP {status})"),
        }
    }
}
