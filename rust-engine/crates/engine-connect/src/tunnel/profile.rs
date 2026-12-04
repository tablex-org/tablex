//! Reusable SSH tunnel profiles: one route (bastion, jump hosts, proxy) that many connections link
//! to. The rows live in `engine_storage::ssh_profiles`; this module is what they mean.
//!
//! * A profile's route is stored as the network settings of a connection ([`SshSettings`] with the
//!   remote host and port left empty: those stay per connection).
//! * A connection that links to a profile has `ssh.profileId` in its own settings and a **snapshot**
//!   of the route beside it. The snapshot is what an older build connects with; this build calls
//!   [`SshSettings::resolve`] and takes the route from the profile (the snapshot only serves when
//!   the profile cannot be read, and then the connect stops instead: see [`ProfileError`]).
//! * Saving a profile rewrites the snapshot of every linked connection in the same write
//!   transaction ([`save`]); deleting one copies the route into each ([`delete`]).
//! * Secrets sit in the credential store under [`profile_account`], never under a connection's id:
//!   one prompt or one saved password serves every linked connection.

use std::collections::HashMap;
use std::path::Path;

use engine_storage::ssh_profiles::{self, SshProfileRecord};

use super::ssh::{SettingsError, SshSettings};
use crate::credentials::{profile_account, CredentialError, CredentialStore};

#[derive(Debug, Clone, PartialEq)]
pub struct SshProfile {
    pub id: String,
    pub name: String,
    /// The route: `enabled` is on, the remote host and port are empty, no link of its own.
    pub settings: SshSettings,
    pub created_at: f64,
    pub updated_at: f64,
}

/// Why a linked connection's route cannot be taken from its profile. The connect stops with this
/// text; it never falls back to the snapshot or to a direct connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileError {
    Missing { name: String },
    Unreadable(String),
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing { name } if name.trim().is_empty() => {
                f.write_str("This connection uses an SSH profile that no longer exists")
            }
            Self::Missing { name } => {
                write!(f, "This connection uses SSH profile '{name}', which no longer exists")
            }
            Self::Unreadable(why) => write!(f, "The SSH profile of this connection cannot be read: {why}"),
        }
    }
}

impl std::error::Error for ProfileError {}

impl SshProfile {
    /// A profile that was never saved.
    pub fn new(id: String, name: String, route: &SshSettings, now: f64) -> Self {
        Self { id, name, settings: route_of(route), created_at: now, updated_at: now }
    }

