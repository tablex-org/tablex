//! The settings an AI agent may ask to change for the user ("don't ask me anything for any query on
//! testing"): the model both `tablex-mcp` and the app share.
//!
//! * [`State`] is everything the settings say about how agents are asked (the global level, where
//!   the question goes, the wait limit, each connection type's and each sidebar folder's level and
//!   access, each connection's own level, access and production databases), read from the files
//!   ([`State::read`], for `tablex-mcp`, which never writes them) or from the app's own models
//!   ([`State::new`]).
//! * [`Change`] is one change, as it travels on the app channel; [`State::plan`] checks a list of them
//!   exactly as the controls of the app do (no `never` for everything or on a production type) and
//!   resolves each target by id or by name.
//! * [`assess`] compares two states: the plain before → after list of what changes, and whether any
//!   of it **loosens** protection (fewer questions, more access, a production database removed, a
//!   longer wait, asking only in the client). A change that loosens must be approved by the user
//!   in the app, whatever the "Ask for agent approvals in" setting says; one that only tightens is
//!   applied at once. The app computes this itself from its own state: nothing the MCP server says
//!   about a change is trusted.

use crate::profile::{
    approval_of, resolve_approval_with_source, AgentLevel, ApprovalLevel, ApprovalRoute, ApprovalSource, ConnectionProfile,
    ConnectionType, OverrideValue, Overrides, ProfileError, ProfileSettings, AGENT_ACCESS, AGENT_CHANGES,
    AGENT_PRODUCTION_DATABASES,
};
use crate::sidebar_groups::{Folder, Layout};
use engine_agent::AgentAccess;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One change an agent asks for. The ids are the stored ones; `target` is an id or a name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "set", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// The global level (`every`, `schema_and_dangerous`, `dangerous`).
    GlobalLevel { level: String },
    /// Where a question goes (`client_then_app`, `app_only`, `client_only`).
    AskIn { route: String },
    /// The longest wait for an approval in minutes (5, 10, 15, 30, or 0 for no limit).
    ApprovalWait { minutes: u32 },
    /// A connection type's level (`default` clears it).
    TypeLevel { target: String, level: String },
    /// A connection type's default agent access (`off`, `schema`, `read`, `read_write`).
    TypeAccess { target: String, access: String },
    /// A sidebar folder's level (`default` clears it).
    FolderLevel { target: String, level: String },
    /// A connection's own level (`default` clears it).
    ConnectionLevel { target: String, level: String },
    /// A connection's own agent access (`default` clears it).
    ConnectionAccess { target: String, access: String },
    /// The databases of a connection that count as production (empty clears them).
    ProductionDatabases { target: String, databases: Vec<String> },
}

/// A [`Change`] with its target resolved to an id and its values parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    GlobalLevel(ApprovalLevel),
    AskIn(ApprovalRoute),
    ApprovalWait(Option<u32>),
    TypeLevel { id: String, level: Option<ApprovalLevel> },
    TypeAccess { id: String, access: AgentLevel },
    FolderLevel { id: String, level: Option<ApprovalLevel> },
    ConnectionLevel { id: String, level: Option<ApprovalLevel> },
    ConnectionAccess { id: String, access: Option<AgentLevel> },
    ProductionDatabases { id: String, names: Vec<String> },
}

/// A saved connection as the agent settings see it.
#[derive(Debug, Clone, PartialEq)]
pub struct Conn {
    /// The id as `list_connections` spells it (lower case).
    pub id: String,
    pub name: String,
    pub type_id: String,
    /// The sidebar folder it is in.
    pub folder: Option<String>,
    pub overrides: Overrides,
}

#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub global_level: ApprovalLevel,
    pub route: ApprovalRoute,
    /// Minutes; `None` is no limit.
    pub wait_minutes: Option<u32>,
    pub global_access: AgentLevel,
    pub types: Vec<ConnectionType>,
    pub folders: Vec<Folder>,
    pub connections: Vec<Conn>,
}

/// What a connection ends up with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
    pub level: ApprovalLevel,
    pub source: ApprovalSource,
    /// The name of the folder or type the level comes from.
    pub source_name: Option<String>,
    pub access: AgentAccess,
    pub production_databases: Vec<String>,
    pub production: bool,
}

