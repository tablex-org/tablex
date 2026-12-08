//! The connection of one driver session: a single server, the master a set of Sentinels names, or a
//! Redis Cluster. The three are one type ([`Link`]) that speaks [`ConnectionLike`], so the commands of
//! the driver run on it as they do on one connection.
//!
//! # The URI
//!
//! The address of a connection is a `redis://` or `rediss://` URI, as before. Three more shapes are
//! spelt as options of its query (a URI without them is a single server, as it always was):
//!
//! | option | meaning |
//! |--------|---------|
//! | `mode=sentinel` | the URI's host and `nodes` are Sentinels, `master` is the name of the master they watch |
//! | `mode=cluster`  | the URI's host and `nodes` are seed nodes of the cluster |
//! | `nodes=h:p,h:p` | more Sentinels or seed nodes (default port 26379 for a Sentinel, 6379 for a seed) |
//! | `master=name`   | Sentinel: the monitored master |
//! | `sentinel_user`, `sentinel_password` | Sentinel: the login of the Sentinels, apart from the login of the data nodes |
//!
//! The user and password of the URI are those of the data nodes (the master, or every node of the
//! cluster); `rediss://` puts TLS on the Sentinels and the data nodes alike.
//!
//! # Failover
//!
//! A Sentinel connection asks the Sentinels for the master when it is opened and keeps the connection to
//! it. When a call fails because the connection broke or the server answers `READONLY` (the master was
//! demoted), the connection is dropped, and the next call asks the Sentinels again, so it reaches the new
//! master. A call that was not applied (`READONLY`), or that only reads, is repeated once on the new
//! master at once; a write that failed with a broken connection may have been applied, so it is not
//! repeated and its error is returned.
//!
//! # Cluster
//!
//! Commands go to the node of their key (the client library routes them). [`Link::pin`] sends the
//! following calls to one node instead, which is how the driver reads one node's `SCAN`, `INFO`,
//! `CLIENT LIST` or `SLOWLOG`.

use crate::{classify_command, parse_redis_endpoint, RedisCommandSafety};
use engine_driver_kit::BackendError;
use redis::aio::{ConnectionLike, MultiplexedConnection};
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::{RoutingInfo, SingleNodeRoutingInfo};
use redis::sentinel::{SentinelClient, SentinelClientBuilder, SentinelServerType};
use redis::{
    Cmd, ConnectionAddr, ConnectionInfo, IntoConnectionInfo, Pipeline, RedisError, RedisFuture,
    RedisResult, TlsMode, Value,
};
use std::sync::Arc;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_SENTINEL_PORT: u16 = 26379;
const DEFAULT_PORT: u16 = 6379;

/// The deployment a connection talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Standalone,
    Sentinel,
    Cluster,
}

/// What the URI of a connection says, see the module docs.
#[derive(Clone)]
pub(crate) struct Config {
    pub(crate) mode: Mode,
    /// The first node of the URI with the login, database and protocol of the data nodes.
    first: ConnectionInfo,
    /// Every node of the URI: its own host, then the `nodes` option.
    nodes: Vec<ConnectionAddr>,
    /// The URI without the topology options: what a single server is opened from.
    base_uri: String,
    master: String,
    sentinel_user: Option<String>,
    sentinel_password: Option<String>,
}

const OPTIONS: [&str; 5] = [
    "mode",
    "nodes",
    "master",
    "sentinel_user",
    "sentinel_password",
];