    pub fn to_record(&self) -> SshProfileRecord {
        SshProfileRecord {
            id: self.id.clone(),
            name: self.name.clone(),
            settings_json: self.settings.write_into("{}"),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }

    /// The profile of a row; a row whose settings cannot be read is an error (a connect that links
    /// to it must stop).
    pub fn from_record(record: &SshProfileRecord) -> Result<Self, SettingsError> {
        Ok(Self::with_settings(record, SshSettings::parse(&record.settings_json)?))
    }

    fn with_settings(record: &SshProfileRecord, settings: SshSettings) -> Self {
        Self {
            id: record.id.clone(),
            name: record.name.clone(),
            settings: route_of(&settings),
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }

    /// The account of this profile's saved secrets.
    pub fn account(&self) -> String {
        profile_account(&self.id)
    }
}

/// `route` as a profile keeps it: the SSH section on, only what the route is (no remote host or
/// port, no link).
fn route_of(route: &SshSettings) -> SshSettings {
    SshSettings {
        enabled: true,
        remote_host: String::new(),
        remote_port: String::new(),
        profile_id: None,
        profile_name: String::new(),
        ..route.clone()
    }
}

impl SshSettings {
    /// These settings with the route of `route` (host, user, authentication, jump hosts, proxy,
    /// algorithms, the choice to save secrets). What belongs to the connection stays: the switch,
    /// the remote host and port and the link itself.
    #[must_use]
    pub fn with_route_of(&self, route: &Self) -> Self {
        Self {
            enabled: self.enabled,
            remote_host: self.remote_host.clone(),
            remote_port: self.remote_port.clone(),
            profile_id: self.profile_id.clone(),
            profile_name: self.profile_name.clone(),
            ..route_of(route)
        }
    }

    /// These settings linked to `profile`: its route and its name, as a snapshot.
    #[must_use]
    pub fn linked_to(&self, profile: &SshProfile) -> Self {
        Self { profile_id: Some(profile.id.clone()), profile_name: profile.name.clone(), ..self.clone() }
            .with_route_of(&profile.settings)
    }

    /// The route of the connection's own settings, without the link: what Detach keeps.
    #[must_use]
    pub fn detached(&self) -> Self {
        Self { profile_id: None, profile_name: String::new(), ..self.clone() }
    }

    /// The settings a connect uses. Without a link they are these; with one, the route comes from
    /// the profile `find` returns (a profile that is gone, or cannot be read, is an error: the
    /// snapshot is for older builds and is never a fallback).
    pub fn resolve(
        &self,
        find: impl FnOnce(&str) -> Result<Option<SshProfile>, String>,
    ) -> Result<Self, ProfileError> {
        let Some(id) = &self.profile_id else {
            return Ok(self.clone());
        };
        match find(id) {
            Ok(Some(profile)) => Ok(Self { profile_name: profile.name.clone(), ..self.with_route_of(&profile.settings) }),
            Ok(None) => Err(ProfileError::Missing { name: self.profile_name.clone() }),
            Err(why) => Err(ProfileError::Unreadable(why)),
        }
    }

    /// Where this route's saved secrets are: the profile's account when linked, else `accounts` (the
    /// spellings of the connection's id, in the order they are tried).
    pub fn secret_accounts(&self, accounts: &[String]) -> Vec<String> {
        match &self.profile_id {
            Some(id) => vec![profile_account(id)],
            None => accounts.to_vec(),
        }
    }

    /// Both routes name the same servers: the bastion, each jump host (host, port, user, method, key
    /// file). What import compares before it links a connection to a profile of the same name.
    pub fn same_servers(&self, other: &Self) -> bool {
        self.host.trim() == other.host.trim()
            && self.port_number() == other.port_number()
            && self.user.trim() == other.user.trim()
            && self.auth == other.auth
            && self.key_path.trim() == other.key_path.trim()
            && self.proxy.same_proxy(&other.proxy)
            && self.jumps.len() == other.jumps.len()
            && self.jumps.iter().zip(&other.jumps).all(|(a, b)| a.same_hop(b) && a.auth == b.auth && a.key_path.trim() == b.key_path.trim())
    }
}

fn say(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// Every profile, by name. A row whose settings cannot be read still shows (with the default
/// route): the user can delete it; a connect that links to it stops ([`get`]).
pub fn list(db: &Path) -> Result<Vec<SshProfile>, String> {
    let records = ssh_profiles::list(db).map_err(say)?;
    Ok(records
        .iter()
        .map(|record| SshProfile::with_settings(record, SshSettings::from_network_json(&record.settings_json)))
        .collect())
}

/// The profile `id`; a row that cannot be read is an error.
pub fn get(db: &Path, id: &str) -> Result<Option<SshProfile>, String> {
    let Some(record) = ssh_profiles::get(db, id).map_err(say)? else {
        return Ok(None);
    };
    SshProfile::from_record(&record).map(Some).map_err(|error| error.0)
}

/// [`SshSettings::resolve`] against the app database at `db`.
pub fn resolve_at(db: &Path, settings: &SshSettings) -> Result<SshSettings, ProfileError> {
    settings.resolve(|id| get(db, id))
}

/// Saves the profile, and refreshes the snapshot of every connection linked to it in the same
/// write. The ids of the connections whose settings changed come back.
pub fn save(db: &Path, profile: &SshProfile) -> Result<Vec<String>, String> {
    let refresh = |network: &str, _: &str| {
        let linked = SshSettings::parse(network).ok()?;
        Some(linked.linked_to(profile).write_into(network))
    };
    ssh_profiles::upsert(db, &profile.to_record(), &refresh).map_err(say)
}

/// Deletes the profile after copying its route into every connection linked to it (they keep
/// working on their own). The ids of those connections come back.
pub fn delete(db: &Path, id: &str) -> Result<Vec<String>, String> {
    let detach = |network: &str, route: &str| {
        let linked = SshSettings::parse(network).ok()?;
        let route = SshSettings::parse(route).ok()?;
        Some(linked.with_route_of(&route).detached().write_into(network))
    };
    ssh_profiles::delete(db, id, &detach).map_err(say)
}

/// The connections that link to the profile `id` (id and name).
pub fn linked_to(db: &Path, id: &str) -> Result<Vec<ssh_profiles::LinkedConnection>, String> {
    ssh_profiles::linked_to(db, id).map_err(say)
}

/// How many connections link to each profile that has any.
pub fn link_counts(db: &Path) -> Result<HashMap<String, usize>, String> {
    ssh_profiles::link_counts(db).map_err(say)
}

/// Copies the saved secrets of a route from one account to another (a connection's to a profile's
/// when the route becomes a profile, back when it is detached). Only the secrets the route saves
/// and that the source has; a secret already at the target is left as it is.
pub fn copy_secrets(
    store: &(impl CredentialStore + ?Sized),
    route: &SshSettings,
    from: &str,
    to: &str,
) -> Result<(), CredentialError> {
    for (hop, need) in route.saved_slots() {
        let kind = hop.kind(need);
        let target = hop.account(to);
        if store.load(kind, &target)?.is_some_and(|text| !text.is_empty()) {
            continue;
        }
        if let Some(text) = store.load(kind, &hop.account(from))?.filter(|text| !text.is_empty()) {
            store.save(kind, &target, &text)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::route::{JumpSettings, SecretHop};
    use crate::tunnel::ssh::SshAuthMethod;

    fn route() -> SshSettings {
        SshSettings {
            enabled: true,
            host: "bastion.example.com".into(),
            port: "2222".into(),
            user: "ops".into(),
            auth: SshAuthMethod::KeyFile,
            key_path: "/keys/id".into(),
            jumps: vec![JumpSettings { host: "gate.example.com".into(), user: "hop".into(), ..JumpSettings::default() }],
            ..SshSettings::default()
        }
    }

    fn profile(id: &str, name: &str) -> SshProfile {
        SshProfile::new(id.into(), name.into(), &route(), 1.0)
    }

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(engine_storage::app_db::FILE_NAME);
        (dir, path)
    }

    fn add_connection(db: &Path, id: &str, network: &str) {
        engine_storage::app_db::open(db)
            .unwrap()
            .execute(
                "INSERT INTO saved_connections (id, name, uri, db_type, color_hex, save_password, save_proxy_password,
                     network_settings_json, is_pinned, created_at, updated_at)
                 VALUES (?1, ?1, 'postgresql://db.example.com/app', 'postgresql', '', 0, 0, ?2, 0, 1.0, 1.0)",
                rusqlite::params![id, network],
            )
            .unwrap();
    }

    fn network_of(db: &Path, id: &str) -> String {
        engine_storage::app_db::open(db)
            .unwrap()
            .query_row("SELECT network_settings_json FROM saved_connections WHERE id = ?1", [id], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn resolve_overlays_the_profile_and_keeps_what_belongs_to_the_connection() {
        let linked = SshSettings {
            enabled: true,
            host: "stale.example.com".into(),
            remote_host: "db.internal".into(),
            remote_port: "5433".into(),
            ..SshSettings::default()
        }
        .linked_to(&profile("p1", "Prod"));
        let mut changed = profile("p1", "Prod renamed");
        changed.settings.host = "new.example.com".into();
        let resolved = linked.resolve(|id| Ok((id == "p1").then(|| changed.clone()))).unwrap();
        assert_eq!(resolved.host, "new.example.com", "the profile wins over the snapshot");
        assert_eq!((resolved.port.as_str(), resolved.user.as_str()), ("2222", "ops"));
        assert_eq!(resolved.jumps.len(), 1);
        assert_eq!((resolved.remote_host.as_str(), resolved.remote_port.as_str()), ("db.internal", "5433"));
        assert!(resolved.enabled);
        assert_eq!((resolved.profile_id.as_deref(), resolved.profile_name.as_str()), (Some("p1"), "Prod renamed"));
    }

    #[test]
    fn a_connection_without_a_link_resolves_to_itself_and_never_asks_for_a_profile() {
        let own = route();
        assert_eq!(own.resolve(|_| panic!("no profile is looked up")).unwrap(), own);
    }

    #[test]
    fn a_missing_or_unreadable_profile_stops_the_connect_with_its_name() {
        let linked = SshSettings { enabled: true, ..SshSettings::default() }.linked_to(&profile("p1", "Prod"));
        let missing = linked.resolve(|_| Ok(None)).unwrap_err();
        assert_eq!(missing.to_string(), "This connection uses SSH profile 'Prod', which no longer exists");
        let unreadable = linked.resolve(|_| Err("disk".into())).unwrap_err();
        assert!(unreadable.to_string().contains("cannot be read: disk"), "{unreadable}");
    }

    #[test]
    fn the_link_is_written_with_a_snapshot_and_survives_a_write_by_an_older_build() {
        let linked = SshSettings { enabled: true, remote_host: "db.internal".into(), ..SshSettings::default() }
            .linked_to(&profile("p1", "Prod"));
        let json = linked.write_into("{}");
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["ssh"]["profileId"], "p1");
        assert_eq!(value["ssh"]["host"], "bastion.example.com", "an older build connects with the snapshot");
        assert_eq!(SshSettings::parse(&json).unwrap(), linked);
        // An older build's write_into does not know the keys: it rewrites the route fields only.
        let mut older: serde_json::Value = serde_json::from_str(&json).unwrap();
        older["ssh"]["host"] = "typed.example.com".into();
        let reread = SshSettings::parse(&older.to_string()).unwrap();
        assert_eq!(reread.profile_id.as_deref(), Some("p1"), "the link is kept");
        // The detached form drops the link and its name from the JSON.
        let detached = linked.detached().write_into(&json);
        assert!(!detached.contains("profileId") && !detached.contains("profileName"), "{detached}");
    }

    #[test]
    fn saving_a_profile_refreshes_the_snapshots_it_is_linked_to_in_one_write() {
        let (_dir, db) = temp_db();
        let own = SshSettings { enabled: true, host: "mine.example.com".into(), ..SshSettings::default() };
        let linked = SshSettings { enabled: true, remote_host: "db.internal".into(), ..SshSettings::default() }
            .linked_to(&profile("p1", "Prod"));
        add_connection(&db, "c1", &linked.write_into("{}"));
        add_connection(&db, "c2", &own.write_into("{}"));
        let mut edited = profile("p1", "Prod 2");
        edited.settings.host = "moved.example.com".into();
        edited.settings.proxy.enabled = true;
        edited.settings.proxy.host = "proxy.example.com".into();
        assert!(save(&db, &edited).unwrap().contains(&"c1".to_string()));
        let snapshot = SshSettings::parse(&network_of(&db, "c1")).unwrap();
        assert_eq!(snapshot.host, "moved.example.com");
        assert_eq!(snapshot.profile_name, "Prod 2");
        assert_eq!(snapshot.remote_host, "db.internal");
        assert!(snapshot.proxy.enabled, "the proxy of the profile is in the snapshot");
        assert_eq!(SshSettings::parse(&network_of(&db, "c2")).unwrap(), own, "an unlinked connection is not touched");
        // An older build connects with the snapshot: it holds everything but secrets.
        assert_eq!(resolve_at(&db, &snapshot).unwrap(), snapshot);
    }

    #[test]
    fn deleting_a_profile_copies_its_route_into_each_connection() {
        let (_dir, db) = temp_db();
        save(&db, &profile("p1", "Prod")).unwrap();
        let linked = SshSettings { enabled: true, remote_host: "db.internal".into(), ..SshSettings::default() }
            .linked_to(&profile("p1", "Prod"));
        add_connection(&db, "c1", &linked.write_into("{}"));
        assert_eq!(link_counts(&db).unwrap().get("p1"), Some(&1));
        assert_eq!(delete(&db, "p1").unwrap(), ["c1"]);
        let own = SshSettings::parse(&network_of(&db, "c1")).unwrap();
        assert_eq!((own.profile_id, own.host.as_str(), own.remote_host.as_str()), (None, "bastion.example.com", "db.internal"));
        assert_eq!(own.jumps.len(), 1);
        assert!(get(&db, "p1").unwrap().is_none());
    }

    #[test]
    fn a_connect_that_links_to_a_deleted_profile_fails_closed() {
        let (_dir, db) = temp_db();
        let linked = SshSettings { enabled: true, ..SshSettings::default() }.linked_to(&profile("gone", "Old"));
        let error = resolve_at(&db, &linked).unwrap_err();
        assert_eq!(error, ProfileError::Missing { name: "Old".into() });
    }

    #[test]
    fn a_profile_row_that_cannot_be_read_lists_but_does_not_resolve() {
        let (_dir, db) = temp_db();
        let mut record = profile("p1", "Prod").to_record();
        record.settings_json = "not json".into();
        ssh_profiles::upsert(&db, &record, &|_, _| None).unwrap();
        assert_eq!(list(&db).unwrap().len(), 1);
        assert!(get(&db, "p1").is_err());
    }

    #[test]
    fn secrets_of_a_linked_route_are_looked_up_under_the_profile() {
        let own = vec!["C1".to_string(), "c1".to_string()];
        assert_eq!(route().secret_accounts(&own), own);
        let linked = route().linked_to(&profile("p1", "Prod"));
        assert_eq!(linked.secret_accounts(&own), ["sshprofile:p1"]);
        assert_eq!(SecretHop::Jump(1).account(&profile_account("p1")), "sshprofile:p1#jump1");
    }

    #[test]
    fn same_servers_compares_the_coordinates_of_every_hop() {
        let a = route();
        assert!(a.same_servers(&SshSettings { remote_host: "elsewhere".into(), save_secrets: false, ..route() }));
        assert!(!a.same_servers(&SshSettings { user: "other".into(), ..route() }));
        let mut longer = route();
        longer.jumps.push(JumpSettings::default());
        assert!(!a.same_servers(&longer));
        let mut moved = route();
        moved.jumps[0].host = "elsewhere.example.com".into();
        assert!(!a.same_servers(&moved));
    }

    #[test]
    fn copying_secrets_between_accounts_keeps_what_the_target_has() {
        use crate::credentials::fake::MemoryStore;
        use crate::credentials::SecretKind;
        let store = MemoryStore::default();
        let route = route();
        store.save(SecretKind::SshPassphrase, "c1", "from-connection").unwrap();
        store.save(SecretKind::SshPassword, &SecretHop::Jump(0).account("c1"), "jump-secret").unwrap();
        copy_secrets(&store, &route, "c1", "sshprofile:p1").unwrap();
        assert_eq!(store.load(SecretKind::SshPassphrase, "sshprofile:p1").unwrap().as_deref(), Some("from-connection"));
        // The jump host authenticates with its default method (password): its secret goes to the jump account.
        assert_eq!(
            store.load(SecretKind::SshPassword, "sshprofile:p1#jump0").unwrap().as_deref(),
            Some("jump-secret")
        );
        store.save(SecretKind::SshPassphrase, "c1", "newer").unwrap();
        copy_secrets(&store, &route, "c1", "sshprofile:p1").unwrap();
        assert_eq!(store.load(SecretKind::SshPassphrase, "sshprofile:p1").unwrap().as_deref(), Some("from-connection"));
    }
}
