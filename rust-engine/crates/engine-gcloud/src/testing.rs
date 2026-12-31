//! The offline rig of the Google drivers: a scripted HTTP server, keys made when the test runs, and a sign-in server that
//! checks what it is sent before it gives a short-lived token, in front of a fake (or, for the live tests, an emulator's)
//! API that refuses requests without a current one.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rsa::pkcs1::EncodeRsaPublicKey;
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// Names in lower case.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    pub fn form(&self) -> HashMap<String, String> {
        url::form_urlencoded::parse(&self.body).into_owned().collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Sent one by one, each flushed as a chunk of its own.
    pub pieces: Vec<Vec<u8>>,
    /// The reply stops after its pieces without ending, and the connection stays open.
    pub hang: bool,
    /// The connection is closed after the pieces, before the reply's end.
    pub cut: bool,
}

impl Response {
    pub fn json(status: u16, value: Value) -> Self {
        Self { status, pieces: vec![value.to_string().into_bytes()], ..Self::default() }
    }

    pub fn pieces(pieces: Vec<Vec<u8>>) -> Self {
        Self { status: 200, pieces, ..Self::default() }
    }
}

type Handler = dyn Fn(&Request) -> Response + Send + Sync;

/// An HTTP/1.1 server on loopback: `handler` answers each request.
pub struct Server {
    pub url: String,
}

fn serve_one(stream: TcpStream, handler: &Handler) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut words = line.split_whitespace();
        let method = words.next().unwrap_or_default().to_owned();
        let path = words.next().unwrap_or_default().to_owned();
        let mut headers = HashMap::new();
        loop {
            line.clear();
            reader.read_line(&mut line)?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let length = headers.get("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let response = handler(&Request { method, path, headers, body });
        write!(stream, "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n", response.status)?;
        for (name, value) in &response.headers {
            write!(stream, "{name}: {value}\r\n")?;
        }
        write!(stream, "\r\n")?;
        for piece in response.pieces.iter().filter(|piece| !piece.is_empty()) {
            write!(stream, "{:x}\r\n", piece.len())?;
            stream.write_all(piece)?;
            write!(stream, "\r\n")?;
            stream.flush()?;
        }
        if response.hang {
            // Until the client gives the connection up.
            let mut byte = [0];
            let _ = reader.read(&mut byte);
            return Ok(());
        }
        if response.cut {
            return Ok(());
        }
        write!(stream, "0\r\n\r\n")?;
        stream.flush()?;
    }
}

pub fn serve(handler: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let handler: Arc<Handler> = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let handler = Arc::clone(&handler);
            std::thread::spawn(move || serve_one(stream, handler.as_ref()));
        }
    });
    Server { url }
}

/// An RSA key pair made for this run: PKCS#8 PEM and the public key as PKCS#1 DER.
pub struct Key {
    pub private_pem: String,
    pub public_der: Vec<u8>,
}

fn generate() -> Key {
    let key = rsa::PrivateKey::new(&mut rand::rng(), 2048).expect("generate");
    Key {
        private_pem: key.to_pkcs8_pem(LineEnding::LF).expect("pem").to_string(),
        public_der: key.to_public_key().to_pkcs1_der().expect("der").as_bytes().to_vec(),
    }
}

/// The key the sign-in server knows.
pub fn key() -> &'static Key {
    static KEY: OnceLock<Key> = OnceLock::new();
    KEY.get_or_init(generate)
}

/// A key it does not know.
pub fn other_key() -> &'static Key {
    static KEY: OnceLock<Key> = OnceLock::new();
    KEY.get_or_init(generate)
}

pub const EMAIL: &str = "tester@tablex-test.iam.gserviceaccount.com";
pub const CLIENT_ID: &str = "123-abc.apps.googleusercontent.com";
pub const CLIENT_SECRET: &str = "client-secret-for-tests-only";
pub const REFRESH_TOKEN: &str = "1//refresh-token-for-tests-only";

/// A file that is removed when the test is done with it.
pub struct TempFile(pub PathBuf);

