//! The virtual keys a user declared: the `virtual_keys` table of the app database
//! ([`crate::app_db`]).
//!
//! A virtual key is a primary or unique key of a table or view that has none, or a foreign key
//! between two tables, kept only here: nothing is ever sent to the server. A row belongs to a
//! connection and to the table it is declared on (`database`, `schema`, `table`; a part the engine
//! has no use for is empty). A foreign key names its target the same way (`ref_database`,
//! `ref_schema`, `ref_table`), always on the same connection. What a key means
//! (the row key of an edit, the link a cell follows) belongs to the app; this module only stores.
//!
//! Every function takes the path of the database (the app passes [`crate::app_db::default_path`];
//! tests pass a file of their own) and opens it for the call, as [`crate::pinned_nodes`] does. The
//! rows of a connection go with it ([`remove_connection`]).

use std::path::Path;

use rusqlite::params;

use crate::app_db::{self, AppDbError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Primary,
    Unique,
    Foreign,
}

impl Kind {
    fn text(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Unique => "unique",
            Self::Foreign => "foreign",
        }
    }

    fn from_text(text: &str) -> Option<Self> {
        match text {
            "primary" => Some(Self::Primary),
            "unique" => Some(Self::Unique),
            "foreign" => Some(Self::Foreign),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualKey {
    /// The row id; ignored by [`add`].
    pub id: i64,
    pub database: String,
    pub schema: String,
    pub table: String,
    pub kind: Kind,
    pub name: String,
    pub columns: Vec<String>,
    /// A foreign key: where it points (empty for the other kinds).
    pub ref_database: String,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

/// A statement that failed.
fn at(db: &Path) -> impl Fn(rusqlite::Error) -> AppDbError + '_ {
    move |source| AppDbError::Sqlite { path: db.to_owned(), source }
}

fn json_list(list: &[String]) -> String {
    serde_json::to_string(list).unwrap_or_else(|_| "[]".into())
}

fn parse_list(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap_or_default()
}

/// Why a key is not stored.
fn invalid(key: &VirtualKey) -> Option<&'static str> {
    if key.table.is_empty() || key.columns.is_empty() || key.columns.iter().any(String::is_empty) {
        return Some("a virtual key needs a table and at least one column");
    }
    if key.kind == Kind::Foreign {
        if key.ref_table.is_empty() || key.ref_columns.len() != key.columns.len() || key.ref_columns.iter().any(String::is_empty) {
            return Some("a virtual foreign key needs a target table and one target column per column");
        }
    } else if !key.ref_table.is_empty() || !key.ref_columns.is_empty() {
        return Some("only a foreign key has a target");
    }
    None
}

const COLUMNS: &str = "id, database, schema_name, table_name, kind, name, columns_json, ref_database, ref_schema, ref_table, ref_columns_json";

/// Every key of `connection_id`, in the order they were declared.
pub fn list(db: &Path, connection_id: &str) -> Result<Vec<VirtualKey>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!("SELECT {COLUMNS} FROM virtual_keys WHERE connection_id = ?1 ORDER BY id"))
        .map_err(at(db))?;
    let rows = statement.query_map([connection_id], row_of).map_err(at(db))?;
    Ok(rows.collect::<Result<Vec<_>, _>>().map_err(at(db))?.into_iter().flatten().collect())
}

/// Every key of every connection, as `(connection_id, key)`.
pub fn list_all(db: &Path) -> Result<Vec<(String, VirtualKey)>, AppDbError> {
    let conn = app_db::open(db)?;
    let mut statement = conn
        .prepare(&format!("SELECT {COLUMNS}, connection_id FROM virtual_keys ORDER BY id"))
        .map_err(at(db))?;
    let rows = statement
        .query_map([], |row| Ok((row_of(row)?, row.get::<_, String>(11)?)))
        .map_err(at(db))?;
    Ok(rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(at(db))?
        .into_iter()
        .filter_map(|(key, connection)| key.map(|key| (connection, key)))
        .collect())
}

/// A row, or `None` for a kind a later build wrote that this one does not know.
fn row_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<VirtualKey>> {
    let kind: String = row.get(4)?;
    let Some(kind) = Kind::from_text(&kind) else { return Ok(None) };
    Ok(Some(VirtualKey {
        id: row.get(0)?,
        database: row.get(1)?,
        schema: row.get(2)?,
        table: row.get(3)?,
        kind,
        name: row.get(5)?,
        columns: parse_list(&row.get::<_, String>(6)?),
        ref_database: row.get(7)?,
        ref_schema: row.get(8)?,
        ref_table: row.get(9)?,
        ref_columns: parse_list(&row.get::<_, String>(10)?),
    }))
}