impl State {
    /// A state from the app's own models.
    pub fn new(
        global_level: ApprovalLevel,
        route: ApprovalRoute,
        wait_minutes: Option<u32>,
        global_access: AgentLevel,
        types: Vec<ConnectionType>,
        layout: Layout,
        records: &[(String, String, String, String)],
    ) -> Self {
        let connections = records
            .iter()
            .map(|(id, name, type_id, overrides_json)| {
                let id = crate::records::display_connection_id(id);
                Conn {
                    folder: layout.placements.get(&id.to_ascii_lowercase()).cloned(),
                    id,
                    name: name.clone(),
                    type_id: type_id.clone(),
                    overrides: Overrides::from_json(overrides_json),
                }
            })
            .collect();
        Self { global_level, route, wait_minutes, global_access, types, folders: layout.folders, connections }
    }

    /// A state from the files `tablex-mcp` reads: the settings file at `settings`, the sidebar file
    /// and the connection store.
    pub fn read(settings: Option<&Path>) -> Result<Self, ProfileError> {
        let profile = match settings {
            Some(path) => ProfileSettings::load(path)?,
            None => ProfileSettings::default(),
        };
        let records: Vec<(String, String, String, String)> = engine_storage::connection::list_connections()
            .unwrap_or_default()
            .into_iter()
            .map(|record| (record.id, record.name, record.connection_type, record.overrides_json))
            .collect();
        Ok(Self::new(
            profile.agent_changes(),
            crate::profile::read_approval_route(settings),
            crate::profile::read_approval_wait(settings).map(|wait| (wait.as_secs() / 60) as u32),
            profile.globals().agent_access,
            profile.connection_types.clone(),
            crate::sidebar_groups::layout(),
            &records,
        ))
    }

    fn folder(&self, id: &str) -> Option<&Folder> {
        self.folders.iter().find(|folder| folder.id == id)
    }

    /// The names of the folders around a folder, outermost first (cycles cut).
    pub fn folder_path(&self, id: &str) -> Vec<String> {
        let mut path = Vec::new();
        let mut next = Some(id.to_owned());
        while let Some(current) = next.take() {
            let Some(folder) = self.folder(&current) else { break };
            if path.len() >= 16 {
                break;
            }
            path.push(folder.name.clone());
            next = folder.parent.clone();
        }
        path.reverse();
        path
    }

    /// The nearest folder around a connection that sets a level, and that level.
    fn folder_level(&self, connection: &Conn) -> Option<(&Folder, Option<ApprovalLevel>)> {
        let mut next = connection.folder.as_deref();
        for _ in 0..16 {
            let folder = self.folder(next?)?;
            if folder.level.is_some() {
                return Some((folder, approval_of(folder.level.as_deref())));
            }
            next = folder.parent.as_deref();
        }
        None
    }

    pub fn effective(&self, connection: &Conn) -> Effective {
        let profile = ConnectionProfile { type_id: connection.type_id.clone(), overrides: connection.overrides.clone() };
        let info = ConnectionType::agent_info_in(&self.types, &connection.type_id, self.global_access);
        let folder = self.folder_level(connection);
        let kind = crate::profile::find_type(&self.types, &connection.type_id);
        let (level, source) = resolve_approval_with_source(
            profile.overrides.agent_changes(),
            folder.and_then(|(_, level)| level),
            kind.and_then(ConnectionType::approval),
            self.global_level,
            info.production,
        );
        let source_name = match source {
            ApprovalSource::Folder => folder.map(|(folder, _)| folder.name.clone()),
            ApprovalSource::Type => kind.map(|ty| ty.name.clone()),
            _ => None,
        };
        Effective {
            level,
            source,
            source_name,
            access: AgentAccess::effective(profile.agent_level().map(AgentLevel::access), &info),
            production_databases: profile.overrides.production_databases(),
            production: info.production,
        }
    }

