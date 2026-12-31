//! The schema registry (`schema_registry=`): messages that serializers wrote with a schema of it are shown as JSON.
//!
//! * The registry's REST API as Confluent defines it, which Karapace, Redpanda and Apicurio (`/apis/ccompat/v7`)
//!   speak too. Read only: schemas are fetched by the id a message names.
//! * A message of a serializer starts with a zero byte and the schema's id (four bytes, big-endian); then comes an
//!   Avro datum, the JSON text of a JSON schema, or for Protobuf the place of its message type and the message.
//! * A schema never changes, so one that was read is kept. What could not be read is not asked again for a while: a
//!   topic of other binary data, or a registry that is down, must not cost a request for each message.
//! * A message whose schema cannot be read is shown as it is without a registry (base64), and the detail panel says
//!   why. Only the connect fails on a registry that does not answer or refuses the login: that is where it is set.

use crate::avro;
use crate::config::{RegistryConfig, Route, Tls, Verify};
use crate::records::{self, Shape, CELL_LIMIT};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use engine_driver_kit::BackendError;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use prost_reflect::{DynamicMessage, FileDescriptor, SerializeOptions};
use protox::file::{ChainFileResolver, File, FileResolver, GoogleFileResolver};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Read;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use ureq::http::Uri;
use ureq::tls::{Certificate, ClientCert, PrivateKey, RootCerts, TlsConfig};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

/// The whole of one request to the registry.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The most a schema may weigh.
const MAX_REPLY: u64 = 8 * 1024 * 1024;
/// How long a schema that could not be read, or a registry that does not answer, is not asked again.
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// How many ids the registry may not know within [`RETRY_AFTER`] before the messages are taken for other data.
const MAX_UNKNOWN: usize = 32;
/// The schemas kept; past it the kept ones are dropped.
const MAX_KEPT: usize = 2_000;
/// The schemas one schema may refer to, their own references included.
const MAX_REFERENCES: usize = 200;
/// The name the schema of a message has beside the files it imports.
const MAIN: &str = "tablex-message.proto";

/// Files that Confluent's serializers know without a reference to them.
const BUILT_IN: [(&str, &str); 2] = [
    (
        "confluent/meta.proto",
        "syntax = \"proto3\"; package confluent; import \"google/protobuf/descriptor.proto\";
         message Meta { string doc = 1; map<string, string> params = 2; repeated string tags = 3; }
         extend google.protobuf.FileOptions { Meta file_meta = 1088; }
         extend google.protobuf.MessageOptions { Meta message_meta = 1088; }
         extend google.protobuf.FieldOptions { Meta field_meta = 1088; }
         extend google.protobuf.EnumOptions { Meta enum_meta = 1088; }
         extend google.protobuf.EnumValueOptions { Meta enum_value_meta = 1088; }",
    ),
    (
        "confluent/type/decimal.proto",
        "syntax = \"proto3\"; package confluent.type; message Decimal { bytes value = 1; uint32 precision = 2; int32 scale = 3; }",
    ),
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Described {
    schema: String,
    /// Left out for Avro.
    #[serde(default)]
    schema_type: Option<String>,
    #[serde(default)]
    references: Vec<Reference>,
}

#[derive(Deserialize)]
struct Reference {
    name: String,
    subject: String,
    version: i64,
}

enum Loaded {
    Avro(avro::Schema),
    Protobuf(FileDescriptor),
    Json,
}

/// Why a schema was not read.
enum Failure {
    /// This one: the registry does not have it, or it cannot be understood.
    Schema(String),
    /// Any: no answer, a refused login, a server error.
    Registry(String),
}

#[derive(Default)]
struct Kept {
    schemas: HashMap<u32, Arc<Loaded>>,
    failed: HashMap<u32, (Instant, Arc<str>)>,
    down: Option<(Instant, Arc<str>)>,
}

pub(crate) struct Registry {
    agent: ureq::Agent,
    base: String,
    authorization: Option<String>,
    kept: Mutex<Kept>,
}

/// Sends the dial of the registry to the local end of the tunnel that `route=` names.
#[derive(Debug)]
struct Routed(Vec<Route>);

impl Resolver for Routed {
    fn resolve(&self, uri: &Uri, config: &ureq::config::Config, timeout: NextTimeout) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
        let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
        let Some(route) = self.0.iter().find(|route| route.real.1 == port && route.real.0.eq_ignore_ascii_case(host)) else {
            return DefaultResolver::default().resolve(uri, config, timeout);
        };
        let mut addresses = self.empty();
        let local: Vec<SocketAddr> = (route.local.0.as_str(), route.local.1).to_socket_addrs().map_err(ureq::Error::Io)?.collect();
        local.into_iter().take(16).for_each(|address| addresses.push(address));
        if addresses.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(addresses)
    }
}