/// Declares `key` on `connection_id` and returns its row id. A table has one virtual primary key:
/// a new one replaces the old. The same key declared twice is stored once (its row id comes back).
pub fn add(db: &Path, connection_id: &str, key: &VirtualKey, now: f64) -> Result<i64, AppDbError> {
    if let Some(reason) = invalid(key) {
        return Err(AppDbError::Sqlite {
            path: db.to_owned(),
            source: rusqlite::Error::InvalidParameterName(reason.into()),
        });
    }
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    if key.kind == Kind::Primary {
        tx.execute(
            "DELETE FROM virtual_keys WHERE connection_id = ?1 AND database = ?2 AND schema_name = ?3 AND table_name = ?4 AND kind = 'primary'",
            params![connection_id, key.database, key.schema, key.table],
        )
        .map_err(at(db))?;
    }
    let existing = tx.query_row(
        "SELECT id FROM virtual_keys WHERE connection_id = ?1 AND database = ?2 AND schema_name = ?3 AND table_name = ?4
           AND kind = ?5 AND columns_json = ?6 AND ref_database = ?7 AND ref_schema = ?8 AND ref_table = ?9 AND ref_columns_json = ?10",
        params![
            connection_id,
            key.database,
            key.schema,
            key.table,
            key.kind.text(),
            json_list(&key.columns),
            key.ref_database,
            key.ref_schema,
            key.ref_table,
            json_list(&key.ref_columns)
        ],
        |row| row.get::<_, i64>(0),
    );
    let id = match existing {
        Ok(id) => id,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            tx.execute(
                "INSERT INTO virtual_keys (connection_id, database, schema_name, table_name, kind, name, columns_json, ref_database, ref_schema, ref_table, ref_columns_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    connection_id,
                    key.database,
                    key.schema,
                    key.table,
                    key.kind.text(),
                    key.name,
                    json_list(&key.columns),
                    key.ref_database,
                    key.ref_schema,
                    key.ref_table,
                    json_list(&key.ref_columns),
                    now
                ],
            )
            .map_err(at(db))?;
            tx.last_insert_rowid()
        }
        Err(error) => return Err(at(db)(error)),
    };
    tx.commit().map_err(at(db))?;
    Ok(id)
}

/// Removes the key with row id `id` of `connection_id`; whether there was one.
pub fn remove(db: &Path, connection_id: &str, id: i64) -> Result<bool, AppDbError> {
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    let removed = tx
        .execute("DELETE FROM virtual_keys WHERE connection_id = ?1 AND id = ?2", params![connection_id, id])
        .map_err(at(db))?;
    tx.commit().map_err(at(db))?;
    Ok(removed > 0)
}

