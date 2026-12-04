//! The saved tasks and the history of their runs: the `tasks` and `task_runs` tables of the app
//! database ([`crate::app_db`]).
//!
//! A task is a saved configuration of something the app can already run (a transfer, a backup, a
//! comparison, a SQL script) with a schedule. This module only stores: what a task's settings mean
//! belongs to the app. `settings_json` and `schedule_json` are versioned JSON objects (a `v` key)
//! that the app reads and writes with the keys it does not know kept, so a task saved by a newer
//! build is not damaged by an older one. Neither holds a secret: passwords come from the
//! connection's own saved credentials when the task runs.
//!
//! Every function takes the path of the database and opens it for the call, as
//! [`crate::ssh_profiles`] does.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, OptionalExtension};

use crate::app_db::{self, AppDbError};

/// How many runs of a task are kept: the older ones go with the next run.
pub const RUNS_KEPT: usize = 50;

#[derive(Debug, Clone, PartialEq)]
pub struct TaskRecord {
    pub id: String,
    pub name: String,
    /// `data_transfer`, `backup`, `restore`, `compare_data`, `compare_schema` or `run_script`.
    pub kind: String,
    /// The connection the task works on (the source or the only one).
    pub connection_id: String,
    pub settings_json: String,
    pub schedule_json: String,
    pub enabled: bool,
    /// A run missed while the app was closed runs once at start.
    pub run_missed: bool,
    pub notify_success: bool,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskRun {
    /// 0 until stored.
    pub id: i64,
    pub task_id: String,
    pub started_at: f64,
    pub duration_ms: i64,
    /// `ok`, `failed` or `cancelled`.
    pub outcome: String,
    /// `manual` or `schedule`.
    pub started_by: String,
    pub row_count: Option<i64>,
    pub bytes: Option<i64>,
    pub message: String,
    pub log: String,
    /// The file or folder the run wrote, when it wrote one.
    pub output_path: String,
}

fn at(db: &Path) -> impl Fn(rusqlite::Error) -> AppDbError + '_ {
    move |source| AppDbError::Sqlite { path: db.to_owned(), source }
}

const TASK_COLUMNS: &str = "id, name, kind, connection_id, settings_json, schedule_json, enabled, run_missed, notify_success, created_at, updated_at";

fn task_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRecord> {
    Ok(TaskRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        connection_id: row.get(3)?,
        settings_json: row.get(4)?,
        schedule_json: row.get(5)?,
        enabled: row.get(6)?,
        run_missed: row.get(7)?,
        notify_success: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

const RUN_COLUMNS: &str = "id, task_id, started_at, duration_ms, outcome, started_by, row_count, bytes, message, log, output_path";

fn run_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRun> {
    Ok(TaskRun {
        id: row.get(0)?,
        task_id: row.get(1)?,
        started_at: row.get(2)?,
        duration_ms: row.get(3)?,
        outcome: row.get(4)?,
        started_by: row.get(5)?,
        row_count: row.get(6)?,
        bytes: row.get(7)?,
        message: row.get(8)?,
        log: row.get(9)?,
        output_path: row.get(10)?,
    })
}

/// Every task, by name.
pub fn list(db: &Path) -> Result<Vec<TaskRecord>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!("SELECT {TASK_COLUMNS} FROM tasks ORDER BY name COLLATE NOCASE, created_at, id"))
        .map_err(at(db))?;
    let rows = statement.query_map([], task_of).map_err(at(db))?;
    rows.collect::<Result<_, _>>().map_err(at(db))
}