fn read_file(path: &std::path::Path) -> Result<Vec<u8>, BackendError> {
    std::fs::read(path).map_err(|error| BackendError::with_code("connect.tls_config", format!("cannot read `{}`: {error}", path.display())))
}

/// The certificates the registry is checked against: the same as the brokers'. Its name is checked with `ca` too: the
/// client has no check of the chain alone.
fn tls_config(tls: &Tls) -> Result<TlsConfig, BackendError> {
    let mut builder = TlsConfig::builder();
    if tls.verify == Verify::None {
        builder = builder.disable_verification(true);
    } else {
        let roots: Vec<Certificate<'static>> = match &tls.ca_cert {
            Some(path) => crate::tls::certificates(path)?,
            None => rustls_native_certs::load_native_certs().certs,
        }
        .iter()
        .map(|certificate| Certificate::from_der(certificate.as_ref()).to_owned())
        .collect();
        builder = builder.root_certs(RootCerts::new_with_certs(&roots));
    }
    if let (Some(cert), Some(key)) = (&tls.client_cert, &tls.client_key) {
        let chain: Vec<_> = crate::tls::certificates(cert)?.iter().map(|certificate| Certificate::from_der(certificate.as_ref()).to_owned()).collect();
        let private = PrivateKey::from_pem(&read_file(key)?)
            .map_err(|_| BackendError::with_code("connect.tls_config", format!("`{}` holds no private key", key.display())))?;
        builder = builder.client_cert(Some(ClientCert::new_with_certs(&chain, private)));
    }
    Ok(builder.build())
}

/// The first bytes of a message a serializer wrote: the schema's id, and what follows it.
fn framed(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let (head, rest) = bytes.split_at_checked(5)?;
    (head[0] == 0).then(|| (u32::from_be_bytes([head[1], head[2], head[3], head[4]]), rest))
}

impl Registry {
    pub(crate) fn new(config: &RegistryConfig, routes: &[Route]) -> Result<Self, BackendError> {
        let mut builder = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // A redirect would take the login to another address.
            .max_redirects(0)
            .timeout_global(Some(TIMEOUT))
            .max_idle_age(Duration::from_secs(20))
            .user_agent("tablex-kafka-driver");
        if config.url.starts_with("https://") {
            builder = builder.tls_config(tls_config(&config.tls)?);
        }
        if !routes.is_empty() {
            // Through a tunnel, never through a proxy of the environment.
            builder = builder.proxy(None);
        }
        let authorization = config
            .login
            .as_ref()
            .map(|(user, password)| format!("Basic {}", B64.encode(format!("{user}:{password}"))));
        Ok(Self {
            agent: ureq::Agent::with_parts(builder.build(), DefaultConnector::new(), Routed(routes.to_vec())),
            base: config.url.clone(),
            authorization,
            kept: Mutex::default(),
        })
    }