impl TempFile {
    pub fn new(content: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir()
            .join(format!("tablex-gcloud-{}-{}.json", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&path, content).expect("write");
        Self(path)
    }

    pub fn path(&self) -> &str {
        self.0.to_str().expect("utf-8 path")
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What the sign-in server saw and how it behaves; the tests change it while it runs.
#[derive(Default)]
pub struct SignInState {
    /// Every request to the token endpoint.
    pub token_requests: Vec<Request>,
    /// Every request to the API.
    pub api_requests: Vec<Request>,
    /// Access token to the moment it ends.
    pub live: HashMap<String, Instant>,
    /// Seconds a new token lives (0: 3600).
    pub lifetime: u64,
    /// The refresh token or the key is revoked.
    pub revoked: bool,
    /// The server's clock, seconds from this computer's.
    pub skew: i64,
    /// What the token server answers instead.
    pub answer: Option<(u16, Value)>,
    /// How long the token server takes.
    pub delay: Duration,
}

pub struct Rig {
    pub server: Server,
    pub state: Arc<Mutex<SignInState>>,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_secs() as i64
}

/// Checks the JWT of a service account grant as Google does.
fn check_assertion(jwt: &str, scopes: &str, clock: i64) -> Result<(), String> {
    let parts: Vec<&str> = jwt.split('.').collect();
    let [header, claims, signature] = parts.as_slice() else {
        return Err("not a JWT".into());
    };
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|_| "not base64url".to_owned());
    ring::signature::UnparsedPublicKey::new(&ring::signature::RSA_PKCS1_2048_8192_SHA256, &key().public_der)
        .verify(format!("{header}.{claims}").as_bytes(), &decode(signature)?)
        .map_err(|_| "Invalid JWT Signature.".to_owned())?;
    let header: Value = serde_json::from_slice(&decode(header)?).map_err(|_| "bad header")?;
    if header["alg"] != "RS256" || header["typ"] != "JWT" {
        return Err("bad header".into());
    }
    let claims: Value = serde_json::from_slice(&decode(claims)?).map_err(|_| "bad claims")?;
    if claims["iss"] != EMAIL {
        return Err("Invalid grant: account not found".into());
    }
    if claims["aud"] != crate::GOOGLE_TOKEN_URI {
        return Err("Invalid JWT audience.".into());
    }
    if claims["scope"] != scopes {
        return Err("Invalid OAuth scope.".into());
    }
    let (iat, exp) = (claims["iat"].as_i64().unwrap_or(0), claims["exp"].as_i64().unwrap_or(0));
    if (iat - clock).abs() > 300 || exp <= clock || exp - iat > 3600 {
        return Err("Invalid JWT: Token must be a short-lived token (60 minutes) and in a reasonable timeframe. Check your iat and exp values in the JWT claim.".into());
    }
    Ok(())
}

impl Rig {
    /// `backend` answers the API requests that carry a current token; a service account must ask for `scopes`.
    pub fn new(scopes: &'static str, backend: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Self {
        let state = Arc::new(Mutex::new(SignInState::default()));
        let shared = Arc::clone(&state);
        let issued = AtomicU64::new(0);
        let server = serve(move |request| {
            let mut state = shared.lock().expect("state");
            if request.path == "/token" {
                state.token_requests.push(request.clone());
                let delay = state.delay;
                drop(state);
                std::thread::sleep(delay);
                let mut state = shared.lock().expect("state");
                let clock = now() + state.skew;
                let date = chrono::DateTime::from_timestamp(clock, 0).expect("date").to_rfc2822();
                let refuse = |status: u16, error: &str, description: &str| {
                    let mut response = Response::json(status, json!({ "error": error, "error_description": description }));
                    response.headers.push(("date".into(), date.clone()));
                    response
                };
                if let Some((status, body)) = state.answer.clone() {
                    let mut response = Response::json(status, body);
                    response.headers.push(("date".into(), date));
                    return response;
                }
                let form = request.form();
                match form.get("grant_type").map(String::as_str) {
                    Some("urn:ietf:params:oauth:grant-type:jwt-bearer") => {
                        if let Err(description) = check_assertion(form.get("assertion").map_or("", String::as_str), scopes, clock) {
                            return refuse(400, "invalid_grant", &description);
                        }
                        if state.revoked {
                            return refuse(400, "invalid_grant", "Invalid grant: account not found");
                        }
                    }
                    Some("refresh_token") => {
                        if form.get("client_id").map(String::as_str) != Some(CLIENT_ID)
                            || form.get("client_secret").map(String::as_str) != Some(CLIENT_SECRET)
                        {
                            return refuse(401, "invalid_client", "The OAuth client was not found.");
                        }
                        if state.revoked || form.get("refresh_token").map(String::as_str) != Some(REFRESH_TOKEN) {
                            return refuse(400, "invalid_grant", "Token has been expired or revoked.");
                        }
                    }
                    _ => return refuse(400, "unsupported_grant_type", "Invalid grant_type"),
                }
                let token = format!("ya29.test-token-{}", issued.fetch_add(1, Ordering::Relaxed) + 1);
                let lifetime = if state.lifetime == 0 { 3600 } else { state.lifetime };
                state.live.insert(token.clone(), Instant::now() + Duration::from_secs(lifetime));
                return Response::json(200, json!({ "access_token": token, "expires_in": lifetime, "token_type": "Bearer" }));
            }
            state.api_requests.push(request.clone());
            let current = request
                .headers
                .get("authorization")
                .and_then(|value| value.strip_prefix("Bearer "))
                .is_some_and(|token| state.live.get(token).is_some_and(|end| Instant::now() < *end));
            drop(state);
            if !current {
                return Response::json(
                    401,
                    json!({ "error": { "code": 401, "status": "UNAUTHENTICATED", "message": "Request had invalid authentication credentials." } }),
                );
            }
            backend(request)
        });
        Self { server, state }
    }

    pub fn token_uri(&self) -> String {
        format!("{}/token", self.server.url)
    }

    pub fn service_account(&self, private_pem: &str) -> Value {
        json!({
            "type": "service_account", "project_id": "tablex-test", "private_key_id": "kid-1",
            "private_key": private_pem, "client_email": EMAIL, "client_id": "1",
            "token_uri": self.token_uri(),
        })
    }

    pub fn authorized_user(&self) -> Value {
        json!({
            "type": "authorized_user", "client_id": CLIENT_ID, "client_secret": CLIENT_SECRET,
            "refresh_token": REFRESH_TOKEN, "token_uri": self.token_uri(),
        })
    }

    /// The connection URI of this rig for `address` (without its query), signing in with `file`.
    pub fn uri(&self, address: &str, file: &TempFile) -> String {
        let mut url = url::Url::parse(address).expect("url");
        url.query_pairs_mut().append_pair("endpoint", &self.server.url).append_pair("credentials", file.path());
        url.into()
    }
}

/// `Kit` and `Grid`: a connection through the exported entry points, as the host makes it. Invoked in a driver's test
/// module, which has the driver's exports (`export_driver!`) at its crate root.
#[macro_export]
// `crate` is the invoking driver's: its exports.
#[allow(clippy::crate_in_macro_def)]
macro_rules! kit_harness {
    () => {
        /// A reply's envelope, freed.
        fn envelope(ptr: *mut std::ffi::c_char) -> Result<serde_json::Value, serde_json::Value> {
            // SAFETY: `ptr` is a NUL-terminated string the driver just returned.
            let text = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_str().expect("utf-8").to_owned();
            // SAFETY: freed once, by the driver that allocated it.
            unsafe { crate::__ENGINE_DRIVER_KIT.free_string(ptr) };
            let mut reply: serde_json::Value = serde_json::from_str(&text).expect("an envelope");
            match reply["ok"].as_bool() {
                Some(true) => Ok(reply["value"].take()),
                _ => Err(reply["error"].take()),
            }
        }

        fn c_string(value: &serde_json::Value) -> std::ffi::CString {
            std::ffi::CString::new(value.to_string()).expect("no NUL")
        }

        /// A connection through the exported entry points, as the host makes it.
        pub(crate) struct Kit {
            pub id: u64,
            next: std::sync::atomic::AtomicU64,
        }

        #[derive(Debug)]
        pub(crate) struct Grid {
            pub page: serde_json::Value,
            /// Cell texts; `None` for SQL NULL.
            pub rows: Vec<Vec<Option<String>>>,
        }

        #[allow(dead_code)]
        impl Grid {
            pub(crate) fn names(&self) -> Vec<&str> {
                self.page["columns"].as_array().unwrap().iter().map(|column| column["name"].as_str().unwrap()).collect()
            }

            pub(crate) fn types(&self) -> Vec<&str> {
                self.page["columns"].as_array().unwrap().iter().map(|column| column["type"].as_str().unwrap()).collect()
            }

            /// The first cell's text.
            pub(crate) fn first(&self) -> &str {
                self.rows[0][0].as_deref().unwrap_or("<null>")
            }
        }

        #[allow(dead_code)]
        impl Kit {
            pub(crate) fn connect(uri: &str) -> Result<Self, serde_json::Value> {
                let request = c_string(&serde_json::json!({ "uri": uri }));
                // SAFETY: a live NUL-terminated string.
                let connected = envelope(unsafe { crate::__ENGINE_DRIVER_KIT.connect(request.as_ptr()) })?;
                Ok(Self { id: connected["connection_id"].as_u64().expect("id"), next: std::sync::atomic::AtomicU64::new(1) })
            }

            pub(crate) fn operation(&self) -> u64 {
                self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            }

            fn grid(&self, page: serde_json::Value) -> Grid {
                let id = page["page_id"].as_u64().expect("page");
                let rows = (0..page["row_count"].as_u64().expect("rows"))
                    .map(|row| {
                        let fields = envelope(crate::__ENGINE_DRIVER_KIT.inspect_row(id, row)).expect("row");
                        fields["fields"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|field| (!field["value"].is_null()).then(|| field["display_text"].as_str().unwrap().to_owned()))
                            .collect()
                    })
                    .collect();
                envelope(crate::__ENGINE_DRIVER_KIT.release_page(id)).expect("release");
                Grid { page, rows }
            }

            /// Runs `request` (the fields of a `QueryRequest` besides its operation).
            pub(crate) fn request(&self, operation: u64, request: serde_json::Value) -> Result<Grid, serde_json::Value> {
                let mut full = serde_json::json!({ "kind": "sql", "operation_id": operation, "database": null, "object": null, "offset": 0, "limit": 0, "payload": {} });
                for (name, value) in request.as_object().expect("object") {
                    full[name] = value.clone();
                }
                let request = c_string(&full);
                // SAFETY: as above.
                let page = envelope(unsafe { crate::__ENGINE_DRIVER_KIT.open_query(self.id, request.as_ptr()) })?;
                Ok(self.grid(page))
            }

            pub(crate) fn query(&self, sql: &str) -> Result<Grid, serde_json::Value> {
                self.request(self.operation(), serde_json::json!({ "payload": { "sql": sql } }))
            }

            pub(crate) fn page(&self, sql: &str, offset: u64, limit: u64) -> Result<Grid, serde_json::Value> {
                self.request(self.operation(), serde_json::json!({ "offset": offset, "limit": limit, "payload": { "sql": sql } }))
            }

            pub(crate) fn cancel(&self, operation: u64) {
                let request = c_string(&serde_json::json!({ "operation_id": operation }));
                // SAFETY: as above.
                let _ = envelope(unsafe { crate::__ENGINE_DRIVER_KIT.cancel_operation(self.id, request.as_ptr()) });
            }

            /// One level of the navigator (`request` is a `NavigatorRequest`).
            pub(crate) fn navigate(&self, request: serde_json::Value) -> Result<serde_json::Value, serde_json::Value> {
                let request = c_string(&request);
                // SAFETY: as above.
                envelope(unsafe { crate::__ENGINE_DRIVER_KIT.list_nav_nodes(self.id, request.as_ptr()) })
            }

            pub(crate) fn describe(&self, request: serde_json::Value) -> Result<serde_json::Value, serde_json::Value> {
                let request = c_string(&request);
                // SAFETY: as above.
                envelope(unsafe { crate::__ENGINE_DRIVER_KIT.describe_object(self.id, request.as_ptr()) })
            }

            pub(crate) fn mutate(
                &self,
                kind: &str,
                object: &str,
                schema: Option<&str>,
                payload: serde_json::Value,
            ) -> Result<serde_json::Value, serde_json::Value> {
                self.mutate_in(None, kind, object, schema, payload)
            }

            pub(crate) fn mutate_in(
                &self,
                database: Option<&str>,
                kind: &str,
                object: &str,
                schema: Option<&str>,
                payload: serde_json::Value,
            ) -> Result<serde_json::Value, serde_json::Value> {
                let request = c_string(&serde_json::json!({
                    "operation_id": self.operation(), "kind": kind, "database": database, "object": object,
                    "identity": { "schema": schema }, "payload": payload,
                }));
                // SAFETY: as above.
                envelope(unsafe { crate::__ENGINE_DRIVER_KIT.mutate(self.id, request.as_ptr()) })
            }
        }

        impl Drop for Kit {
            fn drop(&mut self) {
                let _ = envelope(crate::__ENGINE_DRIVER_KIT.disconnect(self.id));
            }
        }
    };
}