impl Config {
    pub(crate) fn parse(uri: &str) -> Result<Self, String> {
        let uri = uri.trim();
        let mut url = url::Url::parse(uri).map_err(|error| format!("Invalid Redis URI: {error}"))?;
        let mut own = std::collections::HashMap::new();
        let rest: Vec<(String, String)> = url
            .query_pairs()
            .filter_map(|(key, value)| {
                if OPTIONS.contains(&key.as_ref()) {
                    own.insert(key.into_owned(), value.into_owned());
                    None
                } else {
                    Some((key.into_owned(), value.into_owned()))
                }
            })
            .collect();
        let mode = match own.get("mode").map(String::as_str) {
            None | Some("" | "standalone") => Mode::Standalone,
            Some("sentinel") => Mode::Sentinel,
            Some("cluster") => Mode::Cluster,
            Some(other) => {
                return Err(format!(
                    "Unknown Redis mode `{other}` (standalone, sentinel or cluster)"
                ))
            }
        };
        if mode == Mode::Standalone {
            let first = uri
                .into_connection_info()
                .map_err(|error| format!("Redis connection failed: {error}"))?;
            return Ok(Self {
                mode,
                first: first.clone(),
                nodes: vec![first.addr],
                base_uri: uri.to_owned(),
                master: String::new(),
                sentinel_user: None,
                sentinel_password: None,
            });
        }
        if rest.is_empty() {
            url.set_query(None);
        } else {
            url.query_pairs_mut().clear().extend_pairs(rest);
        }
        let base_uri = url.to_string();
        let first = base_uri
            .as_str()
            .into_connection_info()
            .map_err(|error| format!("Redis connection failed: {error}"))?;
        let default_port = if mode == Mode::Sentinel {
            DEFAULT_SENTINEL_PORT
        } else {
            DEFAULT_PORT
        };
        let mut nodes = vec![first.addr.clone()];
        for node in own
            .get("nodes")
            .map(String::as_str)
            .unwrap_or_default()
            .split(',')
            .filter(|node| !node.trim().is_empty())
        {
            let (host, port) = parse_redis_endpoint(node, default_port)?;
            let addr = match &first.addr {
                ConnectionAddr::TcpTls { insecure, .. } => ConnectionAddr::TcpTls {
                    host,
                    port,
                    insecure: *insecure,
                    tls_params: None,
                },
                _ => ConnectionAddr::Tcp(host, port),
            };
            if !nodes.contains(&addr) {
                nodes.push(addr);
            }
        }
        if nodes.iter().any(|addr| matches!(addr, ConnectionAddr::Unix(_))) {
            return Err("A Sentinel or a cluster is reached over TCP, not a socket file".into());
        }
        let master = own.remove("master").unwrap_or_default();
        if mode == Mode::Sentinel && master.trim().is_empty() {
            return Err("A Sentinel connection needs the name of the master (`master=`)".into());
        }
        if mode == Mode::Cluster && first.redis.db != 0 {
            return Err("A Redis Cluster has database 0 only".into());
        }
        let text = |name: &str| own.get(name).filter(|value| !value.is_empty()).cloned();
        Ok(Self {
            mode,
            first,
            nodes,
            base_uri,
            master: master.trim().to_owned(),
            sentinel_user: text("sentinel_user"),
            sentinel_password: text("sentinel_password"),
        })
    }

    fn tls_mode(&self) -> Option<TlsMode> {
        match &self.first.addr {
            ConnectionAddr::TcpTls { insecure: true, .. } => Some(TlsMode::Insecure),
            ConnectionAddr::TcpTls { .. } => Some(TlsMode::Secure),
            _ => None,
        }
    }

    fn sentinel_client(&self) -> RedisResult<SentinelClient> {
        let mut builder = SentinelClientBuilder::new(
            self.nodes.clone(),
            self.master.clone(),
            SentinelServerType::Master,
        )?
        .set_client_to_redis_db(self.first.redis.db)
        .set_client_to_redis_protocol(self.first.redis.protocol);
        if let Some(mode) = self.tls_mode() {
            builder = builder.set_client_to_redis_tls_mode(mode);
        }
        if let Some(user) = &self.first.redis.username {
            builder = builder.set_client_to_redis_username(user.clone());
        }
        if let Some(password) = &self.first.redis.password {
            builder = builder.set_client_to_redis_password(password.clone());
        }
        if let Some(user) = &self.sentinel_user {
            builder = builder.set_client_to_sentinel_username(user.clone());
        }
        if let Some(password) = &self.sentinel_password {
            builder = builder.set_client_to_sentinel_password(password.clone());
        }
        builder.build()
    }

    fn cluster_client(&self) -> RedisResult<redis::cluster::ClusterClient> {
        let nodes = self.nodes.iter().map(|addr| ConnectionInfo {
            addr: addr.clone(),
            redis: self.first.redis.clone(),
        });
        redis::cluster::ClusterClientBuilder::new(nodes)
            .connection_timeout(CONNECT_TIMEOUT)
            .build()
    }