    /// Fails when the registry does not answer or refuses the login.
    pub(crate) fn check(&self) -> Result<(), BackendError> {
        match self.get("/schemas/types") {
            // It answered: an older one does not know the path, and a login may be let read schemas and not list this.
            Ok(_) | Err(Failure::Schema(_)) => Ok(()),
            Err(Failure::Registry(why)) => Err(BackendError::with_code("connect.schema_registry", format!("the schema registry {}: {why}", self.base))),
        }
    }

    fn get(&self, path: &str) -> Result<String, Failure> {
        let mut request = self.agent.get(format!("{}{path}", self.base)).header("Accept", "application/vnd.schemaregistry.v1+json, application/json");
        if let Some(authorization) = &self.authorization {
            request = request.header("Authorization", authorization);
        }
        let mut reply = request.call().map_err(|error| Failure::Registry(format!("it does not answer: {error}")))?;
        let status = reply.status().as_u16();
        let mut body = Vec::new();
        reply
            .body_mut()
            .as_reader()
            .take(MAX_REPLY + 1)
            .read_to_end(&mut body)
            .map_err(|error| Failure::Registry(format!("its answer broke off: {error}")))?;
        let said = || {
            let message = serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|value| Some(value.get("message")?.as_str()?.chars().take(300).collect::<String>()));
            message.map(|message| format!(": {message}")).unwrap_or_default()
        };
        match status {
            200 if body.len() as u64 > MAX_REPLY => Err(Failure::Schema("the schema is too large".into())),
            200 => String::from_utf8(body).map_err(|_| Failure::Schema("the registry's answer is not text".into())),
            401 => Err(Failure::Registry(format!("it refused the login (HTTP 401){}", said()))),
            403 => Err(Failure::Schema(format!("the registry refused access (HTTP 403){}", said()))),
            404 => Err(Failure::Schema(format!("the registry does not have it{}", said()))),
            300..=399 => Err(Failure::Registry(format!("it answers with a redirect (HTTP {status}): give the address it leads to"))),
            _ => Err(Failure::Registry(format!("HTTP {status}{}", said()))),
        }
    }

    fn describe(&self, path: &str) -> Result<Described, Failure> {
        serde_json::from_str(&self.get(path)?).map_err(|_| Failure::Schema("the registry's answer is no schema".into()))
    }

    /// The schemas `references` name, each one's own before it: `(name, schema)`.
    fn referenced(&self, references: Vec<Reference>, read: &mut Vec<(String, String)>, asked: &mut Vec<(String, i64)>) -> Result<(), Failure> {
        for reference in references {
            let key = (reference.subject, reference.version);
            if asked.contains(&key) {
                continue;
            }
            if asked.len() >= MAX_REFERENCES {
                return Err(Failure::Schema(format!("the schema refers to more than {MAX_REFERENCES} others")));
            }
            let path = format!("/subjects/{}/versions/{}", utf8_percent_encode(&key.0, NON_ALPHANUMERIC), key.1);
            asked.push(key);
            let described = self.describe(&path)?;
            self.referenced(described.references, read, asked)?;
            read.push((reference.name, described.schema));
        }
        Ok(())
    }

    fn load(&self, id: u32) -> Result<Loaded, Failure> {
        let described = self.describe(&format!("/schemas/ids/{id}"))?;
        let kind = described.schema_type.unwrap_or_else(|| "AVRO".into());
        if kind == "JSON" {
            return Ok(Loaded::Json);
        }
        let mut references = Vec::new();
        self.referenced(described.references, &mut references, &mut Vec::new())?;
        match kind.as_str() {
            "AVRO" => {
                let references: Vec<String> = references.into_iter().map(|(_, schema)| schema).collect();
                avro::Schema::parse(&described.schema, &references).map(Loaded::Avro).map_err(Failure::Schema)
            }
            "PROTOBUF" => protobuf(described.schema, references).map(Loaded::Protobuf).map_err(Failure::Schema),
            other => Err(Failure::Schema(format!("its type {} is not one tablex reads", other.chars().take(40).collect::<String>()))),
        }
    }

    fn schema(&self, id: u32) -> Result<Arc<Loaded>, Arc<str>> {
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(schema) = kept.schemas.get(&id) {
            return Ok(Arc::clone(schema));
        }
        let now = Instant::now();
        let recent = |at: &Instant| now.duration_since(*at) < RETRY_AFTER;
        if let Some((_, why)) = kept.down.as_ref().filter(|(at, _)| recent(at)) {
            return Err(Arc::clone(why));
        }
        kept.failed.retain(|_, (at, _)| recent(at));
        if let Some((_, why)) = kept.failed.get(&id) {
            return Err(Arc::clone(why));
        }
        if kept.failed.len() >= MAX_UNKNOWN {
            return Err("not asked for: the registry could not give the schemas of many messages just now".into());
        }
        match self.load(id) {
            Ok(schema) => {
                if kept.schemas.len() >= MAX_KEPT {
                    kept.schemas.clear();
                }
                let schema = Arc::new(schema);
                kept.schemas.insert(id, Arc::clone(&schema));
                Ok(schema)
            }
            // The time is taken after the request: a slow failure is not over when it is noted.
            Err(Failure::Schema(why)) => {
                let why: Arc<str> = why.into();
                kept.failed.insert(id, (Instant::now(), Arc::clone(&why)));
                Err(why)
            }
            Err(Failure::Registry(why)) => {
                let why: Arc<str> = format!("the registry: {why}").into();
                kept.down = Some((Instant::now(), Arc::clone(&why)));
                Err(why)
            }
        }
    }

    /// The key or value `bytes` as the text of its cell and what it is; `None` when no serializer wrote it.
    pub(crate) fn show(&self, bytes: &[u8]) -> Option<(String, Shape)> {
        let (id, payload) = framed(bytes)?;
        let read = self.schema(id).and_then(|schema| {
            let (json, shape) = match schema.as_ref() {
                Loaded::Avro(schema) => (schema.json(payload, CELL_LIMIT).map_err(Arc::from)?, Shape::Avro(id)),
                Loaded::Protobuf(file) => (protobuf_json(file, payload).map_err(Arc::from)?, Shape::Protobuf(id)),
                Loaded::Json => return Ok((records::show(payload).0, Shape::JsonSchema(id))),
            };
            let (mut text, cut) = json;
            if cut {
                text.push_str(&format!("… ({} bytes, cut at {CELL_LIMIT})", bytes.len()));
            }
            Ok((text, shape))
        });
        Some(read.unwrap_or_else(|why: Arc<str>| (records::show(bytes).0, Shape::Unread(id, why))))
    }
}