/// Removes every key of `connection_id` (the connection was deleted).
pub fn remove_connection(db: &Path, connection_id: &str) -> Result<(), AppDbError> {
    let mut conn = app_db::open(db)?;
    let tx = app_db::write_transaction(&mut conn).map_err(at(db))?;
    tx.execute("DELETE FROM virtual_keys WHERE connection_id = ?1", [connection_id])
        .map_err(at(db))?;
    tx.commit().map_err(at(db))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(app_db::FILE_NAME);
        (dir, path)
    }

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn key(table: &str, kind: Kind, columns: &[&str]) -> VirtualKey {
        VirtualKey {
            id: 0,
            database: "shop".into(),
            schema: "public".into(),
            table: table.into(),
            kind,
            name: format!("vk_{table}"),
            columns: names(columns),
            ref_database: String::new(),
            ref_schema: String::new(),
            ref_table: String::new(),
            ref_columns: Vec::new(),
        }
    }

    fn foreign(table: &str, columns: &[&str], ref_schema: &str, ref_table: &str, ref_columns: &[&str]) -> VirtualKey {
        VirtualKey {
            ref_database: "shop".into(),
            ref_schema: ref_schema.into(),
            ref_table: ref_table.into(),
            ref_columns: names(ref_columns),
            ..key(table, Kind::Foreign, columns)
        }
    }

    #[test]
    fn keys_round_trip_in_the_order_they_were_declared() {
        let (_dir, db) = temp_db();
        assert!(list(&db, "c1").unwrap().is_empty());
        let a = add(&db, "c1", &key("events", Kind::Primary, &["tenant", "id"]), 1.0).unwrap();
        let b = add(&db, "c1", &foreign("events", &["user_id"], "auth", "users", &["id"]), 2.0).unwrap();
        let listed = list(&db, "c1").unwrap();
        assert_eq!(listed.iter().map(|key| key.id).collect::<Vec<_>>(), [a, b]);
        assert_eq!(listed[0].columns, ["tenant", "id"]);
        assert_eq!((listed[1].kind, listed[1].ref_schema.as_str(), listed[1].ref_table.as_str()), (Kind::Foreign, "auth", "users"));
        assert_eq!(listed[1].ref_columns, ["id"]);
        assert_eq!(list_all(&db).unwrap().len(), 2);
    }

    #[test]
    fn a_table_has_one_virtual_primary_key_and_the_same_key_is_stored_once() {
        let (_dir, db) = temp_db();
        add(&db, "c1", &key("t", Kind::Primary, &["a"]), 1.0).unwrap();
        add(&db, "c1", &key("t", Kind::Primary, &["b"]), 2.0).unwrap();
        let listed = list(&db, "c1").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].columns, ["b"]);
        let first = add(&db, "c1", &key("t", Kind::Unique, &["c"]), 3.0).unwrap();
        assert_eq!(add(&db, "c1", &key("t", Kind::Unique, &["c"]), 4.0).unwrap(), first);
        assert_eq!(list(&db, "c1").unwrap().len(), 2);
        // Another table's primary key is not replaced.
        add(&db, "c1", &key("u", Kind::Primary, &["a"]), 5.0).unwrap();
        assert_eq!(list(&db, "c1").unwrap().len(), 3);
    }

    #[test]
    fn a_key_that_makes_no_sense_is_refused() {
        let (_dir, db) = temp_db();
        assert!(add(&db, "c1", &key("t", Kind::Primary, &[]), 1.0).is_err());
        assert!(add(&db, "c1", &key("t", Kind::Primary, &[""]), 1.0).is_err());
        assert!(add(&db, "c1", &foreign("t", &["a", "b"], "", "u", &["id"]), 1.0).is_err(), "unequal column counts");
        assert!(add(&db, "c1", &foreign("t", &["a"], "", "", &["id"]), 1.0).is_err(), "no target table");
        assert!(add(&db, "c1", &VirtualKey { ref_table: "u".into(), ..key("t", Kind::Unique, &["a"]) }, 1.0).is_err(), "a target on a unique key");
        assert!(list(&db, "c1").unwrap().is_empty());
    }

    #[test]
    fn keys_belong_to_their_connection_and_go_with_it() {
        let (_dir, db) = temp_db();
        let id = add(&db, "c1", &key("t", Kind::Unique, &["a"]), 1.0).unwrap();
        add(&db, "c2", &key("t", Kind::Unique, &["a"]), 1.0).unwrap();
        assert!(!remove(&db, "c2", id).unwrap(), "another connection's row id");
        assert!(remove(&db, "c1", id).unwrap());
        assert!(!remove(&db, "c1", id).unwrap());
        add(&db, "c1", &key("t", Kind::Unique, &["b"]), 1.0).unwrap();
        remove_connection(&db, "c1").unwrap();
        assert!(list(&db, "c1").unwrap().is_empty());
        assert_eq!(list(&db, "c2").unwrap().len(), 1);
    }

    #[test]
    fn a_kind_a_later_build_wrote_is_skipped_not_an_error() {
        let (_dir, db) = temp_db();
        add(&db, "c1", &key("t", Kind::Unique, &["a"]), 1.0).unwrap();
        let conn = app_db::open(&db).unwrap();
        conn.execute(
            "INSERT INTO virtual_keys (connection_id, database, schema_name, table_name, kind, name, columns_json, ref_database, ref_schema, ref_table, ref_columns_json, created_at)
             VALUES ('c1', '', '', 't', 'check', 'x', '[]', '', '', '', '[]', 1.0)",
            [],
        )
        .unwrap();
        drop(conn);
        assert_eq!(list(&db, "c1").unwrap().len(), 1);
    }
}
