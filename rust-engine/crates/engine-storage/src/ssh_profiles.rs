//! The reusable SSH tunnel profiles: the `ssh_profiles` table of the app database
//! ([`crate::app_db`]).
//!
//! A profile is a name and the route of a tunnel (`settings_json`, in the form of a connection's
//! `network_settings_json`: an `ssh` object with its jump hosts, and a `proxy` object). It holds no
//! secret. A connection links to a profile with `ssh.profileId` in its own `network_settings_json`
//! and keeps a snapshot of the route beside it, so an older build, which does not know this table,
//! still connects with the route the profile had at the last save.
//!
//! This module only stores. What a route means (the typed settings, the snapshot) belongs to
//! `engine_connect`, which passes the functions that rewrite a linked connection's settings in: the
//! rows of the profile and of every linked connection change in one write transaction, so no reader
//! sees a profile that differs from the snapshots.
//!
//! Every function takes the path of the database (the app passes [`crate::app_db::default_path`];
//! tests pass a file of their own) and opens it for the call, as [`crate::pinned_nodes`] does.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::app_db::{self, AppDbError};

#[derive(Debug, Clone, PartialEq)]
pub struct SshProfileRecord {
    pub id: String,
    pub name: String,
    /// The route, as the network settings of a connection (never a secret).
    pub settings_json: String,
    pub created_at: f64,
    pub updated_at: f64,
}

/// A saved connection that links to a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedConnection {
    pub id: String,
    pub name: String,
}

/// Rewrites the network settings of a linked connection from the profile's `settings_json`
/// (`(network_settings_json, settings_json) -> new network_settings_json`); `None` leaves it alone.
pub type Rewrite<'a> = &'a dyn Fn(&str, &str) -> Option<String>;

/// A statement that failed.
fn at(db: &Path) -> impl Fn(rusqlite::Error) -> AppDbError + '_ {
    move |source| AppDbError::Sqlite { path: db.to_owned(), source }
}

/// The id of the profile a connection's `network_settings_json` links to (`ssh.profileId`).
pub fn profile_id_of(network_settings_json: &str) -> Option<String> {
    let root: serde_json::Value = serde_json::from_str(network_settings_json).ok()?;
    let id = root.get("ssh")?.get("profileId")?.as_str()?.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

fn row_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<SshProfileRecord> {
    Ok(SshProfileRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        settings_json: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

/// Every profile, by name.
pub fn list(db: &Path) -> Result<Vec<SshProfileRecord>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(
            "SELECT id, name, settings_json, created_at, updated_at FROM ssh_profiles
             ORDER BY name COLLATE NOCASE, created_at, id",
        )
        .map_err(at(db))?;
    let rows = statement.query_map([], row_of).map_err(at(db))?;
    rows.collect::<Result<_, _>>().map_err(at(db))
}

/// The profile `id`, if there is one.
pub fn get(db: &Path, id: &str) -> Result<Option<SshProfileRecord>, AppDbError> {
    let conn = app_db::open(db)?;
    conn.query_row(
        "SELECT id, name, settings_json, created_at, updated_at FROM ssh_profiles WHERE id = ?1",
        [id],
        row_of,
    )
    .optional()
    .map_err(at(db))
}

/// `(connection id, name, network_settings_json)` of every connection that links to a profile.
fn linked_rows(conn: &Connection, only: Option<&str>) -> rusqlite::Result<Vec<(String, String, String, String)>> {
    let mut statement = conn.prepare(
        "SELECT id, name, network_settings_json FROM saved_connections
         WHERE network_settings_json LIKE '%\"profileId\"%' ORDER BY name COLLATE NOCASE, id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    })?;
    let mut linked = Vec::new();
    for row in rows {
        let (id, name, network) = row?;
        if let Some(profile) = profile_id_of(&network).filter(|profile| only.is_none_or(|only| only == profile)) {
            linked.push((id, name, network, profile));
        }
    }
    Ok(linked)
}

/// The connections that link to profile `id`.
pub fn linked_to(db: &Path, id: &str) -> Result<Vec<LinkedConnection>, AppDbError> {
    let conn = app_db::open(db)?;
    let rows = linked_rows(&conn, Some(id)).map_err(at(db))?;
    Ok(rows.into_iter().map(|(id, name, _, _)| LinkedConnection { id, name }).collect())
}

/// How many connections link to each profile that has any, by profile id.
pub fn link_counts(db: &Path) -> Result<HashMap<String, usize>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut counts = HashMap::new();
    for (_, _, _, profile) in linked_rows(&conn, None).map_err(at(db))? {
        *counts.entry(profile).or_insert(0) += 1;
    }
    Ok(counts)
}