/// The imports of a schema: the ones the registry gave, else the ones the serializers know.
struct Imports(HashMap<String, String>);

impl FileResolver for Imports {
    fn open_file(&self, name: &str) -> Result<File, protox::Error> {
        let source = self.0.get(name).map(String::as_str).or_else(|| BUILT_IN.iter().find(|(built_in, _)| *built_in == name).map(|(_, source)| *source));
        File::from_source(name, source.ok_or_else(|| protox::Error::file_not_found(name))?)
    }
}

fn protobuf(schema: String, references: Vec<(String, String)>) -> Result<FileDescriptor, String> {
    let mut resolver = ChainFileResolver::new();
    resolver.add(Imports(references.into_iter().chain([(MAIN.to_owned(), schema)]).collect()));
    resolver.add(GoogleFileResolver::new());
    let mut compiler = protox::Compiler::with_file_resolver(resolver);
    compiler.include_imports(true);
    compiler.open_file(MAIN).map_err(|error| format!("its Protobuf schema cannot be read: {error}"))?;
    compiler.descriptor_pool().get_file_by_name(MAIN).ok_or_else(|| "its Protobuf schema is empty".to_owned())
}

/// The message after its place in the file: how many numbers follow, then which message, which one nested in it, and so
/// on. A lone zero is the first message.
fn protobuf_json(file: &FileDescriptor, mut payload: &[u8]) -> Result<(String, bool), String> {
    const BROKEN: &str = "the message does not say which type of its schema it is";
    let mut place = || avro::varint(&mut payload).and_then(|number| usize::try_from(number).ok()).ok_or(BROKEN);
    let count = place()?;
    if count > 64 {
        return Err(BROKEN.into());
    }
    let first = if count == 0 { 0 } else { place()? };
    let unknown = || "the message is of a type its schema does not have".to_owned();
    let mut descriptor = file.messages().nth(first).ok_or_else(unknown)?;
    for _ in 1..count {
        let index = place()?;
        let nested = descriptor.child_messages().nth(index).ok_or_else(unknown)?;
        descriptor = nested;
    }
    let message = DynamicMessage::decode(descriptor, payload).map_err(|error| format!("the message does not fit its schema: {error}"))?;
    let options = SerializeOptions::new().use_proto_field_name(true).stringify_64_bit_integers(false).skip_default_fields(false);
    let mut out = Vec::new();
    message
        .serialize_with_options(&mut serde_json::Serializer::new(&mut out), &options)
        .map_err(|error| format!("the message cannot be written as JSON: {error}"))?;
    let mut text = String::from_utf8(out).map_err(|_| "the message holds text that is not UTF-8".to_owned())?;
    let cut = text.len() > CELL_LIMIT;
    if cut {
        text.truncate((0..=CELL_LIMIT).rev().find(|end| text.is_char_boundary(*end)).unwrap_or(0));
    }
    Ok((text, cut))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::Config;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// A registry on a local port that knows `replies` (path, status, body); it keeps what it was asked.
    pub(crate) struct FakeRegistry {
        pub port: u16,
        pub asked: Arc<Mutex<Vec<String>>>,
    }

    impl FakeRegistry {
        pub(crate) fn start(replies: Vec<(&'static str, u16, String)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let asked = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&asked);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    let Some(Ok(first)) = lines.next() else { continue };
                    let path = first.split(' ').nth(1).unwrap_or_default().to_owned();
                    let headers: Vec<String> = lines.map_while(Result::ok).take_while(|line| !line.is_empty()).collect();
                    let login = headers.iter().find_map(|line| line.to_ascii_lowercase().starts_with("authorization:").then(|| line[14..].trim().to_owned()));
                    log.lock().unwrap().push(login.map_or_else(|| path.clone(), |login| format!("{path} {login}")));
                    let (status, body) = replies
                        .iter()
                        .find(|(known, ..)| *known == path)
                        .map_or((404, r#"{"error_code":40403,"message":"Schema not found"}"#.to_owned()), |(_, status, body)| (*status, body.clone()));
                    let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                }
            });
            Self { port, asked }
        }

        pub(crate) fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
    }

    pub(crate) fn reply(schema: &str, kind: Option<&str>, references: &[(&str, &str, i64)]) -> String {
        let mut reply = serde_json::json!({ "schema": schema });
        if let Some(kind) = kind {
            reply["schemaType"] = kind.into();
        }
        if !references.is_empty() {
            reply["references"] = references.iter().map(|(name, subject, version)| serde_json::json!({ "name": name, "subject": subject, "version": version })).collect();
        }
        reply.to_string()
    }

    pub(crate) fn frame(id: u32, payload: &[u8]) -> Vec<u8> {
        [&[0][..], &id.to_be_bytes(), payload].concat()
    }

    fn registry(options: &str) -> Registry {
        let config = Config::parse(&format!("kafka://b:9092?{options}")).unwrap();
        Registry::new(config.registry.as_ref().unwrap(), &config.routes).unwrap()
    }

    const PROTO: &str = r#"syntax = "proto3"; package shop;
        import "common/money.proto"; import "google/protobuf/timestamp.proto"; import "confluent/meta.proto";
        message Order {
          int64 id = 1; string customer = 2 [(confluent.field_meta).doc = "who"]; shop.Money total = 3; repeated string tags = 4;
          enum State { NEW = 0; PAID = 1; } State state = 5; google.protobuf.Timestamp at = 6; bool gift = 7;
          message Line { string sku = 1; }
        }
        message Other { string name = 1; }"#;

    #[test]
    fn avro_protobuf_and_json_messages_are_shown_as_json_and_each_schema_is_asked_for_once() {
        let server = FakeRegistry::start(vec![
            ("/schemas/ids/1", 200, reply(r#"{"type":"record","name":"User","fields":[{"name":"name","type":"string"},{"name":"home","type":"Address"}]}"#, None, &[("Address", "ad/dress", 3)])),
            ("/subjects/ad%2Fdress/versions/3", 200, reply(r#"{"type":"record","name":"Address","fields":[{"name":"city","type":"string"}]}"#, None, &[])),
            ("/schemas/ids/2", 200, reply(PROTO, Some("PROTOBUF"), &[("common/money.proto", "money", 1)])),
            ("/subjects/money/versions/1", 200, reply(r#"syntax = "proto3"; package shop; message Money { string currency = 1; int64 units = 2; }"#, Some("PROTOBUF"), &[])),
            ("/schemas/ids/3", 200, reply(r#"{"type":"object"}"#, Some("JSON"), &[])),
        ]);
        let registry = registry(&format!("schema_registry=http://127.0.0.1:{}/&schema_registry_user=key&schema_registry_password=s%26cret", server.port));
        let avro = frame(1, b"\x06Ada\x06Hue");
        for _ in 0..2 {
            assert_eq!(registry.show(&avro).unwrap(), (r#"{"name":"Ada","home":{"city":"Hue"}}"#.to_owned(), Shape::Avro(1)));
        }
        // id 7, customer "Ada", total {USD, 12}, tags [x, y], state PAID, at 1 s; the first message of the file, both ways.
        let order = b"\x08\x07\x12\x03Ada\x1a\x07\x0a\x03USD\x10\x0c\x22\x01x\x22\x01y\x28\x01\x32\x02\x08\x01";
        let shown = r#"{"id":7,"customer":"Ada","total":{"currency":"USD","units":12},"tags":["x","y"],"state":"PAID","at":"1970-01-01T00:00:01Z","gift":false}"#;
        for place in [&[0u8][..], &[2, 0]] {
            assert_eq!(registry.show(&frame(2, &[place, order].concat())).unwrap(), (shown.to_owned(), Shape::Protobuf(2)));
        }
        // The second message, and the message nested in the first.
        assert_eq!(registry.show(&frame(2, b"\x02\x02\x0a\x01z")).unwrap().0, r#"{"name":"z"}"#);
        assert_eq!(registry.show(&frame(2, b"\x04\x00\x00\x0a\x01q")).unwrap().0, r#"{"sku":"q"}"#);
        assert_eq!(registry.show(&frame(3, br#"{"a":1}"#)).unwrap(), (r#"{"a":1}"#.to_owned(), Shape::JsonSchema(3)));
        // What no serializer wrote is left alone.
        assert!(registry.show(b"{\"a\":1}").is_none() && registry.show(&[0, 1]).is_none() && registry.show(b"").is_none());
        let login = format!(" Basic {}", B64.encode("key:s&cret"));
        assert_eq!(
            server.asked(),
            ["/schemas/ids/1", "/subjects/ad%2Fdress/versions/3", "/schemas/ids/2", "/subjects/money/versions/1", "/schemas/ids/3"].map(|path| format!("{path}{login}"))
        );
    }

    #[test]
    fn a_message_whose_schema_cannot_be_read_stays_base64_and_says_why() {
        let server = FakeRegistry::start(vec![
            ("/schemas/ids/1", 200, reply("\"string\"", None, &[])),
            ("/schemas/ids/2", 200, reply("message {", Some("PROTOBUF"), &[])),
            ("/schemas/ids/3", 200, reply("x", Some("THRIFT"), &[])),
            ("/schemas/ids/4", 200, "<html>".into()),
        ]);
        let registry = registry(&format!("schema_registry=http://127.0.0.1:{}", server.port));
        let why = |id: u32, payload: &[u8]| {
            let bytes = frame(id, payload);
            let (text, shape) = registry.show(&bytes).unwrap();
            assert_eq!(text, records::show(&bytes).0);
            match shape {
                Shape::Unread(shown, why) if shown == id => why.to_string(),
                other => panic!("{other:?}"),
            }
        };
        assert!(why(1, b"\x10").contains("ends before"));
        assert!(why(2, b"\0").contains("Protobuf schema cannot be read"));
        assert!(why(3, b"").contains("THRIFT"));
        assert!(why(4, b"").contains("no schema"));
        assert!(why(9, b"").contains("does not have it: Schema not found"));
        let asked = server.asked().len();
        assert!(why(9, b"\x01").contains("does not have it"));
        assert_eq!(server.asked().len(), asked, "a schema that failed is not asked for again right away");
        // A topic of other data: the registry is left alone after some.
        for id in 1000..1200 {
            why(id, b"");
        }
        assert!(server.asked().len() <= asked + MAX_UNKNOWN);
        assert!(why(5000, b"").contains("many messages"));
        // A schema already read still works.
        assert_eq!(registry.show(&frame(1, b"\x02k")).unwrap().0, "\"k\"");
    }

    #[test]
    fn a_registry_that_is_down_or_refuses_the_login_fails_the_connect_and_is_not_asked_for_every_message() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let down = registry(&format!("schema_registry=http://127.0.0.1:{closed}"));
        let error = down.check().unwrap_err();
        assert_eq!(error.code.as_deref(), Some("connect.schema_registry"));
        assert!(error.message.contains("does not answer") && error.message.contains(&closed.to_string()), "{}", error.message);
        assert!(matches!(down.show(&frame(1, b"")).unwrap().1, Shape::Unread(1, _)));

        let refusing = FakeRegistry::start(vec![
            ("/schemas/types", 401, r#"{"message":"Unauthorized"}"#.into()),
            ("/schemas/ids/1", 401, String::new()),
            ("/schemas/ids/2", 200, reply("\"int\"", None, &[])),
        ]);
        let registry = registry(&format!("schema_registry=http://127.0.0.1:{}&schema_registry_user=u&schema_registry_password=hunter2", refusing.port));
        let error = registry.check().unwrap_err();
        assert!(error.message.contains("refused the login (HTTP 401): Unauthorized") && !error.message.contains("hunter2"), "{}", error.message);
        registry.show(&frame(1, b""));
        let asked = refusing.asked().len();
        assert!(matches!(registry.show(&frame(2, b"\x02")).unwrap().1, Shape::Unread(2, _)));
        assert_eq!(refusing.asked().len(), asked);
        // One that does not list the types, or not to this login, is there all the same.
        let old = FakeRegistry::start(vec![]);
        self::registry(&format!("schema_registry=http://127.0.0.1:{}", old.port)).check().unwrap();
    }

    #[test]
    fn a_route_takes_the_registry_through_the_tunnel() {
        let server = FakeRegistry::start(vec![("/base/schemas/ids/1", 200, reply("\"int\"", None, &[]))]);
        let registry = registry(&format!("schema_registry=http://registry.internal:8081/base&route=registry.internal:8081%3E127.0.0.1:{}", server.port));
        registry.check().unwrap();
        assert_eq!(registry.show(&frame(1, b"\x08")).unwrap().0, "4");
        assert_eq!(server.asked(), ["/base/schemas/types", "/base/schemas/ids/1"]);
    }
}