    /// The clients a subscription connection can be opened from, in the order to try them: the master a
    /// Sentinel names now, or each seed of a cluster (a published message reaches every node of a cluster,
    /// so any one will do).
    pub(crate) async fn pubsub_clients(&self) -> Result<Vec<redis::Client>, String> {
        let failed = |error: RedisError| format!("Redis pub/sub connection failed: {error}");
        match self.mode {
            Mode::Standalone => Ok(vec![redis::Client::open(self.base_uri.as_str()).map_err(failed)?]),
            Mode::Sentinel => {
                let mut client = self.sentinel_client().map_err(failed)?;
                Ok(vec![client.async_get_client().await.map_err(failed)?])
            }
            Mode::Cluster => self
                .nodes
                .iter()
                .map(|addr| {
                    redis::Client::open(ConnectionInfo {
                        addr: addr.clone(),
                        redis: self.first.redis.clone(),
                    })
                    .map_err(failed)
                })
                .collect(),
        }
    }

    /// `host:port` of the first node, the host a node that does not know its own address is reached by.
    fn first_host(&self) -> String {
        match &self.first.addr {
            ConnectionAddr::Tcp(host, _) | ConnectionAddr::TcpTls { host, .. } => host.clone(),
            ConnectionAddr::Unix(_) => String::new(),
        }
    }
}

/// A node of a cluster.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Node {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) master: bool,
}