/// Applies `rewrite` to every connection linked to profile `id` (in the caller's transaction); the
/// ids of those it changed.
fn rewrite_linked(tx: &Transaction<'_>, id: &str, settings_json: &str, rewrite: Rewrite<'_>) -> rusqlite::Result<Vec<String>> {
    let mut changed = Vec::new();
    for (connection, _, network, _) in linked_rows(tx, Some(id))? {
        if let Some(new) = rewrite(&network, settings_json).filter(|new| *new != network) {
            tx.execute("UPDATE saved_connections SET network_settings_json = ?1 WHERE id = ?2", params![new, connection])?;
            changed.push(connection);
        }
    }
    Ok(changed)
}

/// Inserts the profile or replaces the one with its id (`created_at` of an existing one is kept).
/// `refresh` rewrites every linked connection's snapshot of the route in the same transaction; the
/// ids of the connections whose settings changed come back.
pub fn upsert(db: &Path, record: &SshProfileRecord, refresh: Rewrite<'_>) -> Result<Vec<String>, AppDbError> {
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    tx.execute(
        "INSERT INTO ssh_profiles (id, name, settings_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, settings_json = excluded.settings_json,
                                       updated_at = excluded.updated_at",
        params![record.id, record.name, record.settings_json, record.created_at, record.updated_at],
    )
    .map_err(at(db))?;
    let changed = rewrite_linked(&tx, &record.id, &record.settings_json, refresh).map_err(at(db))?;
    tx.commit().map_err(at(db))?;
    Ok(changed)
}

