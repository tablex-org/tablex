//! Where a native client tool (`pg_dump`, `mysqldump`, `mongodump`, ...) connects, read from a connection's URI inside this crate so
//! that the URI's text, which carries the password, never leaves it: the caller gets the parts, and the password as a
//! [`Secret`] that it can only read to write the tool's own private file.

use engine_net::Secret;
use percent_encoding::percent_decode_str;

use crate::records::{ConnectionKind, RuntimeUri};
use crate::tunnel::ssh::{self, ConnectFailure, SessionTunnel, TunnelAccess};

/// What a URI says about reaching a PostgreSQL, MySQL or MariaDB server.
#[derive(Clone)]
pub struct ToolEndpoint {
    /// Empty: the tool's own default (a local socket).
    pub host: String,
    /// PostgreSQL's `hostaddr`: the address the connection really goes to while `host` stays the name TLS checks
    /// and the password file is matched on. A tunnel sets it to its local address.
    pub host_addr: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<Secret>,
    pub database: String,
    /// The URI's query as written (`sslmode=require&sslrootcert=...`): TLS settings. A parameter that holds a secret or names a
    /// secret file (`password`, `passfile`, `sslpassword`) is not kept.
    pub query: String,
}

/// Query parameters that carry a secret or point at a file of secrets: never kept.
const SECRET_PARAMETERS: [&str; 4] = ["password", "passfile", "sslpassword", "tlscertificatekeyfilepassword"];

fn without_secrets(query: &str) -> String {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .filter(|part| {
            let name = part.split_once('=').map_or(*part, |(name, _)| name);
            !SECRET_PARAMETERS.iter().any(|secret| name.eq_ignore_ascii_case(secret))
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Prints the shape of the endpoint, never a value that could be a secret: not the password, not the query's values.
impl std::fmt::Debug for ToolEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.query.split('&').filter(|part| !part.is_empty()).map(|part| part.split_once('=').map_or(part, |(name, _)| name)).collect();
        f.debug_struct("ToolEndpoint")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("has_password", &self.password.is_some())
            .field("query_parameters", &names)
            .finish_non_exhaustive()
    }
}

/// Why a URI cannot be used by a native tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolEndpointError {
    /// The connection is not a PostgreSQL, MySQL, MariaDB or Firebird one.
    UnsupportedKind(ConnectionKind),
    /// The URI does not parse. The text is not kept: it holds the password.
    Invalid,
    /// The URI's scheme is not the connection kind's.
    Scheme(String),
}

impl std::fmt::Display for ToolEndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedKind(_) => f.write_str("Native backup tools exist for PostgreSQL, MySQL, MariaDB, Firebird and MongoDB connections."),
            Self::Invalid => f.write_str("The connection's address could not be read."),
            Self::Scheme(scheme) => write!(f, "The connection's address starts with {scheme}://, which does not belong to this kind of connection."),
        }
    }
}

impl std::error::Error for ToolEndpointError {}

/// Why a tool's endpoint could not be made through a tunnel.
#[derive(Debug)]
pub enum ToolTunnelError {
    Tunnel(ConnectFailure),
    Endpoint(ToolEndpointError),
}

fn decoded(text: &str) -> String {
    percent_decode_str(text).decode_utf8_lossy().into_owned()
}

impl ToolEndpoint {
    /// Reads `uri`, a URI of a `kind` connection (a saved one without its password, or any text in tests).
    pub fn parse(kind: ConnectionKind, uri: &str) -> Result<Self, ToolEndpointError> {
        if kind == ConnectionKind::Firebird {
            return Self::parse_firebird(uri);
        }
        let postgres = match kind {
            ConnectionKind::Postgres => true,
            ConnectionKind::Mysql | ConnectionKind::Mariadb => false,
            other => return Err(ToolEndpointError::UnsupportedKind(other)),
        };
        let url = url::Url::parse(uri).map_err(|_| ToolEndpointError::Invalid)?;
        let scheme_ok = if postgres { matches!(url.scheme(), "postgres" | "postgresql") } else { matches!(url.scheme(), "mysql" | "mariadb") };
        if !scheme_ok {
            return Err(ToolEndpointError::Scheme(url.scheme().to_owned()));
        }
        let query_pair = |name: &str| url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned());
        // `postgres:///db?host=/var/run/postgresql`: libpq takes a socket directory as the host.
        let host = url.host_str().filter(|host| !host.is_empty()).map(decoded).or_else(|| query_pair("host")).unwrap_or_default();
        let database = Some(url.path().trim_matches('/')).filter(|path| !path.is_empty()).map(decoded).or_else(|| query_pair("dbname")).unwrap_or_default();
        Ok(Self {
            host,
            host_addr: query_pair("hostaddr").filter(|addr| !addr.is_empty()),
            port: url.port(),
            user: Some(decoded(url.username())).filter(|user| !user.is_empty()),
            password: url.password().map(|password| Secret::new(decoded(password))).filter(|password| !password.is_empty()),
            database,
            query: without_secrets(url.query().unwrap_or_default()),
        })
    }
}

