//! The saved replication groups and the history of their runs: the
//! `replication_groups` and `replication_group_runs` tables of the app database
//! ([`crate::app_db`]).
//!
//! A replication group is a set of saved connections that replicate to each other (a
//! PostgreSQL logical-replication mesh, say), with the topology and presentation metadata
//! the app chose for it. This module only stores: what the body means belongs to the
//! replication dialect and its front end. `body_json` and `result_json` are versioned
//! JSON objects (a `v` key) that the caller reads and writes with unknown keys kept, so
//! a group saved by a newer build is not damaged by an older one. No secret is stored: a node names a
//! saved connection, and the connection's own saved credentials are used when a run
//! needs them.
//!
//! Every function takes the path of the database and opens it for the call, as
//! [`crate::tasks`] does.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::app_db::{self, AppDbError};

/// How many runs of a group are kept: the older ones go with the next run.
pub const RUNS_KEPT: usize = 50;

#[derive(Debug, Clone, PartialEq)]
pub struct GroupRecord {
    pub id: String,
    pub name: String,
    /// The driver id of the connections' kind (`postgresql`, ...); the app maps it back
    /// with `ConnectionKind::from_persisted`.
    pub family: String,
    /// The versioned JSON body, opaque to this module: v1 nodes, topology and pairs,
    /// plus app-owned presentation metadata (`engine-replication` reads and writes the
    /// body, unknown keys kept).
    pub body_json: String,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupRun {
    /// 0 until stored.
    pub id: i64,
    pub group_id: String,
    /// `health` for this build; older free-form kinds remain readable.
    pub kind: String,
    pub started_at: f64,
    pub duration_ms: i64,
    /// `ok`, `failed` or `cancelled`.
    pub outcome: String,
    /// `manual` or `schedule`.
    pub started_by: String,
    /// The versioned JSON result, currently per-node health; older kinds stay opaque.
    pub result_json: String,
    pub message: String,
}

fn at(db: &Path) -> impl Fn(rusqlite::Error) -> AppDbError + '_ {
    move |source| AppDbError::Sqlite { path: db.to_owned(), source }
}

const GROUP_COLUMNS: &str = "id, name, family, body_json, created_at, updated_at";

fn group_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<GroupRecord> {
    Ok(GroupRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        family: row.get(2)?,
        body_json: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

const RUN_COLUMNS: &str = "id, group_id, kind, started_at, duration_ms, outcome, started_by, result_json, message";

fn run_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<GroupRun> {
    Ok(GroupRun {
        id: row.get(0)?,
        group_id: row.get(1)?,
        kind: row.get(2)?,
        started_at: row.get(3)?,
        duration_ms: row.get(4)?,
        outcome: row.get(5)?,
        started_by: row.get(6)?,
        result_json: row.get(7)?,
        message: row.get(8)?,
    })
}

/// Every group, by name.
pub fn list(db: &Path) -> Result<Vec<GroupRecord>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!("SELECT {GROUP_COLUMNS} FROM replication_groups ORDER BY name COLLATE NOCASE, created_at, id"))
        .map_err(at(db))?;
    let rows = statement.query_map([], group_of).map_err(at(db))?;
    rows.collect::<Result<_, _>>().map_err(at(db))
}

pub fn get(db: &Path, id: &str) -> Result<Option<GroupRecord>, AppDbError> {
    let conn = app_db::open(db)?;
    conn.query_row(&format!("SELECT {GROUP_COLUMNS} FROM replication_groups WHERE id = ?1"), [id], group_of).optional().map_err(at(db))
}

fn save_on(conn: &Connection, group: &GroupRecord) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO replication_groups ({GROUP_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, family = excluded.family,
                 body_json = excluded.body_json, updated_at = excluded.updated_at"
        ),
        params![group.id, group.name, group.family, group.body_json, group.created_at, group.updated_at],
    )?;
    Ok(())
}

/// Inserts the group or replaces the one with its id (`created_at` of an existing one is kept).
pub fn save(db: &Path, group: &GroupRecord) -> Result<(), AppDbError> {
    let conn = app_db::open(db)?;
    save_on(&conn, group).map_err(at(db))
}

/// Deletes the group and its runs.
pub fn delete(db: &Path, id: &str) -> Result<(), AppDbError> {
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    tx.execute("DELETE FROM replication_group_runs WHERE group_id = ?1", [id]).map_err(at(db))?;
    tx.execute("DELETE FROM replication_groups WHERE id = ?1", [id]).map_err(at(db))?;
    tx.commit().map_err(at(db))
}

fn add_run_on(conn: &Connection, run: &GroupRun) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO replication_group_runs (group_id, kind, started_at, duration_ms, outcome, started_by, result_json, message)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![run.group_id, run.kind, run.started_at, run.duration_ms, run.outcome, run.started_by, run.result_json, run.message],
    )?;
    let id = conn.last_insert_rowid();
    conn.execute(
        "DELETE FROM replication_group_runs WHERE group_id = ?1 AND id NOT IN
             (SELECT id FROM replication_group_runs WHERE group_id = ?1 ORDER BY started_at DESC, id DESC LIMIT ?2)",
        params![run.group_id, RUNS_KEPT as i64],
    )?;
    Ok(id)
}

/// Stores a finished run and drops the group's runs beyond the last [`RUNS_KEPT`]; the id it got.
pub fn add_run(db: &Path, run: &GroupRun) -> Result<i64, AppDbError> {
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    let id = add_run_on(&tx, run).map_err(at(db))?;
    tx.commit().map_err(at(db))?;
    Ok(id)
}