impl Node {
    pub(crate) fn addr(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// The nodes `CLUSTER SLOTS` lists, masters first, each once, sorted by address. A node that gives no
/// host is reached by `fallback_host` (what the client library does too).
pub(crate) fn parse_slots(reply: &Value, fallback_host: &str) -> Vec<Node> {
    let Value::Array(ranges) = reply else {
        return Vec::new();
    };
    let mut nodes: Vec<Node> = Vec::new();
    for range in ranges {
        let Value::Array(items) = range else { continue };
        for (index, item) in items.iter().skip(2).enumerate() {
            let Value::Array(fields) = item else { continue };
            let host = match fields.first() {
                Some(Value::BulkString(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
                Some(Value::SimpleString(text)) => text.clone(),
                _ => String::new(),
            };
            let Some(Value::Int(port)) = fields.get(1) else {
                continue;
            };
            let Ok(port) = u16::try_from(*port) else {
                continue;
            };
            if host == "?" {
                continue;
            }
            let host = if host.is_empty() {
                fallback_host.to_owned()
            } else {
                host
            };
            let node = Node {
                host,
                port,
                master: index == 0,
            };
            match nodes
                .iter_mut()
                .find(|known| known.host == node.host && known.port == node.port)
            {
                Some(known) => known.master |= node.master,
                None => nodes.push(node),
            }
        }
    }
    nodes.sort_by(|a, b| {
        (!a.master, &a.host, a.port).cmp(&(!b.master, &b.host, b.port))
    });
    nodes
}

/// The master a [`Mode::Sentinel`] connection follows.
pub(crate) struct Failover {
    config: Arc<Config>,
    /// The connection to the master, `None` until the Sentinels were asked (or after it failed).
    connection: Option<MultiplexedConnection>,
}

/// An error that says the connection is no longer to the master.
fn lost_master(error: &RedisError) -> bool {
    error.is_io_error()
        || error.is_connection_dropped()
        || error.is_connection_refusal()
        || error.kind() == redis::ErrorKind::ReadOnly
}

fn read_only_error(error: &RedisError) -> bool {
    error.kind() == redis::ErrorKind::ReadOnly
}

fn server_read_only(value: &Value) -> bool {
    matches!(value, Value::ServerError(error) if error.code() == "READONLY")
}

/// Whether running `cmd` twice is harmless: it only reads (the same notion of read as the console's).
fn only_reads<'a>(commands: impl IntoIterator<Item = &'a Cmd>) -> bool {
    commands.into_iter().all(|cmd| {
        cmd.args_iter().next().is_some_and(|arg| match arg {
            redis::Arg::Simple(verb) => {
                classify_command(&String::from_utf8_lossy(verb)) == RedisCommandSafety::Allowed
            }
            redis::Arg::Cursor => false,
        })
    })
}

impl Failover {
    async fn open(config: Arc<Config>) -> Result<Self, String> {
        let mut failover = Self {
            config,
            connection: None,
        };
        failover
            .connect()
            .await
            .map_err(|error| format!("Redis connection failed: {error}"))?;
        Ok(failover)
    }

    async fn connect(&mut self) -> RedisResult<&mut MultiplexedConnection> {
        if self.connection.is_none() {
            let mut client = self.config.sentinel_client()?;
            let connection = tokio::time::timeout(CONNECT_TIMEOUT, client.get_async_connection())
                .await
                .map_err(|_| {
                    RedisError::from(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "no Sentinel named the master within {}s",
                            CONNECT_TIMEOUT.as_secs()
                        ),
                    ))
                })??;
            self.connection = Some(connection);
        }
        Ok(self.connection.as_mut().expect("connected above"))
    }

    async fn command(&mut self, cmd: &Cmd) -> RedisResult<Value> {
        let mut again = true;
        loop {
            let result = self.connect().await?.req_packed_command(cmd).await;
            match result {
                Err(error) if lost_master(&error) => {
                    self.connection = None;
                    if again && (read_only_error(&error) || only_reads([cmd])) {
                        again = false;
                        continue;
                    }
                    return Err(error);
                }
                other => return other,
            }
        }
    }

    async fn pipeline(
        &mut self,
        pipeline: &Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisResult<Vec<Value>> {
        let mut again = true;
        loop {
            let result = self
                .connect()
                .await?
                .req_packed_commands(pipeline, offset, count)
                .await;
            let lost = match &result {
                Err(error) if lost_master(error) => Some(read_only_error(error)),
                Ok(values) if values.iter().any(server_read_only) => Some(true),
                _ => None,
            };
            match lost {
                Some(not_applied) => {
                    self.connection = None;
                    if again && (not_applied || only_reads(pipeline.cmd_iter())) {
                        again = false;
                        continue;
                    }
                    return result;
                }
                None => return result,
            }
        }
    }
}

/// The connection of a driver session.
pub(crate) enum Link {
    Single(MultiplexedConnection),
    Sentinel(Failover),
    Cluster {
        connection: ClusterConnection,
        /// The node the calls go to when one is chosen (see [`Link::pin`]).
        pinned: Option<(String, u16)>,
        /// The host a node that does not name its own is reached by.
        fallback_host: String,
    },
}

fn by_address((host, port): &(String, u16)) -> RoutingInfo {
    RoutingInfo::SingleNode(SingleNodeRoutingInfo::ByAddress {
        host: host.clone(),
        port: *port,
    })
}

impl ConnectionLike for Link {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        Box::pin(async move {
            match self {
                Link::Single(connection) => connection.req_packed_command(cmd).await,
                Link::Sentinel(failover) => failover.command(cmd).await,
                Link::Cluster {
                    connection, pinned, ..
                } => match pinned {
                    Some(node) => connection.route_command(cmd, by_address(node)).await,
                    None => connection.req_packed_command(cmd).await,
                },
            }
        })
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        Box::pin(async move {
            match self {
                Link::Single(connection) => {
                    connection.req_packed_commands(pipeline, offset, count).await
                }
                Link::Sentinel(failover) => failover.pipeline(pipeline, offset, count).await,
                Link::Cluster {
                    connection, pinned, ..
                } => match pinned {
                    Some((host, port)) => {
                        connection
                            .route_pipeline(
                                pipeline,
                                offset,
                                count,
                                SingleNodeRoutingInfo::ByAddress {
                                    host: host.clone(),
                                    port: *port,
                                },
                            )
                            .await
                    }
                    None => connection.req_packed_commands(pipeline, offset, count).await,
                },
            }
        })
    }

    fn get_db(&self) -> i64 {
        0
    }
}

/// Opens the connection `uri` describes and checks it answers `PING`.
pub(crate) async fn open(uri: &str) -> Result<(Link, Arc<Config>), String> {
    let config = Arc::new(Config::parse(uri)?);
    let timed_out = || format!("Redis connection timed out ({}s)", CONNECT_TIMEOUT.as_secs());
    let mut link = match config.mode {
        Mode::Standalone => {
            let client = redis::Client::open(config.base_uri.as_str())
                .map_err(|e| format!("Redis connection failed: {e}"))?;
            let connection = tokio::time::timeout(CONNECT_TIMEOUT, client.get_multiplexed_async_connection())
                .await
                .map_err(|_| timed_out())?
                .map_err(|e| format!("Redis connection failed: {e}"))?;
            Link::Single(connection)
        }
        Mode::Sentinel => Link::Sentinel(Failover::open(Arc::clone(&config)).await?),
        Mode::Cluster => {
            let client = config
                .cluster_client()
                .map_err(|e| format!("Redis connection failed: {e}"))?;
            let connection = tokio::time::timeout(CONNECT_TIMEOUT, client.get_async_connection())
                .await
                .map_err(|_| timed_out())?
                .map_err(|e| format!("Redis connection failed: {e}"))?;
            Link::Cluster {
                connection,
                pinned: None,
                fallback_host: config.first_host(),
            }
        }
    };
    tokio::time::timeout(
        CONNECT_TIMEOUT,
        redis::cmd("PING").query_async::<String>(&mut link),
    )
    .await
    .map_err(|_| format!("Redis ping timed out ({}s)", CONNECT_TIMEOUT.as_secs()))?
    .map_err(|e| format!("Redis authentication failed or command rejected: {e}"))?;
    Ok((link, config))
}

impl Link {
    pub(crate) fn is_cluster(&self) -> bool {
        matches!(self, Link::Cluster { .. })
    }