impl ToolEndpoint {
    /// `firebird://user:password@host:3050/<path or alias>`: the database is what follows the first `/` (an absolute path starts with a
    /// second one, a Windows path is percent-encoded), as the driver reads it.
    fn parse_firebird(uri: &str) -> Result<Self, ToolEndpointError> {
        let url = url::Url::parse(uri).map_err(|_| ToolEndpointError::Invalid)?;
        if url.scheme() != "firebird" {
            return Err(ToolEndpointError::Scheme(url.scheme().to_owned()));
        }
        Ok(Self {
            host: url.host_str().map(decoded).unwrap_or_default(),
            host_addr: None,
            port: url.port(),
            user: Some(decoded(url.username())).filter(|user| !user.is_empty()),
            password: url.password().map(|password| Secret::new(decoded(password))).filter(|password| !password.is_empty()),
            database: decoded(url.path().strip_prefix('/').unwrap_or(url.path())),
            query: without_secrets(url.query().unwrap_or_default()),
        })
    }
}

impl RuntimeUri {
    /// The endpoint a native tool connects to for this URI.
    pub fn tool_endpoint(&self, kind: ConnectionKind) -> Result<ToolEndpoint, ToolEndpointError> {
        ToolEndpoint::parse(kind, self.expose())
    }

    /// The endpoint of a native tool for this URI through a tunnel of its own, opened from `access` (blocking), and the
    /// tunnel, which has to outlive the tool.
    pub fn tool_endpoint_through(&self, kind: ConnectionKind, access: &TunnelAccess) -> Result<(ToolEndpoint, SessionTunnel), ToolTunnelError> {
        let (rewritten, tunnel) = ssh::open_for_session(access, kind, self.expose()).map_err(ToolTunnelError::Tunnel)?;
        // The rewritten address carries the password like the original: wiped when it is dropped.
        let rewritten = zeroize::Zeroizing::new(rewritten);
        Ok((ToolEndpoint::parse(kind, &rewritten).map_err(ToolTunnelError::Endpoint)?, tunnel))
    }
}

/// A MongoDB URI for `mongodump` and `mongorestore`, which take the whole address (in a private config file) rather than its parts.
pub struct MongoToolUri {
    /// The address without a database in its path: the tools take the database as `--db`, and a database in the URI would conflict with
    /// it (and make `mongorestore` restore that database only). Carries the password: wiped when dropped.
    pub uri: zeroize::Zeroizing<String>,
    /// The database the URI named (decoded), empty when it named none.
    pub database: String,
}

impl std::fmt::Debug for MongoToolUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MongoToolUri").field("database", &self.database).finish_non_exhaustive()
    }
}

/// Takes the database out of the path of a MongoDB URI: `(the URI without it, the database decoded)`. The authentication source
/// defaults to that database, so it is kept as an `authSource` option when the URI has credentials and none.
pub fn split_mongo_database(uri: &str) -> (String, String) {
    let Some((scheme, rest)) = uri.split_once("://") else { return (uri.to_owned(), String::new()) };
    let (before_query, query) = match rest.split_once('?') {
        Some((before, query)) => (before, Some(query)),
        None => (rest, None),
    };
    let (authority, path) = before_query.split_once('/').unwrap_or((before_query, ""));
    let mut query = query.map(str::to_owned);
    let credentials = authority.contains('@');
    let has_auth_source = query.as_deref().is_some_and(|query| query.split('&').any(|part| part.split_once('=').map_or(part, |(name, _)| name).eq_ignore_ascii_case("authSource")));
    if !path.is_empty() && credentials && !has_auth_source {
        let source = format!("authSource={path}");
        query = Some(match query.filter(|query| !query.is_empty()) {
            Some(query) => format!("{query}&{source}"),
            None => source,
        });
    }
    let stripped = match query {
        Some(query) => format!("{scheme}://{authority}/?{query}"),
        None => format!("{scheme}://{authority}/"),
    };
    (stripped, decoded(path))
}

