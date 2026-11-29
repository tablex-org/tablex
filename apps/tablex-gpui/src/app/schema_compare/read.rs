//! Reading a schema for a compare: the names of its tables and views, then each one described, off the UI thread.
//!
//! **Dedicated sessions.** Each side is read on a session of its own (`secondary_session_spec`: the connection's credentials, TLS and
//! SSH tunnel), never the user's: a driver keeps one metadata connection per session, and a read of thousands of tables must not
//! queue behind (or in front of) what the user runs. The session goes when the read ends, fails or is cancelled.
//!
//! The objects are listed with the navigator's own request (a page at a time) and described one after the other with the driver's
//! `describe_object`; Cancel is a flag looked at between two calls, and the session is dropped on the way out. The source is read
//! whole; of the target only the tables the source also has are described (the rest are names, which is all a drop needs).

use std::sync::atomic::{AtomicBool, Ordering};

use engine_driver_api::sql::TableProperties;
use engine_driver_host::DriverSession;

use super::super::data_transfer::Namespace;
use super::super::structure_edit::apply::SessionSpec;
use crate::connections::ConnectionKind;
use crate::navigator::{sql_driver, LoadRequest, ObjectGroup};
use crate::sql_ddl::compare::{CompareOptions, SchemaSnapshot, SnapObject};
use crate::sql_ddl::NameRules;

/// What the compare asks of a side: its tables and views, and a description of each.
pub(in crate::app) trait SchemaReader: Send {
    /// `(name, is_view)` of the tables and views of the namespace.
    fn list(&mut self) -> Result<Vec<(String, bool)>, String>;
    /// `None`: the object is gone (dropped since the list was read).
    fn describe(&mut self, name: &str) -> Result<Option<TableProperties>, String>;
}

#[cfg(test)]
pub(in crate::app) type InjectedReader = dyn Fn(&Namespace) -> Box<dyn SchemaReader> + Send + Sync;

/// How to open the session of one side.
pub(in crate::app) enum ReaderSource {
    Driver(Box<SessionSpec>),
    #[cfg(test)]
    Injected(std::sync::Arc<InjectedReader>),
}