    /// A pipeline that starts by selecting database `db`. A cluster has database 0 only and `SELECT` is
    /// not part of its protocol, so there the pipeline starts empty.
    pub(crate) fn select_pipe(&self, db: u32) -> Result<Pipeline, BackendError> {
        let mut pipe = redis::pipe();
        if self.is_cluster() {
            if db != 0 {
                return Err(cluster_database(db));
            }
        } else {
            pipe.cmd("SELECT").arg(db).ignore();
        }
        Ok(pipe)
    }

    /// `SELECT db` as a command of its own (nothing in a cluster, which has database 0 only).
    pub(crate) async fn select(&mut self, db: u32) -> Result<(), BackendError> {
        if self.is_cluster() {
            return if db == 0 { Ok(()) } else { Err(cluster_database(db)) };
        }
        redis::cmd("SELECT")
            .arg(db)
            .query_async::<()>(self)
            .await
            .map_err(|error| crate::v2::redis_error("Redis SELECT failed", error))
    }

    /// The nodes of the cluster, masters first, by address. Empty for a connection that is not one.
    pub(crate) async fn cluster_nodes(&mut self) -> Result<Vec<Node>, BackendError> {
        let fallback = match self {
            Link::Cluster { fallback_host, .. } => fallback_host.clone(),
            _ => return Ok(Vec::new()),
        };
        self.unpin();
        let reply: Value = redis::cmd("CLUSTER")
            .arg("SLOTS")
            .query_async(self)
            .await
            .map_err(|error| crate::v2::redis_error("Redis CLUSTER SLOTS failed", error))?;
        Ok(parse_slots(&reply, &fallback))
    }

    /// Sends the following calls to `node` only, until [`Self::unpin`]. A no-op unless a cluster.
    pub(crate) fn pin(&mut self, node: &Node) {
        if let Link::Cluster { pinned, .. } = self {
            *pinned = Some((node.host.clone(), node.port));
        }
    }

    pub(crate) fn unpin(&mut self) {
        if let Link::Cluster { pinned, .. } = self {
            *pinned = None;
        }
    }