    /// What `get_agent_settings` tells an agent: the global settings, each type and folder with its own
    /// level, and every connection with the level that applies and where it comes from. No secret is
    /// in it (no address, no password).
    pub fn describe(&self) -> serde_json::Value {
        use serde_json::json;
        let short = |text: &str| -> String { text.chars().filter(|ch| !ch.is_control()).take(128).collect() };
        let own = |stored: Option<&str>| level_text(stored);
        let types: Vec<_> = self
            .types
            .iter()
            .map(|ty| {
                let info = ConnectionType::agent_info_in(&self.types, &ty.id, self.global_access);
                json!({
                    "id": short(&ty.id),
                    "name": short(&ty.name),
                    "production": info.production,
                    "level": own(ty.agent_changes.as_deref()),
                    "agent_access": ty.agent_access.id(),
                    "connections": self.connections.iter().filter(|conn| conn.type_id == ty.id).count(),
                })
            })
            .collect();
        let folders: Vec<_> = self
            .folders
            .iter()
            .map(|folder| {
                json!({
                    "id": short(&folder.id),
                    "name": short(&folder.name),
                    "path": self.folder_path(&folder.id).iter().map(|name| short(name)).collect::<Vec<_>>(),
                    "level": own(folder.level.as_deref()),
                })
            })
            .collect();
        let connections: Vec<_> = self
            .connections
            .iter()
            .map(|conn| {
                let effective = self.effective(conn);
                let type_name = crate::profile::find_type(&self.types, &conn.type_id).map(|ty| ty.name.clone());
                json!({
                    "id": short(&conn.id),
                    "name": short(&conn.name),
                    "connection_type": type_name.as_deref().map(short),
                    "folder": conn.folder.as_deref().map(|id| self.folder_path(id)).unwrap_or_default().iter().map(|name| short(name)).collect::<Vec<_>>(),
                    "level": effective.level.id(),
                    "source": effective.source.id(),
                    "source_name": effective.source_name.as_deref().map(short),
                    "own_level": own(conn.overrides.get(AGENT_CHANGES).map(|value| match value {
                        OverrideValue::Text(id) => id.as_str(),
                        _ => "",
                    })),
                    "agent_access": effective.access.to_string(),
                    "own_agent_access": own_access_of(&conn.overrides).unwrap_or_else(|| "default".into()),
                    "production": effective.production,
                    "production_databases": effective.production_databases.iter().map(|name| short(name)).collect::<Vec<_>>(),
                })
            })
            .collect();
        json!({
            "global": {
                "level": self.global_level.id(),
                "ask_in": self.route.id(),
                "approval_wait_minutes": self.wait_minutes.unwrap_or(0),
                "default_agent_access": self.global_access.id(),
            },
            "connection_types": types,
            "folders": folders,
            "connections": connections,
            "levels": "every: all changes are asked about; schema_and_dangerous: CREATE/ALTER and dangerous ones; dangerous: only dangerous ones (default); never: nothing is asked (not for Production). approval_wait_minutes 0 is no limit.",
        })
    }

    // ---- targets