impl ReaderSource {
    fn open(self, namespace: &Namespace, kind: ConnectionKind) -> Result<Box<dyn SchemaReader>, String> {
        match self {
            Self::Driver(spec) => Ok(Box::new(DriverReader::open(*spec, namespace.clone(), kind)?)),
            #[cfg(test)]
            Self::Injected(make) => Ok(make(namespace)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Side {
    Source,
    Target,
}

/// How far a read is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct Progress {
    pub(in crate::app) side: Side,
    pub(in crate::app) done: usize,
    pub(in crate::app) total: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) enum ReadFail {
    Cancelled,
    Failed(String),
}

impl From<String> for ReadFail {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// One side of a read: where it is and what it is.
pub(in crate::app) struct SideRead {
    pub(in crate::app) source: ReaderSource,
    pub(in crate::app) namespace: Namespace,
    pub(in crate::app) kind: ConnectionKind,
}

/// Reads both sides on sessions opened here, and drops them when it returns. `progress` hears "N of M tables" of the side being read.
pub(in crate::app) fn read_sides(
    source: SideRead,
    target: SideRead,
    rules: NameRules,
    options: &CompareOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<(SchemaSnapshot, SchemaSnapshot), ReadFail> {
    let mut source_reader = source.source.open(&source.namespace, source.kind)?;
    let source_snapshot = read_side(&mut *source_reader, source.kind, &source.namespace, None, rules, options, cancel, &mut |done, total| progress(Progress { side: Side::Source, done, total }))?;
    drop(source_reader);
    let wanted: Vec<&str> = source_snapshot.objects.keys().map(String::as_str).collect();
    let mut target_reader = target.source.open(&target.namespace, target.kind)?;
    let target_snapshot =
        read_side(&mut *target_reader, target.kind, &target.namespace, Some((&wanted, rules)), rules, options, cancel, &mut |done, total| progress(Progress { side: Side::Target, done, total }))?;
    Ok((source_snapshot, target_snapshot))
}

/// Reads one side: every object when `only` is `None`, else the ones whose name `only` holds are described and the others kept as names.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn read_side(
    reader: &mut dyn SchemaReader,
    kind: ConnectionKind,
    namespace: &Namespace,
    only: Option<(&[&str], NameRules)>,
    _rules: NameRules,
    options: &CompareOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<SchemaSnapshot, ReadFail> {
    let check = || if cancel.load(Ordering::Acquire) { Err(ReadFail::Cancelled) } else { Ok(()) };
    check()?;
    let mut listed = reader.list()?;
    listed.retain(|(_, view)| if *view { options.views } else { options.tables });
    let held: Option<std::collections::HashSet<String>> = only.map(|(names, rules)| names.iter().map(|name| fold(rules, name)).collect());
    let describes = |name: &str| match (&held, only) {
        (Some(held), Some((_, rules))) => held.contains(&fold(rules, name)),
        _ => true,
    };
    let total = listed.iter().filter(|(name, _)| describes(name)).count();
    progress(0, total);
    let mut objects = std::collections::BTreeMap::new();
    let mut done = 0;
    for (name, view) in listed {
        check()?;
        if !describes(&name) {
            objects.insert(name, SnapObject { view, properties: None });
            continue;
        }
        let properties = reader.describe(&name).map_err(|error| ReadFail::Failed(format!("{name}: {error}")))?;
        done += 1;
        progress(done, total);
        // Gone since it was listed: not part of the snapshot.
        if let Some(properties) = properties {
            objects.insert(name, SnapObject { view, properties: Some(properties) });
        }
    }
    Ok(SchemaSnapshot { kind, qualifier: crate::sql_ddl::compare::qualifier_of(kind, &namespace.database, &namespace.schema), objects })
}

fn fold(rules: NameRules, name: &str) -> String {
    if rules.ignore_case {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    }
}

// ---- the driver ----------------------------------------------------------------------------------------

struct DriverReader {
    session: DriverSession,
    namespace: Namespace,
    supports_schemas: bool,
    /// This session's own SSH tunnel; declared last, it goes after the session has disconnected through it.
    _tunnel: Option<engine_connect::connect::LiveTunnel>,
}

impl DriverReader {
    fn open(spec: SessionSpec, namespace: Namespace, kind: ConnectionKind) -> Result<Self, String> {
        let (session, tunnel) = spec.open()?;
        let supports_schemas = supports_schemas(&session, kind);
        Ok(Self { session, namespace, supports_schemas, _tunnel: tunnel })
    }
}

/// Whether the session's namespaces are schemas: the connect reply's dialect, else the driver's static one, else what the kind
/// says (the same order the navigator uses).
pub(in crate::app) fn supports_schemas(session: &DriverSession, kind: ConnectionKind) -> bool {
    session
        .connection_dialect()
        .or(session.capabilities().sql_dialect.as_ref())
        .map_or(kind == ConnectionKind::Postgres, |dialect| dialect.supports_schemas)
}

fn node_name(node: &engine_driver_api::NavigatorNode) -> &str {
    node.payload.get("object").and_then(serde_json::Value::as_str).filter(|name| !name.is_empty()).unwrap_or(&node.label)
}

/// The names of the tables and views of `namespace`, a page of the navigator at a time.
pub(in crate::app) fn list_objects(session: &mut DriverSession, namespace: &Namespace, supports_schemas: bool) -> Result<Vec<(String, bool)>, String> {
    let load = LoadRequest::Objects { connection: namespace.connection.clone(), database: namespace.database.clone(), schema: namespace.schema.clone(), group: ObjectGroup::Tables };
    let request = sql_driver::catalog_request(&load, supports_schemas, None).ok_or("This driver does not list its tables.")?;
    let nodes = sql_driver::collect_pages(request, false, |request| {
        let json = serde_json::to_string(request).map_err(|error| error.to_string())?;
        session.list_nav_nodes(&json).map_err(|error| crate::sessions::redact_secrets(&error.to_string()))
    })
    .map_err(|error| error.to_string())?;
    Ok(nodes.iter().filter(|node| node.kind == "table" || node.kind == "view").map(|node| (node_name(node).to_owned(), node.kind == "view")).collect())
}

/// What the driver says of one table or view; `None`: it is gone.
pub(in crate::app) fn describe_one(session: &DriverSession, namespace: &Namespace, supports_schemas: bool, name: &str) -> Result<Option<TableProperties>, String> {
    let mut request = serde_json::json!({ "object": name });
    if !namespace.database.is_empty() {
        request["database"] = namespace.database.clone().into();
    }
    if supports_schemas && !namespace.schema.is_empty() {
        request["schema"] = namespace.schema.clone().into();
    }
    match session.describe_object(&request) {
        Ok(described) => serde_json::from_value(described).map(Some).map_err(|error| error.to_string()),
        Err(engine_driver_host::LoaderError::DriverRejected { code, .. }) if code == engine_driver_api::sql::codes::DESCRIBE_NOT_FOUND => Ok(None),
        Err(error) => Err(crate::sessions::redact_secrets(&error.to_string())),
    }
}

/// Whether the session's namespaces are schemas (see below).
#[cfg(test)]
pub(in crate::app) fn session_supports_schemas(session: &DriverSession, kind: ConnectionKind) -> bool {
    supports_schemas(session, kind)
}

impl SchemaReader for DriverReader {
    fn list(&mut self) -> Result<Vec<(String, bool)>, String> {
        list_objects(&mut self.session, &self.namespace, self.supports_schemas)
    }

    fn describe(&mut self, name: &str) -> Result<Option<TableProperties>, String> {
        describe_one(&self.session, &self.namespace, self.supports_schemas, name)
    }
}

impl Drop for DriverReader {
    fn drop(&mut self) {
        let _ = self.session.disconnect();
    }
}