fn mongo_scheme_ok(kind: ConnectionKind, uri: &str) -> Result<(), ToolEndpointError> {
    if kind != ConnectionKind::Mongodb {
        return Err(ToolEndpointError::UnsupportedKind(kind));
    }
    match uri.split_once("://") {
        Some(("mongodb" | "mongodb+srv", _)) => Ok(()),
        Some((scheme, _)) => Err(ToolEndpointError::Scheme(scheme.to_owned())),
        None => Err(ToolEndpointError::Invalid),
    }
}

impl RuntimeUri {
    /// The address `mongodump` / `mongorestore` connect to for this MongoDB URI (any other kind is refused). `mongodb+srv://` works
    /// here; only a tunnel cannot carry it.
    pub fn tool_uri(&self, kind: ConnectionKind) -> Result<MongoToolUri, ToolEndpointError> {
        mongo_scheme_ok(kind, self.expose())?;
        let (uri, database) = split_mongo_database(self.expose());
        Ok(MongoToolUri { uri: zeroize::Zeroizing::new(uri), database })
    }

    /// [`Self::tool_uri`] through a tunnel of its own, opened from `access` (blocking), and the tunnel, which has to outlive the tool.
    pub fn tool_uri_through(&self, kind: ConnectionKind, access: &TunnelAccess) -> Result<(MongoToolUri, SessionTunnel), ToolTunnelError> {
        mongo_scheme_ok(kind, self.expose()).map_err(ToolTunnelError::Endpoint)?;
        let (rewritten, tunnel) = ssh::open_for_session(access, kind, self.expose()).map_err(ToolTunnelError::Tunnel)?;
        let rewritten = zeroize::Zeroizing::new(rewritten);
        let (uri, database) = split_mongo_database(&rewritten);
        Ok((MongoToolUri { uri: zeroize::Zeroizing::new(uri), database }, tunnel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mongodb_uri_loses_its_database_and_keeps_the_authentication_source() {
        let split = |uri: &str| split_mongo_database(uri);
        assert_eq!(split("mongodb://ann:p%40ss@h1:27017,h2:27017/shop?replicaSet=rs0"), ("mongodb://ann:p%40ss@h1:27017,h2:27017/?replicaSet=rs0&authSource=shop".to_owned(), "shop".to_owned()));
        assert_eq!(split("mongodb://ann:pw@h/shop?authSource=admin&tls=true"), ("mongodb://ann:pw@h/?authSource=admin&tls=true".to_owned(), "shop".to_owned()));
        assert_eq!(split("mongodb://ann:pw@h/shop?AUTHSOURCE=admin"), ("mongodb://ann:pw@h/?AUTHSOURCE=admin".to_owned(), "shop".to_owned()));
        assert_eq!(split("mongodb://ann:pw@h/shop"), ("mongodb://ann:pw@h/?authSource=shop".to_owned(), "shop".to_owned()));
        // No credentials: the database is only a default, and there is no login that needs it.
        assert_eq!(split("mongodb://h:27017/my%20db"), ("mongodb://h:27017/".to_owned(), "my db".to_owned()));
        assert_eq!(split("mongodb://h"), ("mongodb://h/".to_owned(), String::new()));
        assert_eq!(split("mongodb://ann:pw@h?directConnection=true"), ("mongodb://ann:pw@h/?directConnection=true".to_owned(), String::new()));
        assert_eq!(split("mongodb+srv://u:p@cluster.example.com/db?retryWrites=true"), ("mongodb+srv://u:p@cluster.example.com/?retryWrites=true&authSource=db".to_owned(), "db".to_owned()));
    }

    #[test]
    fn only_a_mongodb_uri_is_given_to_the_mongo_tools_and_its_debug_text_has_no_secret() {
        let uri = RuntimeUri::new("mongodb://ann:hunter2-pass@h/shop?tlsCertificateKeyFilePassword=key-pass");
        let tool = uri.tool_uri(ConnectionKind::Mongodb).unwrap();
        assert_eq!(tool.database, "shop");
        assert!(tool.uri.contains("hunter2-pass") && tool.uri.contains("key-pass"), "the private file needs them");
        let shown = format!("{tool:?}");
        assert!(!shown.contains("hunter2") && !shown.contains("key-pass"), "{shown}");
        assert_eq!(uri.tool_uri(ConnectionKind::Postgres).unwrap_err(), ToolEndpointError::UnsupportedKind(ConnectionKind::Postgres));
        assert_eq!(RuntimeUri::new("redis://h").tool_uri(ConnectionKind::Mongodb).unwrap_err(), ToolEndpointError::Scheme("redis".into()));
        assert_eq!(RuntimeUri::new("not a uri").tool_uri(ConnectionKind::Mongodb).unwrap_err(), ToolEndpointError::Invalid);
        assert!(RuntimeUri::new("mongodb+srv://u:p@cluster.example.com/db").tool_uri(ConnectionKind::Mongodb).is_ok());
    }

    #[test]
    fn the_parts_come_out_decoded_and_the_password_stays_a_secret() {
        let uri = RuntimeUri::new("postgres://ann%40corp:p%3Ass@db.example.com:6543/sales%20db?sslmode=require&hostaddr=127.0.0.1");
        let endpoint = uri.tool_endpoint(ConnectionKind::Postgres).unwrap();
        assert_eq!((endpoint.host.as_str(), endpoint.host_addr.as_deref(), endpoint.port, endpoint.user.as_deref(), endpoint.database.as_str()), ("db.example.com", Some("127.0.0.1"), Some(6543), Some("ann@corp"), "sales db"));
        assert_eq!(endpoint.password.as_ref().map(Secret::expose), Some("p:ss"));
        assert_eq!(endpoint.query, "sslmode=require&hostaddr=127.0.0.1");
        assert!(!format!("{endpoint:?}").contains("p:ss"));
    }

    #[test]
    fn a_secret_in_the_query_is_not_kept_and_debug_prints_no_value() {
        let uri = RuntimeUri::new("postgres://u:pw-in-userinfo@h/d?sslmode=require&password=pw-in-query&PassFile=/secrets/pgpass&sslpassword=key-pass&sslrootcert=/ca.pem");
        let endpoint = uri.tool_endpoint(ConnectionKind::Postgres).unwrap();
        assert_eq!(endpoint.query, "sslmode=require&sslrootcert=/ca.pem");
        let shown = format!("{endpoint:?}");
        for secret in ["pw-in-userinfo", "pw-in-query", "/secrets/pgpass", "key-pass", "/ca.pem", "require"] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
        assert!(shown.contains("sslmode") && shown.contains("has_password: true"), "{shown}");
        let mysql = ToolEndpoint::parse(ConnectionKind::Mysql, "mysql://u@h/d?ssl-mode=REQUIRED&password=x").unwrap();
        assert_eq!(mysql.query, "ssl-mode=REQUIRED");
    }

    #[test]
    fn a_firebird_uri_gives_its_host_port_user_and_database_path_or_alias() {
        let endpoint = |uri: &str| ToolEndpoint::parse(ConnectionKind::Firebird, uri).unwrap();
        let absolute = endpoint("firebird://SYSDBA:p%3Ass@db.example.com:3051//var/lib/firebird/data/ledger.fdb?role=AUDIT&wire_crypt=required&password=x");
        assert_eq!((absolute.host.as_str(), absolute.port, absolute.user.as_deref(), absolute.database.as_str()), ("db.example.com", Some(3051), Some("SYSDBA"), "/var/lib/firebird/data/ledger.fdb"));
        assert_eq!(absolute.password.as_ref().map(Secret::expose), Some("p:ss"));
        assert_eq!(absolute.query, "role=AUDIT&wire_crypt=required", "a secret of the query is dropped");
        assert!(!format!("{absolute:?}").contains("p:ss"));
        assert_eq!(endpoint("firebird://SYSDBA@h/C:%5Cdata%5Capp.fdb").database, "C:\\data\\app.fdb");
        let alias = endpoint("firebird://SYSDBA@h/employee");
        assert_eq!((alias.database.as_str(), alias.port, alias.password.is_none()), ("employee", None, true));
        assert_eq!(ToolEndpoint::parse(ConnectionKind::Firebird, "postgres://u:secret@h/d").unwrap_err(), ToolEndpointError::Scheme("postgres".into()));
        assert_eq!(ToolEndpoint::parse(ConnectionKind::Firebird, "not a uri secret").unwrap_err(), ToolEndpointError::Invalid);
    }

    #[test]
    fn other_kinds_and_schemes_are_refused_without_echoing_the_uri() {
        assert_eq!(ToolEndpoint::parse(ConnectionKind::Sqlite, "sqlite://x").unwrap_err(), ToolEndpointError::UnsupportedKind(ConnectionKind::Sqlite));
        assert_eq!(ToolEndpoint::parse(ConnectionKind::Postgres, "mysql://u:secret@h/d").unwrap_err(), ToolEndpointError::Scheme("mysql".into()));
        assert_eq!(ToolEndpoint::parse(ConnectionKind::Mysql, "not a uri secret").unwrap_err(), ToolEndpointError::Invalid);
    }
}