/// The runs of a group, newest first.
pub fn runs(db: &Path, group_id: &str) -> Result<Vec<GroupRun>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!("SELECT {RUN_COLUMNS} FROM replication_group_runs WHERE group_id = ?1 ORDER BY started_at DESC, id DESC"))
        .map_err(at(db))?;
    let rows = statement.query_map([group_id], run_of).map_err(at(db))?;
    rows.collect::<Result<_, _>>().map_err(at(db))
}

/// The latest run of every group that has one, by group id.
pub fn last_runs(db: &Path) -> Result<HashMap<String, GroupRun>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM replication_group_runs r WHERE id = (SELECT id FROM replication_group_runs WHERE group_id = r.group_id ORDER BY started_at DESC, id DESC LIMIT 1)"
        ))
        .map_err(at(db))?;
    let rows = statement.query_map([], run_of).map_err(at(db))?;
    let mut last = HashMap::new();
    for run in rows {
        let run = run.map_err(at(db))?;
        last.insert(run.group_id.clone(), run);
    }
    Ok(last)
}

/// The latest health run of every group that has one, by group id. Runs of other
/// kinds neither hide an earlier health run nor appear in the central health map.
pub fn last_health_runs(db: &Path) -> Result<HashMap<String, GroupRun>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM replication_group_runs r WHERE kind = 'health' AND id = (SELECT id FROM replication_group_runs WHERE group_id = r.group_id AND kind = 'health' ORDER BY started_at DESC, id DESC LIMIT 1)"
        ))
        .map_err(at(db))?;
    let rows = statement.query_map([], run_of).map_err(at(db))?;
    let mut last = HashMap::new();
    for run in rows {
        let run = run.map_err(at(db))?;
        last.insert(run.group_id.clone(), run);
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(app_db::FILE_NAME);
        (dir, path)
    }

    fn group(id: &str, name: &str) -> GroupRecord {
        GroupRecord {
            id: id.into(),
            name: name.into(),
            family: "postgresql".into(),
            body_json: r#"{"v":1,"nodes":[],"future":{"keep":true}}"#.into(),
            created_at: 1.0,
            updated_at: 1.0,
        }
    }

    fn run(group_id: &str, at: f64, outcome: &str) -> GroupRun {
        GroupRun {
            id: 0,
            group_id: group_id.into(),
            kind: "health".into(),
            started_at: at,
            duration_ms: 12,
            outcome: outcome.into(),
            started_by: "manual".into(),
            result_json: r#"{"v":1}"#.into(),
            message: "done".into(),
        }
    }

    #[test]
    fn groups_list_by_name_and_replace_by_id_keeping_their_creation_time_and_unknown_json() {
        let (_dir, db) = temp_db();
        assert!(list(&db).unwrap().is_empty());
        save(&db, &group("b", "beta")).unwrap();
        save(&db, &group("a", "Alpha")).unwrap();
        assert_eq!(list(&db).unwrap().iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), ["Alpha", "beta"]);
        let mut edited = group("a", "Alpha 2");
        edited.created_at = 99.0;
        edited.updated_at = 5.0;
        edited.family = "mysql".into();
        save(&db, &edited).unwrap();
        let stored = get(&db, "a").unwrap().unwrap();
        assert_eq!(
            (stored.name.as_str(), stored.family.as_str(), stored.created_at, stored.updated_at),
            ("Alpha 2", "mysql", 1.0, 5.0)
        );
        assert_eq!(stored.body_json, r#"{"v":1,"nodes":[],"future":{"keep":true}}"#, "the JSON is stored as given");
        assert_eq!(get(&db, "missing").unwrap(), None);
    }

    #[test]
    fn only_the_last_runs_of_a_group_are_kept_and_deleting_the_group_takes_its_runs() {
        let (_dir, db) = temp_db();
        save(&db, &group("a", "A")).unwrap();
        save(&db, &group("b", "B")).unwrap();
        for n in 0..(RUNS_KEPT + 5) {
            add_run(&db, &run("a", n as f64, "ok")).unwrap();
        }
        add_run(&db, &run("b", 1.0, "failed")).unwrap();
        let kept = runs(&db, "a").unwrap();
        assert_eq!(kept.len(), RUNS_KEPT);
        assert_eq!((kept[0].started_at, kept[RUNS_KEPT - 1].started_at), ((RUNS_KEPT + 4) as f64, 5.0), "newest first, the oldest went");
        let last = last_runs(&db).unwrap();
        assert_eq!((last["a"].started_at, last["b"].outcome.as_str(), last.len()), ((RUNS_KEPT + 4) as f64, "failed", 2));
        delete(&db, "a").unwrap();
        assert!(runs(&db, "a").unwrap().is_empty() && get(&db, "a").unwrap().is_none());
        assert_eq!(runs(&db, "b").unwrap().len(), 1, "another group's runs stay");
    }

    #[test]
    fn last_health_runs_uses_latest_health_and_ignores_other_kinds() {
        let (_dir, db) = temp_db();
        save(&db, &group("a", "A")).unwrap();
        save(&db, &group("b", "B")).unwrap();
        add_run(&db, &run("a", 1.0, "ok")).unwrap();
        add_run(&db, &run("a", 3.0, "failed")).unwrap();
        let mut compare = run("a", 4.0, "ok");
        compare.kind = "compare".into();
        add_run(&db, &compare).unwrap();
        let mut other = run("b", 5.0, "ok");
        other.kind = "compare".into();
        add_run(&db, &other).unwrap();

        let health = last_health_runs(&db).unwrap();
        assert_eq!(health.len(), 1);
        assert_eq!((health["a"].started_at, health["a"].outcome.as_str()), (3.0, "failed"));
        assert_eq!(last_runs(&db).unwrap()["a"].kind, "compare");
    }
}