    fn find<'a, T>(
        items: impl Iterator<Item = &'a T>,
        target: &str,
        id: impl Fn(&T) -> &str,
        name: impl Fn(&T) -> &str,
        what: &str,
    ) -> Result<&'a T, String> {
        let wanted = target.trim();
        let items: Vec<&T> = items.collect();
        if let Some(found) = items.iter().find(|item| id(item).eq_ignore_ascii_case(wanted)) {
            return Ok(found);
        }
        let named: Vec<&&T> = items.iter().filter(|item| name(item).trim().eq_ignore_ascii_case(wanted)).collect();
        match named.as_slice() {
            [only] => Ok(only),
            [] => {
                let known: Vec<String> = items.iter().take(30).map(|item| format!("`{}`", name(item))).collect();
                Err(format!("no {what} is `{wanted}`; the ones there are: {}", known.join(", ")))
            }
            _ => Err(format!("more than one {what} is named `{wanted}`; use its id")),
        }
    }

    fn type_id(&self, target: &str) -> Result<String, String> {
        Self::find(self.types.iter(), target, |ty| &ty.id, |ty| &ty.name, "connection type").map(|ty| ty.id.clone())
    }

    fn folder_id(&self, target: &str) -> Result<String, String> {
        Self::find(self.folders.iter(), target, |folder| &folder.id, |folder| &folder.name, "sidebar folder")
            .map(|folder| folder.id.clone())
    }

    fn connection_id(&self, target: &str) -> Result<String, String> {
        Self::find(self.connections.iter(), target, |conn| &conn.id, |conn| &conn.name, "connection")
            .map(|conn| conn.id.clone())
    }

    fn is_production_type(&self, type_id: &str) -> bool {
        ConnectionType::agent_info_in(&self.types, type_id, self.global_access).production
    }

    /// Checks `changes` the way the controls of the app do and applies them, one after the other,
    /// to a copy: the new state and what each change resolved to.
    pub fn plan(&self, changes: &[Change]) -> Result<(State, Vec<Resolved>), String> {
        let mut after = self.clone();
        let mut resolved = Vec::with_capacity(changes.len());
        for change in changes {
            resolved.push(after.apply(change)?);
        }
        Ok((after, resolved))
    }

    fn level_of(text: &str) -> Result<Option<ApprovalLevel>, String> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("default") {
            return Ok(None);
        }
        ApprovalLevel::from_id(text).map(Some).ok_or_else(|| {
            format!("`{text}` is not a level: use every, schema_and_dangerous, dangerous, never or default")
        })
    }

    fn access_of(text: &str) -> Result<Option<AgentLevel>, String> {
        let text = text.trim();
        if text.eq_ignore_ascii_case("default") {
            return Ok(None);
        }
        AgentLevel::from_id(text)
            .map(Some)
            .ok_or_else(|| format!("`{text}` is not an agent access: use off, schema, read, read_write or default"))
    }

    fn apply(&mut self, change: &Change) -> Result<Resolved, String> {
        match change {
            Change::GlobalLevel { level } => {
                let level = Self::level_of(level)?
                    .filter(|level| *level != ApprovalLevel::Never)
                    .ok_or("the level for every connection is every, schema_and_dangerous or dangerous: never is for a connection type, a folder or a connection")?;
                self.global_level = level;
                Ok(Resolved::GlobalLevel(level))
            }
            Change::AskIn { route } => {
                let route = ApprovalRoute::from_id(route.trim()).ok_or_else(|| {
                    format!("`{route}` is not a place: use client_then_app, app_only or client_only")
                })?;
                self.route = route;
                Ok(Resolved::AskIn(route))
            }
            Change::ApprovalWait { minutes } => {
                let wait = match *minutes {
                    0 => None,
                    minutes if crate::profile::APPROVAL_WAIT_CHOICES.contains(&minutes) => Some(minutes),
                    other => return Err(format!("{other} minutes is not a choice: use 5, 10, 15, 30 or 0 for no limit")),
                };
                self.wait_minutes = wait;
                Ok(Resolved::ApprovalWait(wait))
            }
            Change::TypeLevel { target, level } => {
                let id = self.type_id(target)?;
                let level = Self::level_of(level)?;
                if level == Some(ApprovalLevel::Never) && self.is_production_type(&id) {
                    return Err("never is not offered for a Production connection type: it always asks about dangerous changes".into());
                }
                if let Some(ty) = self.types.iter_mut().find(|ty| ty.id == id) {
                    ty.agent_changes = level.map(|level| level.id().to_owned());
                }
                Ok(Resolved::TypeLevel { id, level })
            }
            Change::TypeAccess { target, access } => {
                let id = self.type_id(target)?;
                let access = Self::access_of(access)?.ok_or("a connection type's access is off, schema, read or read_write")?;
                if let Some(ty) = self.types.iter_mut().find(|ty| ty.id == id) {
                    ty.agent_access = access;
                }
                Ok(Resolved::TypeAccess { id, access })
            }
            Change::FolderLevel { target, level } => {
                let id = self.folder_id(target)?;
                let level = Self::level_of(level)?;
                if let Some(folder) = self.folders.iter_mut().find(|folder| folder.id == id) {
                    folder.level = level.map(|level| level.id().to_owned());
                }
                Ok(Resolved::FolderLevel { id, level })
            }
            Change::ConnectionLevel { target, level } => {
                let id = self.connection_id(target)?;
                let level = Self::level_of(level)?;
                let type_id = self.connections.iter().find(|conn| conn.id == id).map(|conn| conn.type_id.clone()).unwrap_or_default();
                if level == Some(ApprovalLevel::Never) && self.is_production_type(&type_id) {
                    return Err("never is not offered on a connection of a Production type: it always asks about dangerous changes".into());
                }
                if let Some(conn) = self.connections.iter_mut().find(|conn| conn.id == id) {
                    match level {
                        Some(level) => conn.overrides.set(AGENT_CHANGES, OverrideValue::Text(level.id().into())),
                        None => conn.overrides.clear(AGENT_CHANGES),
                    }
                }
                Ok(Resolved::ConnectionLevel { id, level })
            }
            Change::ConnectionAccess { target, access } => {
                let id = self.connection_id(target)?;
                let access = Self::access_of(access)?;
                if let Some(conn) = self.connections.iter_mut().find(|conn| conn.id == id) {
                    match access {
                        Some(access) => conn.overrides.set(AGENT_ACCESS, OverrideValue::Text(access.id().into())),
                        None => conn.overrides.clear(AGENT_ACCESS),
                    }
                }
                Ok(Resolved::ConnectionAccess { id, access })
            }
            Change::ProductionDatabases { target, databases } => {
                let id = self.connection_id(target)?;
                let mut names = Vec::new();
                for name in databases {
                    let name = name.trim();
                    if name.is_empty() || name.chars().count() > 64 || name == "*" || name.contains(',') || name.chars().any(char::is_control) {
                        return Err(format!("`{name}` is not a database name (no commas, at most 64 characters)"));
                    }
                    if !names.iter().any(|known: &String| known.eq_ignore_ascii_case(name)) {
                        names.push(name.to_owned());
                    }
                }
                if let Some(conn) = self.connections.iter_mut().find(|conn| conn.id == id) {
                    if names.is_empty() {
                        conn.overrides.clear(AGENT_PRODUCTION_DATABASES);
                    } else {
                        conn.overrides.set(AGENT_PRODUCTION_DATABASES, OverrideValue::Text(names.join(", ")));
                    }
                }
                Ok(Resolved::ProductionDatabases { id, names })
            }
        }
    }
}