/// Deletes profile `id`. `detach` rewrites every linked connection to carry the route itself (and no
/// link) in the same transaction, so none is left pointing at a profile that is gone. The ids of the
/// connections that were linked come back.
pub fn delete(db: &Path, id: &str, detach: Rewrite<'_>) -> Result<Vec<String>, AppDbError> {
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    let settings: Option<String> = tx
        .query_row("SELECT settings_json FROM ssh_profiles WHERE id = ?1", [id], |row| row.get(0))
        .optional()
        .map_err(at(db))?;
    let mut detached = Vec::new();
    if let Some(settings) = settings {
        detached = rewrite_linked(&tx, id, &settings, detach).map_err(at(db))?;
    }
    tx.execute("DELETE FROM ssh_profiles WHERE id = ?1", [id]).map_err(at(db))?;
    tx.commit().map_err(at(db))?;
    Ok(detached)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(app_db::FILE_NAME);
        (dir, path)
    }

    fn profile(id: &str, name: &str, settings: &str) -> SshProfileRecord {
        SshProfileRecord { id: id.into(), name: name.into(), settings_json: settings.into(), created_at: 1.0, updated_at: 1.0 }
    }

    fn connection(db: &Path, id: &str, name: &str, network: &str) {
        let conn = app_db::open(db).unwrap();
        conn.execute(
            "INSERT INTO saved_connections (id, name, uri, db_type, color_hex, save_password, save_proxy_password,
                 network_settings_json, is_pinned, created_at, updated_at)
             VALUES (?1, ?2, 'postgresql://example.com/db', 'postgresql', '', 0, 0, ?3, 0, 1.0, 1.0)",
            params![id, name, network],
        )
        .unwrap();
    }

    fn network_of(db: &Path, id: &str) -> String {
        app_db::open(db)
            .unwrap()
            .query_row("SELECT network_settings_json FROM saved_connections WHERE id = ?1", [id], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn profiles_list_by_name_and_replace_by_id_keeping_their_creation_time() {
        let (_dir, db) = temp_db();
        let keep: Rewrite<'_> = &|_, _| None;
        assert!(list(&db).unwrap().is_empty());
        upsert(&db, &profile("b", "beta", "{}"), keep).unwrap();
        upsert(&db, &profile("a", "Alpha", "{}"), keep).unwrap();
        assert_eq!(list(&db).unwrap().iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["Alpha", "beta"]);
        let mut edited = profile("a", "Alpha 2", r#"{"ssh":{}}"#);
        edited.created_at = 99.0;
        edited.updated_at = 5.0;
        upsert(&db, &edited, keep).unwrap();
        let stored = get(&db, "a").unwrap().unwrap();
        assert_eq!((stored.name.as_str(), stored.created_at, stored.updated_at), ("Alpha 2", 1.0, 5.0));
        assert_eq!(get(&db, "missing").unwrap(), None);
    }

    #[test]
    fn the_connections_linked_to_a_profile_are_found_and_counted() {
        let (_dir, db) = temp_db();
        connection(&db, "c1", "One", r#"{"ssh":{"isEnabled":true,"profileId":"p1"}}"#);
        connection(&db, "c2", "Two", r#"{"ssh":{"isEnabled":true,"profileId":"p1"}}"#);
        connection(&db, "c3", "Three", r#"{"ssh":{"isEnabled":true,"profileId":"p2"}}"#);
        connection(&db, "c4", "Own", r#"{"ssh":{"isEnabled":true,"host":"profileId"}}"#);
        connection(&db, "c5", "Plain", "{}");
        let linked = linked_to(&db, "p1").unwrap();
        assert_eq!(linked.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["c1", "c2"]);
        let counts = link_counts(&db).unwrap();
        assert_eq!((counts.get("p1"), counts.get("p2"), counts.len()), (Some(&2), Some(&1), 2));
        assert_eq!(profile_id_of(r#"{"ssh":{"profileId":" "}}"#), None);
        assert_eq!(profile_id_of("not json"), None);
    }

    #[test]
    fn an_edit_refreshes_every_linked_connection_in_the_same_write() {
        let (_dir, db) = temp_db();
        connection(&db, "c1", "One", r#"{"ssh":{"isEnabled":true,"profileId":"p1","host":"old"}}"#);
        connection(&db, "c2", "Two", r#"{"ssh":{"isEnabled":true,"host":"mine"}}"#);
        upsert(&db, &profile("p1", "P", "{}"), &|_, _| None).unwrap();
        let refresh = |network: &str, settings: &str| Some(network.replace("old", settings));
        let changed = upsert(&db, &profile("p1", "P", "new"), &refresh).unwrap();
        assert_eq!(changed, ["c1"]);
        assert!(network_of(&db, "c1").contains(r#""host":"new""#));
        assert!(network_of(&db, "c2").contains("mine"), "a connection with its own route is not touched");
    }

    #[test]
    fn deleting_a_profile_detaches_its_connections_before_it_goes() {
        let (_dir, db) = temp_db();
        connection(&db, "c1", "One", r#"{"ssh":{"profileId":"p1"}}"#);
        upsert(&db, &profile("p1", "P", "route"), &|_, _| None).unwrap();
        let detach = |_: &str, settings: &str| Some(format!(r#"{{"ssh":{{"host":"{settings}"}}}}"#));
        assert_eq!(delete(&db, "p1", &detach).unwrap(), ["c1"]);
        assert_eq!(get(&db, "p1").unwrap(), None);
        assert_eq!(network_of(&db, "c1"), r#"{"ssh":{"host":"route"}}"#);
        assert!(delete(&db, "p1", &detach).unwrap().is_empty(), "deleting a missing profile is not an error");
    }
}