    /// `INFO <section>` of one server: of the connection, or of the first master of a cluster.
    pub(crate) async fn info(&mut self, section: &str) -> Option<String> {
        let first = match self.cluster_nodes().await {
            Ok(nodes) => nodes.into_iter().next(),
            Err(_) => return None,
        };
        if let Some(node) = &first {
            self.pin(node);
        }
        let info = redis::cmd("INFO")
            .arg(section)
            .query_async::<String>(self)
            .await
            .ok();
        self.unpin();
        info
    }
}

pub(crate) fn cluster_database(db: u32) -> BackendError {
    BackendError::with_code(
        "query.bad_request",
        format!("A Redis Cluster has database 0 only, not database {db}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bulk(text: &str) -> Value {
        Value::BulkString(text.as_bytes().to_vec())
    }

    fn node(host: &str, port: i64) -> Value {
        Value::Array(vec![bulk(host), Value::Int(port), bulk("id")])
    }

    #[test]
    fn a_plain_uri_is_one_server_and_is_passed_on_unchanged() {
        let uri = "redis://app:secret@cache.example:6380/3?protocol=resp3";
        let config = Config::parse(uri).unwrap();
        assert_eq!(config.mode, Mode::Standalone);
        assert_eq!(config.base_uri, uri);
        assert_eq!(config.nodes.len(), 1);
        assert_eq!(config.first.redis.db, 3);
        // An option an older driver ignored stays an option of the server's URI.
        assert!(Config::parse("rediss://h/0#insecure").is_ok());
        assert!(Config::parse("redis://h?mode=").unwrap().mode == Mode::Standalone);
    }

    #[test]
    fn a_sentinel_uri_names_the_sentinels_the_master_and_both_logins() {
        let config = Config::parse(
            "redis://app:p%40ss@s1.example:26379/2?mode=sentinel&master=main&nodes=s2.example,s3.example:26380&sentinel_user=watch&sentinel_password=w%26w&protocol=resp3",
        )
        .unwrap();
        assert_eq!(config.mode, Mode::Sentinel);
        assert_eq!(config.master, "main");
        assert_eq!(config.sentinel_user.as_deref(), Some("watch"));
        assert_eq!(config.sentinel_password.as_deref(), Some("w&w"));
        assert_eq!(config.first.redis.username.as_deref(), Some("app"));
        assert_eq!(config.first.redis.password.as_deref(), Some("p@ss"));
        assert_eq!(config.first.redis.db, 2);
        assert_eq!(
            config.nodes,
            [
                ConnectionAddr::Tcp("s1.example".into(), 26379),
                ConnectionAddr::Tcp("s2.example".into(), 26379),
                ConnectionAddr::Tcp("s3.example".into(), 26380),
            ]
        );
        assert!(!config.base_uri.contains("mode="), "{}", config.base_uri);
        assert!(config.base_uri.contains("protocol=resp3"));
        assert!(config.sentinel_client().is_ok());
    }

    #[test]
    fn tls_covers_every_node_and_a_cluster_takes_the_seeds() {
        let config = Config::parse("rediss://c1:7000?mode=cluster&nodes=c2:7001,c3#insecure").unwrap();
        assert_eq!(config.mode, Mode::Cluster);
        assert!(matches!(config.tls_mode(), Some(TlsMode::Insecure)));
        for (addr, port) in config.nodes.iter().zip([7000, 7001, 6379]) {
            assert!(
                matches!(addr, ConnectionAddr::TcpTls { port: p, insecure: true, .. } if *p == port),
                "{addr:?}"
            );
        }
        assert!(config.cluster_client().is_ok());
        let secure = Config::parse("rediss://c1:7000?mode=cluster").unwrap();
        assert!(matches!(secure.tls_mode(), Some(TlsMode::Secure)));
        // Sentinels over TLS: every Sentinel address and the master it names are TLS ones.
        let sentinel = Config::parse("rediss://s1:26379?mode=sentinel&master=main&nodes=s2#insecure").unwrap();
        assert!(sentinel.nodes.iter().all(|addr| matches!(addr, ConnectionAddr::TcpTls { insecure: true, .. })));
        assert!(sentinel.sentinel_client().is_ok());
    }

    #[test]
    fn a_topology_that_cannot_work_is_refused_with_the_reason() {
        for (uri, said) in [
            ("redis://h?mode=sentinel", "name of the master"),
            ("redis://h?mode=sentinel&master=%20", "name of the master"),
            ("redis://h/4?mode=cluster", "database 0 only"),
            ("redis://h?mode=replica", "Unknown Redis mode"),
            ("redis+unix:///tmp/r.sock?mode=cluster", "TCP"),
        ] {
            let error = Config::parse(uri).err().unwrap_or_default();
            assert!(error.contains(said), "{uri}: {error}");
        }
    }

    #[test]
    fn cluster_slots_give_the_masters_first_each_node_once() {
        let reply = Value::Array(vec![
            Value::Array(vec![
                Value::Int(0),
                Value::Int(8000),
                node("10.0.0.2", 7001),
                node("10.0.0.5", 7004),
            ]),
            Value::Array(vec![
                Value::Int(8001),
                Value::Int(16383),
                node("", 7000),
                node("10.0.0.5", 7004),
            ]),
        ]);
        let nodes = parse_slots(&reply, "seed.example");
        let shown: Vec<(String, bool)> = nodes.iter().map(|n| (n.addr(), n.master)).collect();
        assert_eq!(
            shown,
            [
                ("10.0.0.2:7001".into(), true),
                ("seed.example:7000".into(), true),
                ("10.0.0.5:7004".into(), false),
            ]
        );
        assert!(parse_slots(&Value::Nil, "h").is_empty());
        assert_eq!(Node { host: "::1".into(), port: 7, master: true }.addr(), "[::1]:7");
    }

    #[test]
    fn only_a_read_is_repeated_after_a_failover() {
        let read = redis::cmd("GET");
        let write = redis::cmd("SET");
        assert!(only_reads([&read]));
        assert!(!only_reads([&write]));
        assert!(!only_reads([&read, &write]));
        assert!(!only_reads([&redis::cmd("CLIENT")]));
    }
}