/// One difference between two states, for the user to read: what, where, and the two values (ids
/// as stored; `default` for nothing set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// `global_level`, `ask_in`, `approval_wait`, `type_level`, `type_access`, `folder_level`,
    /// `connection_level`, `connection_access` or `production_databases`.
    pub kind: &'static str,
    /// The type, folder or connection (a name); empty for the global settings.
    pub target: String,
    pub before: String,
    pub after: String,
}

impl Line {
    /// "Connection type Test: Ask before agent changes: default → never" in English (the app words it in
    /// the user's language).
    pub fn english(&self) -> String {
        let what = match self.kind {
            "global_level" => "Ask before agent changes (every connection)",
            "ask_in" => "Ask for agent approvals in",
            "approval_wait" => "Longest wait for an approval (minutes, 0 is no limit)",
            "type_level" => "Ask before agent changes",
            "type_access" => "Agent access",
            "folder_level" => "Ask before agent changes",
            "connection_level" => "Ask before agent changes",
            "connection_access" => "Agent access",
            _ => "Production databases",
        };
        let whose = match self.kind {
            "type_level" | "type_access" => format!("Connection type {}: ", self.target),
            "folder_level" => format!("Folder {}: ", self.target),
            "connection_level" | "connection_access" | "production_databases" => format!("Connection {}: ", self.target),
            _ => String::new(),
        };
        format!("{whose}{what}: {} \u{2192} {}", self.before, self.after)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Assessment {
    pub lines: Vec<Line>,
    /// Something is looser than before: it needs the user's approval in the app.
    pub loosens: bool,
}

fn level_text(stored: Option<&str>) -> String {
    stored.map_or_else(|| "default".to_owned(), str::to_owned)
}

fn approval_rank(level: ApprovalLevel) -> u8 {
    match level {
        ApprovalLevel::Every => 0,
        ApprovalLevel::SchemaAndDangerous => 1,
        ApprovalLevel::Dangerous => 2,
        ApprovalLevel::Never => 3,
    }
}

fn route_rank(route: ApprovalRoute) -> u8 {
    match route {
        ApprovalRoute::AppOnly => 0,
        ApprovalRoute::ClientThenApp => 1,
        ApprovalRoute::ClientOnly => 2,
    }
}

fn access_rank(access: AgentAccess) -> u8 {
    match access {
        AgentAccess::Off => 0,
        AgentAccess::SchemaOnly => 1,
        AgentAccess::Read => 2,
        AgentAccess::ReadWrite => 3,
    }
}

/// What a stored level asks, as a rank, where Default is `fallback`.
fn stored_rank(stored: Option<&str>, fallback: ApprovalLevel) -> u8 {
    approval_rank(approval_of(stored).unwrap_or(fallback))
}

/// Compares two states. **Loosening** is judged twice, and either is enough: the effective values
/// of every connection (its level, its access, its production databases), and the stored value of
/// every target (so a type nobody uses yet is not a way round).
pub fn assess(before: &State, after: &State) -> Assessment {
    let mut lines = Vec::new();
    let mut loosens = false;
    let mut line = |kind: &'static str, target: &str, was: String, now: String| {
        if was != now {
            lines.push(Line { kind, target: target.to_owned(), before: was, after: now });
        }
    };

    line("global_level", "", before.global_level.id().into(), after.global_level.id().into());
    loosens |= approval_rank(after.global_level) > approval_rank(before.global_level);
    line("ask_in", "", before.route.id().into(), after.route.id().into());
    loosens |= route_rank(after.route) > route_rank(before.route);
    let wait = |minutes: Option<u32>| minutes.map_or_else(|| "0".to_owned(), |minutes| minutes.to_string());
    line("approval_wait", "", wait(before.wait_minutes), wait(after.wait_minutes));
    loosens |= after.wait_minutes.unwrap_or(u32::MAX) > before.wait_minutes.unwrap_or(u32::MAX);

    for ty in &after.types {
        let Some(was) = before.types.iter().find(|candidate| candidate.id == ty.id) else { continue };
        line("type_level", &ty.name, level_text(was.agent_changes.as_deref()), level_text(ty.agent_changes.as_deref()));
        loosens |= stored_rank(ty.agent_changes.as_deref(), after.global_level)
            > stored_rank(was.agent_changes.as_deref(), before.global_level);
        line("type_access", &ty.name, was.agent_access.id().into(), ty.agent_access.id().into());
        loosens |= access_rank(ty.agent_access.access()) > access_rank(was.agent_access.access());
    }
    for folder in &after.folders {
        let Some(was) = before.folders.iter().find(|candidate| candidate.id == folder.id) else { continue };
        line("folder_level", &folder.name, level_text(was.level.as_deref()), level_text(folder.level.as_deref()));
        loosens |= stored_rank(folder.level.as_deref(), after.global_level) > stored_rank(was.level.as_deref(), before.global_level);
    }
    for conn in &after.connections {
        let Some(was) = before.connections.iter().find(|candidate| candidate.id == conn.id) else { continue };
        let own = |overrides: &Overrides| overrides.get(AGENT_CHANGES).map(|value| match value {
            OverrideValue::Text(id) => id.clone(),
            _ => String::new(),
        });
        let (was_level, now_level) = (own(&was.overrides), own(&conn.overrides));
        line("connection_level", &conn.name, level_text(was_level.as_deref()), level_text(now_level.as_deref()));
        line(
            "connection_access",
            &conn.name,
            level_text(own_access_of(&was.overrides).as_deref()),
            level_text(own_access_of(&conn.overrides).as_deref()),
        );
        let list = |overrides: &Overrides| {
            let names = overrides.production_databases();
            if names.is_empty() { "none".to_owned() } else { names.join(", ") }
        };
        line("production_databases", &conn.name, list(&was.overrides), list(&conn.overrides));
        // What the connection ends up with.
        let (then, now) = (before.effective(was), after.effective(conn));
        loosens |= approval_rank(now.level) > approval_rank(then.level);
        loosens |= access_rank(now.access) > access_rank(then.access);
        loosens |= then
            .production_databases
            .iter()
            .any(|name| !now.production_databases.iter().any(|kept| kept.eq_ignore_ascii_case(name)));
    }
    Assessment { lines, loosens }
}

fn own_access_of(overrides: &Overrides) -> Option<String> {
    ConnectionProfile { type_id: String::new(), overrides: overrides.clone() }
        .agent_level()
        .map(|level| level.id().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{DEVELOPMENT, PRODUCTION, TEST};

    fn conn(id: &str, name: &str, type_id: &str, folder: Option<&str>, overrides: &str) -> Conn {
        Conn {
            id: id.into(),
            name: name.into(),
            type_id: type_id.into(),
            folder: folder.map(str::to_owned),
            overrides: Overrides::from_json(overrides),
        }
    }

    fn state() -> State {
        State {
            global_level: ApprovalLevel::Dangerous,
            route: ApprovalRoute::ClientThenApp,
            wait_minutes: Some(10),
            global_access: AgentLevel::Off,
            types: ConnectionType::builtins(),
            folders: vec![
                Folder { id: "f1".into(), name: "Work".into(), parent: None, level: None },
                Folder { id: "f2".into(), name: "Staging".into(), parent: Some("f1".into()), level: None },
            ],
            connections: vec![
                conn("c1", "Shop test", TEST, Some("f2"), r#"{"agent.access":"read_write"}"#),
                conn("c2", "Shop prod", PRODUCTION, Some("f1"), r#"{"agent.access":"read_write","agent.production_databases":"shop"}"#),
                conn("c3", "Scratch", "", None, ""),
            ],
        }
    }

    fn change(json: &str) -> Change {
        serde_json::from_str(json).unwrap()
    }

    fn assessed(changes: &[Change]) -> Result<Assessment, String> {
        let before = state();
        let (after, _) = before.plan(changes)?;
        Ok(assess(&before, &after))
    }

    #[test]
    fn targets_are_found_by_id_or_name_and_a_wrong_one_says_what_there_is() {
        let state = state();
        let (after, resolved) = state
            .plan(&[
                change(r#"{"set":"type_level","target":"test","level":"never"}"#),
                change(r#"{"set":"folder_level","target":"staging","level":"every"}"#),
                change(r#"{"set":"connection_level","target":"c3","level":"schema_and_dangerous"}"#),
            ])
            .unwrap();
        assert_eq!(resolved[0], Resolved::TypeLevel { id: TEST.into(), level: Some(ApprovalLevel::Never) });
        assert_eq!(resolved[1], Resolved::FolderLevel { id: "f2".into(), level: Some(ApprovalLevel::Every) });
        assert_eq!(after.effective(&after.connections[0]).level, ApprovalLevel::Every, "the folder beats the type");
        let error = state.plan(&[change(r#"{"set":"type_level","target":"qa","level":"every"}"#)]).unwrap_err();
        assert!(error.contains("`Development`") && error.contains("`Test`"), "{error}");
        let mut twice = state.clone();
        twice.folders.push(Folder { id: "f3".into(), name: "work".into(), parent: None, level: None });
        let error = twice.plan(&[change(r#"{"set":"folder_level","target":"Work","level":"every"}"#)]).unwrap_err();
        assert!(error.contains("more than one"), "{error}");
    }

    #[test]
    fn the_checks_of_the_controls_apply_never_for_everything_never_on_production_and_the_choices() {
        let plan = |json: &str| state().plan(&[change(json)]).map(|_| ());
        assert!(plan(r#"{"set":"global_level","level":"never"}"#).is_err(), "no never globally");
        assert!(plan(r#"{"set":"global_level","level":"default"}"#).is_err());
        assert!(plan(r#"{"set":"global_level","level":"bogus"}"#).is_err());
        assert!(plan(r#"{"set":"global_level","level":"every"}"#).is_ok());
        assert!(plan(r#"{"set":"type_level","target":"production","level":"never"}"#).is_err());
        assert!(plan(r#"{"set":"type_level","target":"production","level":"dangerous"}"#).is_ok());
        assert!(plan(r#"{"set":"type_level","target":"test","level":"never"}"#).is_ok());
        assert!(plan(r#"{"set":"connection_level","target":"c2","level":"never"}"#).is_err(), "a production connection");
        assert!(plan(r#"{"set":"connection_level","target":"c1","level":"never"}"#).is_ok());
        assert!(plan(r#"{"set":"folder_level","target":"Work","level":"never"}"#).is_ok(), "a folder may");
        assert!(plan(r#"{"set":"approval_wait","minutes":7}"#).is_err());
        for minutes in [0, 5, 10, 15, 30] {
            assert!(plan(&format!(r#"{{"set":"approval_wait","minutes":{minutes}}}"#)).is_ok());
        }
        assert!(plan(r#"{"set":"ask_in","route":"nowhere"}"#).is_err());
        assert!(plan(r#"{"set":"type_access","target":"test","access":"default"}"#).is_err());
        assert!(plan(r#"{"set":"production_databases","target":"c1","databases":["a,b"]}"#).is_err());
        assert!(plan(r#"{"set":"production_databases","target":"c1","databases":["*"]}"#).is_err());
        assert!(serde_json::from_str::<Change>(r#"{"set":"type_level","target":"test","level":"never","extra":1}"#).is_err());
    }

    #[test]
    fn what_loosens_and_what_only_tightens() {
        let loosens = |json: &[&str]| {
            let changes: Vec<Change> = json.iter().map(|text| change(text)).collect();
            assessed(&changes).unwrap().loosens
        };
        // Fewer questions.
        assert!(loosens(&[r#"{"set":"type_level","target":"test","level":"never"}"#]));
        assert!(loosens(&[r#"{"set":"folder_level","target":"Staging","level":"never"}"#]));
        assert!(loosens(&[r#"{"set":"connection_level","target":"c3","level":"never"}"#]));
        // More access.
        assert!(loosens(&[r#"{"set":"connection_access","target":"c3","access":"read_write"}"#]));
        assert!(loosens(&[r#"{"set":"type_access","target":"development","access":"read"}"#]));
        // A production database removed, a longer wait, asking only in the client.
        assert!(loosens(&[r#"{"set":"production_databases","target":"c2","databases":[]}"#]));
        assert!(loosens(&[r#"{"set":"production_databases","target":"c2","databases":["billing"]}"#]));
        assert!(loosens(&[r#"{"set":"approval_wait","minutes":30}"#]));
        assert!(loosens(&[r#"{"set":"approval_wait","minutes":0}"#]));
        assert!(loosens(&[r#"{"set":"ask_in","route":"client_only"}"#]));
        assert!(loosens(&[r#"{"set":"global_level","level":"every"}"#]) == false, "every asks more");
        // The opposite of each only tightens.
        assert!(!loosens(&[r#"{"set":"global_level","level":"every"}"#]));
        assert!(!loosens(&[r#"{"set":"type_level","target":"test","level":"every"}"#]));
        assert!(!loosens(&[r#"{"set":"connection_access","target":"c1","access":"read"}"#]));
        assert!(!loosens(&[r#"{"set":"connection_access","target":"c1","access":"default"}"#]));
        assert!(!loosens(&[r#"{"set":"production_databases","target":"c2","databases":["shop","billing"]}"#]));
        assert!(!loosens(&[r#"{"set":"approval_wait","minutes":5}"#]));
        assert!(!loosens(&[r#"{"set":"ask_in","route":"app_only"}"#]));
        // Mixed is loosening.
        assert!(loosens(&[
            r#"{"set":"global_level","level":"every"}"#,
            r#"{"set":"connection_level","target":"c3","level":"never"}"#,
        ]));
        // A change that changes nothing is neither.
        let nothing = assessed(&[change(r#"{"set":"global_level","level":"dangerous"}"#)]).unwrap();
        assert_eq!((nothing.lines.len(), nothing.loosens), (0, false));
    }

    #[test]
    fn a_default_that_moves_a_level_counts_by_what_it_resolves_to() {
        // Test is `every`; clearing it falls to the global `dangerous`: fewer questions.
        let mut before = state();
        before.types.iter_mut().find(|ty| ty.id == TEST).unwrap().agent_changes = Some("every".into());
        let (after, _) = before.plan(&[change(r#"{"set":"type_level","target":"test","level":"default"}"#)]).unwrap();
        assert!(assess(&before, &after).loosens);
        // A type nobody uses: its stored value counts, so it is not a way round.
        let mut empty = state();
        empty.connections.clear();
        empty.types.iter_mut().find(|ty| ty.id == DEVELOPMENT).unwrap().agent_changes = Some("every".into());
        let (after, _) = empty.plan(&[change(r#"{"set":"type_level","target":"development","level":"never"}"#)]).unwrap();
        assert!(assess(&empty, &after).loosens);
    }

    #[test]
    fn the_effective_level_names_its_source() {
        let mut state = state();
        let effective = |state: &State, index: usize| state.effective(&state.connections[index]);
        assert_eq!(effective(&state, 2).source, ApprovalSource::Global);
        state.types.iter_mut().find(|ty| ty.id == TEST).unwrap().agent_changes = Some("schema_and_dangerous".into());
        let test = effective(&state, 0);
        assert_eq!((test.level, test.source, test.source_name.as_deref()), (ApprovalLevel::SchemaAndDangerous, ApprovalSource::Type, Some("Test")));
        state.folders[0].level = Some("every".into());
        let test = effective(&state, 0);
        assert_eq!((test.level, test.source, test.source_name.as_deref()), (ApprovalLevel::Every, ApprovalSource::Folder, Some("Work")), "nested: the parent's");
        state.folders[1].level = Some("never".into());
        assert_eq!(effective(&state, 0).level, ApprovalLevel::Never);
        // Production: never does not reach it from a folder, and an own never is clamped.
        state.folders[0].level = Some("never".into());
        let prod = effective(&state, 1);
        assert_eq!((prod.level, prod.production), (ApprovalLevel::Dangerous, true));
        assert_eq!(prod.production_databases, ["shop"]);
        state.connections[1].overrides.set(AGENT_CHANGES, OverrideValue::Text("never".into()));
        assert_eq!(effective(&state, 1).source, ApprovalSource::Connection);
        assert_eq!(effective(&state, 1).level, ApprovalLevel::Dangerous);
        assert_eq!(effective(&state, 0).access, AgentAccess::ReadWrite);
    }

    #[test]
    fn the_lines_say_what_changes_plainly() {
        let assessment = assessed(&[
            change(r#"{"set":"type_level","target":"test","level":"never"}"#),
            change(r#"{"set":"connection_access","target":"c3","access":"read"}"#),
            change(r#"{"set":"approval_wait","minutes":30}"#),
            change(r#"{"set":"production_databases","target":"c2","databases":[]}"#),
        ])
        .unwrap();
        let lines: Vec<String> = assessment.lines.iter().map(Line::english).collect();
        assert!(lines.contains(&"Connection type Test: Ask before agent changes: default \u{2192} never".to_owned()), "{lines:?}");
        assert!(lines.contains(&"Connection Scratch: Agent access: default \u{2192} read".to_owned()), "{lines:?}");
        assert!(lines.contains(&"Longest wait for an approval (minutes, 0 is no limit): 10 \u{2192} 30".to_owned()), "{lines:?}");
        assert!(lines.contains(&"Connection Shop prod: Production databases: shop \u{2192} none".to_owned()), "{lines:?}");
    }
}