pub fn get(db: &Path, id: &str) -> Result<Option<TaskRecord>, AppDbError> {
    let conn = app_db::open(db)?;
    conn.query_row(&format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"), [id], task_of).optional().map_err(at(db))
}

/// Inserts the task or replaces the one with its id (`created_at` of an existing one is kept).
pub fn save(db: &Path, task: &TaskRecord) -> Result<(), AppDbError> {
    let conn = app_db::open(db)?;
    conn.execute(
        &format!(
            "INSERT INTO tasks ({TASK_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, kind = excluded.kind, connection_id = excluded.connection_id,
                 settings_json = excluded.settings_json, schedule_json = excluded.schedule_json, enabled = excluded.enabled,
                 run_missed = excluded.run_missed, notify_success = excluded.notify_success, updated_at = excluded.updated_at"
        ),
        params![
            task.id,
            task.name,
            task.kind,
            task.connection_id,
            task.settings_json,
            task.schedule_json,
            task.enabled,
            task.run_missed,
            task.notify_success,
            task.created_at,
            task.updated_at
        ],
    )
    .map_err(at(db))?;
    Ok(())
}

/// Deletes the task and its runs.
pub fn delete(db: &Path, id: &str) -> Result<(), AppDbError> {
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    tx.execute("DELETE FROM task_runs WHERE task_id = ?1", [id]).map_err(at(db))?;
    tx.execute("DELETE FROM tasks WHERE id = ?1", [id]).map_err(at(db))?;
    tx.commit().map_err(at(db))
}

/// Stores a finished run and drops the task's runs beyond the last [`RUNS_KEPT`]; the id it got.
pub fn add_run(db: &Path, run: &TaskRun) -> Result<i64, AppDbError> {
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    tx.execute(
        "INSERT INTO task_runs (task_id, started_at, duration_ms, outcome, started_by, row_count, bytes, message, log, output_path)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![run.task_id, run.started_at, run.duration_ms, run.outcome, run.started_by, run.row_count, run.bytes, run.message, run.log, run.output_path],
    )
    .map_err(at(db))?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "DELETE FROM task_runs WHERE task_id = ?1 AND id NOT IN
             (SELECT id FROM task_runs WHERE task_id = ?1 ORDER BY started_at DESC, id DESC LIMIT ?2)",
        params![run.task_id, RUNS_KEPT as i64],
    )
    .map_err(at(db))?;
    tx.commit().map_err(at(db))?;
    Ok(id)
}

/// The runs of a task, newest first.
pub fn runs(db: &Path, task_id: &str) -> Result<Vec<TaskRun>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!("SELECT {RUN_COLUMNS} FROM task_runs WHERE task_id = ?1 ORDER BY started_at DESC, id DESC"))
        .map_err(at(db))?;
    let rows = statement.query_map([task_id], run_of).map_err(at(db))?;
    rows.collect::<Result<_, _>>().map_err(at(db))
}

/// The latest run of every task that has one, by task id.
pub fn last_runs(db: &Path) -> Result<HashMap<String, TaskRun>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM task_runs r WHERE id = (SELECT id FROM task_runs WHERE task_id = r.task_id ORDER BY started_at DESC, id DESC LIMIT 1)"
        ))
        .map_err(at(db))?;
    let rows = statement.query_map([], run_of).map_err(at(db))?;
    let mut last = HashMap::new();
    for run in rows {
        let run = run.map_err(at(db))?;
        last.insert(run.task_id.clone(), run);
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

    fn task(id: &str, name: &str) -> TaskRecord {
        TaskRecord {
            id: id.into(),
            name: name.into(),
            kind: "run_script".into(),
            connection_id: "c1".into(),
            settings_json: r#"{"v":1,"future":{"keep":true}}"#.into(),
            schedule_json: r#"{"v":1,"kind":"none"}"#.into(),
            enabled: true,
            run_missed: false,
            notify_success: false,
            created_at: 1.0,
            updated_at: 1.0,
        }
    }

    fn run(task_id: &str, at: f64, outcome: &str) -> TaskRun {
        TaskRun {
            id: 0,
            task_id: task_id.into(),
            started_at: at,
            duration_ms: 12,
            outcome: outcome.into(),
            started_by: "manual".into(),
            row_count: Some(3),
            bytes: None,
            message: "done".into(),
            log: "line".into(),
            output_path: String::new(),
        }
    }

    #[test]
    fn tasks_list_by_name_and_replace_by_id_keeping_their_creation_time_and_unknown_json() {
        let (_dir, db) = temp_db();
        assert!(list(&db).unwrap().is_empty());
        save(&db, &task("b", "beta")).unwrap();
        save(&db, &task("a", "Alpha")).unwrap();
        assert_eq!(list(&db).unwrap().iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Alpha", "beta"]);
        let mut edited = task("a", "Alpha 2");
        edited.created_at = 99.0;
        edited.updated_at = 5.0;
        edited.enabled = false;
        save(&db, &edited).unwrap();
        let stored = get(&db, "a").unwrap().unwrap();
        assert_eq!((stored.name.as_str(), stored.created_at, stored.updated_at, stored.enabled), ("Alpha 2", 1.0, 5.0, false));
        assert_eq!(stored.settings_json, r#"{"v":1,"future":{"keep":true}}"#, "the JSON is stored as given");
        assert_eq!(get(&db, "missing").unwrap(), None);
    }

    #[test]
    fn only_the_last_runs_of_a_task_are_kept_and_deleting_the_task_takes_its_runs() {
        let (_dir, db) = temp_db();
        save(&db, &task("a", "A")).unwrap();
        save(&db, &task("b", "B")).unwrap();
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
        assert_eq!(runs(&db, "b").unwrap().len(), 1, "another task's runs stay");
    }
}
