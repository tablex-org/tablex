//! Virtual keys as the app uses them (no GPUI): the keys a user declared on a table or view, kept in the app database
//! (`engine_storage::virtual_keys`) and never sent to the server.
//!
//! * A virtual primary or unique key is the row key of a table or view that has no real one: [`apply_row_key`] marks its columns
//!   as the key of the table's columns, so a grid edit or delete is addressed by it (the driver refuses a change that does not hit
//!   exactly one row, and rolls the batch back).
//! * A virtual foreign key is a link like a real one: [`foreign_keys`] writes the ones that leave a table and the ones that reach it
//!   in the form the drivers report them, with the name marked "(virtual)".
//! * [`suggestions`] proposes foreign keys from column names; nothing is stored until the user adds one.
//!
//! A real key always wins: nothing here changes a table that has its own.

use std::collections::HashMap;
use std::path::PathBuf;

use engine_storage::virtual_keys::{Kind, VirtualKey};

use crate::catalog::{CatalogColumn, CatalogForeignKey, TableProperties};

/// The table a key is declared on, or looked up for: the same three parts the keys are stored by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place<'a> {
    pub database: &'a str,
    pub schema: &'a str,
    pub table: &'a str,
}

fn on(key: &VirtualKey, place: Place<'_>) -> bool {
    key.database == place.database && key.schema == place.schema && key.table == place.table
}

/// The same key declared twice (the name and the row id do not count).
fn same_key(a: &VirtualKey, b: &VirtualKey) -> bool {
    (a.database.as_str(), a.schema.as_str(), a.table.as_str(), a.kind, &a.columns, a.ref_database.as_str(), a.ref_schema.as_str(), a.ref_table.as_str(), &a.ref_columns)
        == (b.database.as_str(), b.schema.as_str(), b.table.as_str(), b.kind, &b.columns, b.ref_database.as_str(), b.ref_schema.as_str(), b.ref_table.as_str(), &b.ref_columns)
}

/// The keys of the connections, in memory: read once at start and updated as the user declares and removes them. `db` is where
/// they are stored (`None`: in memory only, a UI scenario or a test).
#[derive(Default)]
pub struct Registry {
    pub db: Option<PathBuf>,
    by_connection: HashMap<String, Vec<VirtualKey>>,
}

impl Registry {
    /// The keys of `connection` (its id in the form the store uses).
    pub fn of(&self, connection: &str) -> &[VirtualKey] {
        self.by_connection.get(connection).map_or(&[], Vec::as_slice)
    }

    /// The connections that have keys.
    pub fn connections(&self) -> Vec<String> {
        self.by_connection.iter().filter(|(_, keys)| !keys.is_empty()).map(|(connection, _)| connection.clone()).collect()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.by_connection.values().all(Vec::is_empty)
    }

    /// Replaces everything with what the store holds.
    pub fn set_all(&mut self, rows: Vec<(String, VirtualKey)>) {
        self.by_connection.clear();
        for (connection, key) in rows {
            self.by_connection.entry(connection).or_default().push(key);
        }
    }

    /// The id a key kept in memory only gets: the one of the same key declared before, else a new one.
    pub fn id_for(&self, connection: &str, key: &VirtualKey) -> i64 {
        self.of(connection)
            .iter()
            .find(|other| same_key(other, key))
            .map_or_else(|| self.by_connection.values().flatten().map(|key| key.id).max().unwrap_or(0) + 1, |other| other.id)
    }

    /// Keeps `key` (a new primary key of a table replaces its old one, the same key is kept once).
    pub fn insert(&mut self, connection: &str, key: VirtualKey) {
        let keys = self.by_connection.entry(connection.to_owned()).or_default();
        if key.kind == Kind::Primary {
            keys.retain(|other| !(other.kind == Kind::Primary && on(other, Place { database: &key.database, schema: &key.schema, table: &key.table })));
        }
        keys.retain(|other| other.id != key.id && !same_key(other, &key));
        keys.push(key);
    }

    pub fn remove(&mut self, connection: &str, id: i64) {
        if let Some(keys) = self.by_connection.get_mut(connection) {
            keys.retain(|key| key.id != id);
        }
    }

    #[cfg(test)]
    pub fn remove_connection(&mut self, connection: &str) {
        self.by_connection.remove(connection);
    }
}

/// The keys declared on `place`.
pub fn owned<'a>(keys: &'a [VirtualKey], place: Place<'a>) -> impl Iterator<Item = &'a VirtualKey> + 'a {
    keys.iter().filter(move |key| on(key, place))
}

/// The key a table without a real one is edited by: its virtual primary key, else its first virtual unique key.
pub fn row_key<'a>(keys: &'a [VirtualKey], place: Place<'a>) -> Option<&'a VirtualKey> {
    owned(keys, place).find(|key| key.kind == Kind::Primary).or_else(|| owned(keys, place).find(|key| key.kind == Kind::Unique))
}

/// Marks the columns of the table's virtual row key as its key, when the table has no real key and every column of the virtual one
/// exists. Whether it did.
pub fn apply_row_key(columns: &mut [CatalogColumn], keys: &[VirtualKey], place: Place<'_>) -> bool {
    if columns.iter().any(|column| column.primary_key) {
        return false;
    }
    let Some(key) = row_key(keys, place) else { return false };
    if !key.columns.iter().all(|name| columns.iter().any(|column| column.name == *name)) {
        return false;
    }
    for column in columns.iter_mut().filter(|column| key.columns.contains(&column.name)) {
        column.primary_key = true;
    }
    true
}

/// What the name of a virtual foreign key ends with wherever it is listed.
pub fn marked(name: &str) -> String {
    format!("{name} {}", t!("virtual_keys.mark"))
}

/// `schema.table`, or the bare table where there is no schema.
pub fn qualified(schema: &str, table: &str) -> String {
    if schema.is_empty() { table.to_owned() } else { format!("{schema}.{table}") }
}

/// `schema.table` of one end of a key, seen from the other end's schema: a table of the schema with no name seen from a named one
/// (Spanner's default of GoogleSQL) is marked, as that database's own keys are ([`crate::sql_table::UNNAMED_SCHEMA`]).
fn seen_from(other_schema: &str, schema: &str, table: &str) -> String {
    if schema.is_empty() && !other_schema.is_empty() { format!("{}{table}", crate::sql_table::UNNAMED_SCHEMA) } else { qualified(schema, table) }
}

fn as_foreign_key(key: &VirtualKey) -> CatalogForeignKey {
    CatalogForeignKey {
        name: marked(&key.name),
        table: seen_from(&key.ref_schema, &key.schema, &key.table),
        columns: key.columns.clone(),
        referenced_table: seen_from(&key.schema, &key.ref_schema, &key.ref_table),
        referenced_columns: key.ref_columns.clone(),
        on_update: None,
        on_delete: None,
        definition: None,
    }
}

/// The virtual foreign keys that leave `place` and the ones that reach it, as the drivers report real ones (tables named
/// `schema.table`), each with its name marked.
pub fn foreign_keys(keys: &[VirtualKey], place: Place<'_>) -> (Vec<CatalogForeignKey>, Vec<CatalogForeignKey>) {
    let foreign = || keys.iter().filter(|key| key.kind == Kind::Foreign);
    let leaving = foreign().filter(|key| on(key, place)).map(as_foreign_key).collect();
    let reaching = foreign()
        .filter(|key| key.ref_database == place.database && key.ref_schema == place.schema && key.ref_table == place.table)
        .map(as_foreign_key)
        .collect();
    (leaving, reaching)
}

/// `properties` of `place` with its virtual foreign keys added to the lists the driver reported (a list it did not report is made),
/// for a diagram that draws the relations. Never used for what is edited or written back to the server.
pub fn with_foreign_keys(properties: &mut TableProperties, keys: &[VirtualKey], place: Place<'_>) {
    let (leaving, reaching) = foreign_keys(keys, place);
    if !leaving.is_empty() {
        properties.foreign_keys.get_or_insert_with(Vec::new).extend(leaving);
    }
    if !reaching.is_empty() {
        properties.references.get_or_insert_with(Vec::new).extend(reaching);
    }
}

/// A foreign key worth proposing: `column` of the table looks like a reference to `table`, whose key `key_column` it would point at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub column: String,
    pub table: String,
}

/// The tables `column` may refer to by its name: `<table>_id` or `<table>id` (any letter case), the table named as it is or in its
/// plural (`customer_id` -> `customer`, `customers`; `category_id` -> `categories`), among `tables`.
pub fn suggestions(columns: &[&str], tables: &[String], own_table: &str) -> Vec<Suggestion> {
    let mut found = Vec::new();
    for column in columns {
        let lower = column.to_lowercase();
        let stem = lower.strip_suffix("_id").or_else(|| lower.strip_suffix("id")).filter(|stem| !stem.is_empty());
        let Some(stem) = stem else { continue };
        let stem = stem.trim_end_matches('_');
        let plural_y = stem.strip_suffix('y').map(|root| format!("{root}ies"));
        let candidates = [Some(stem.to_owned()), Some(format!("{stem}s")), Some(format!("{stem}es")), plural_y];
        let table = candidates
            .into_iter()
            .flatten()
            .find_map(|candidate| tables.iter().find(|table| table.to_lowercase() == candidate && table.as_str() != own_table));
        if let Some(table) = table {
            found.push(Suggestion { column: (*column).to_owned(), table: table.clone() });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(table: &str, kind: Kind, columns: &[&str]) -> VirtualKey {
        VirtualKey {
            id: 1,
            database: "shop".into(),
            schema: "public".into(),
            table: table.into(),
            kind,
            name: format!("vk_{table}"),
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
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
            ref_columns: ref_columns.iter().map(|name| (*name).to_owned()).collect(),
            ..key(table, Kind::Foreign, columns)
        }
    }

    fn columns(names: &[&str], key: &[&str]) -> Vec<CatalogColumn> {
        names.iter().map(|name| CatalogColumn { name: (*name).into(), data_type: "integer".into(), primary_key: key.contains(name), ..CatalogColumn::default() }).collect()
    }

    const EVENTS: Place<'static> = Place { database: "shop", schema: "public", table: "events" };

    #[test]
    fn a_table_without_a_real_key_takes_its_virtual_primary_key_before_a_unique_one() {
        let keys = [key("events", Kind::Unique, &["code"]), key("events", Kind::Primary, &["tenant", "id"]), key("other", Kind::Primary, &["x"])];
        let mut table = columns(&["tenant", "id", "code", "note"], &[]);
        assert!(apply_row_key(&mut table, &keys, EVENTS));
        assert_eq!(table.iter().filter(|column| column.primary_key).map(|column| column.name.as_str()).collect::<Vec<_>>(), ["tenant", "id"]);
        // A unique key serves when there is no virtual primary one.
        let mut table = columns(&["tenant", "id", "code", "note"], &[]);
        assert!(apply_row_key(&mut table, &keys[..1], EVENTS));
        assert_eq!(table.iter().filter(|column| column.primary_key).map(|column| column.name.as_str()).collect::<Vec<_>>(), ["code"]);
    }

    #[test]
    fn a_real_key_is_never_replaced_and_a_key_over_a_missing_column_is_not_applied() {
        let keys = [key("events", Kind::Primary, &["code"])];
        let mut real = columns(&["id", "code"], &["id"]);
        assert!(!apply_row_key(&mut real, &keys, EVENTS));
        assert_eq!(real.iter().filter(|column| column.primary_key).count(), 1);
        let mut gone = columns(&["id", "note"], &[]);
        assert!(!apply_row_key(&mut gone, &keys, EVENTS));
        assert!(gone.iter().all(|column| !column.primary_key));
        // Another table, another database, another schema: none.
        let mut table = columns(&["code"], &[]);
        for place in [Place { table: "x", ..EVENTS }, Place { database: "d", ..EVENTS }, Place { schema: "s", ..EVENTS }] {
            assert!(!apply_row_key(&mut table, &keys, place), "{place:?}");
        }
    }

    #[test]
    fn an_end_in_the_schema_with_no_name_is_told_from_the_other_ends_schema() {
        let keys = [VirtualKey { schema: "app".into(), ..foreign("c", &["p_id"], "", "p", &["id"]) }];
        let (leaving, _) = foreign_keys(&keys, Place { database: "shop", schema: "app", table: "c" });
        assert_eq!((leaving[0].table.as_str(), leaving[0].referenced_table.as_str()), ("app.c", "\u{E000}p"));
        // Where no table has a schema (both ends empty), the names stay bare.
        let keys = [VirtualKey { schema: String::new(), ..foreign("c", &["p_id"], "", "p", &["id"]) }];
        let (leaving, _) = foreign_keys(&keys, Place { database: "shop", schema: "", table: "c" });
        assert_eq!((leaving[0].table.as_str(), leaving[0].referenced_table.as_str()), ("c", "p"));
    }

    #[test]
    fn foreign_keys_leave_and_reach_a_table_across_schemas_and_are_marked() {
        let keys = [
            foreign("events", &["user_id"], "auth", "users", &["id"]),
            foreign("audit", &["event_id"], "public", "events", &["id"]),
            foreign("elsewhere", &["event_id"], "other", "events", &["id"]),
            key("events", Kind::Primary, &["id"]),
        ];
        let (leaving, _) = foreign_keys(&keys, EVENTS);
        assert_eq!(leaving.len(), 1);
        assert_eq!((leaving[0].table.as_str(), leaving[0].referenced_table.as_str()), ("public.events", "auth.users"));
        assert!(leaving[0].name.ends_with(&t!("virtual_keys.mark").to_string()), "{}", leaving[0].name);
        let (_, reaching) = foreign_keys(&keys, EVENTS);
        assert_eq!(reaching.len(), 1, "only the key that points at public.events");
        assert_eq!(reaching[0].table, "public.audit");
        let users = Place { database: "shop", schema: "auth", table: "users" };
        assert_eq!(foreign_keys(&keys, users).1.len(), 1);
    }

    #[test]
    fn a_diagram_gets_the_virtual_keys_added_to_what_the_driver_reported() {
        let keys = [foreign("events", &["user_id"], "auth", "users", &["id"])];
        let mut properties = TableProperties { foreign_keys: Some(Vec::new()), ..TableProperties::default() };
        with_foreign_keys(&mut properties, &keys, EVENTS);
        assert_eq!(properties.foreign_keys.as_ref().map(Vec::len), Some(1));
        assert!(properties.references.is_none(), "a list nothing was added to stays as it was");
        let mut none = TableProperties::default();
        with_foreign_keys(&mut none, &[], EVENTS);
        assert!(none.foreign_keys.is_none());
    }

    #[test]
    fn registry_keeps_one_virtual_primary_key_per_table_and_forgets_a_removed_key() {
        let mut registry = Registry::default();
        registry.insert("c", VirtualKey { id: 1, ..key("events", Kind::Primary, &["a"]) });
        registry.insert("c", VirtualKey { id: 2, ..key("events", Kind::Primary, &["b"]) });
        registry.insert("c", VirtualKey { id: 3, ..key("events", Kind::Unique, &["c"]) });
        assert_eq!(registry.of("c").iter().map(|key| key.id).collect::<Vec<_>>(), [2, 3]);
        registry.remove("c", 2);
        assert_eq!(registry.of("c").len(), 1);
        assert!(registry.of("other").is_empty());
        registry.remove_connection("c");
        assert!(registry.is_empty());
    }

    #[test]
    fn a_column_named_after_a_table_suggests_that_table() {
        let tables: Vec<String> = ["customers", "Category", "orders", "users", "events"].iter().map(|name| (*name).to_owned()).collect();
        let found = suggestions(&["id", "customer_id", "Customerid", "category_id", "user_id", "event_id", "note_id", "_id", "orders_id"], &tables, "events");
        let pairs: Vec<(&str, &str)> = found.iter().map(|found| (found.column.as_str(), found.table.as_str())).collect();
        assert_eq!(
            pairs,
            [("customer_id", "customers"), ("Customerid", "customers"), ("category_id", "Category"), ("user_id", "users"), ("orders_id", "orders")],
            "the table itself is not suggested for its own column, and a stem with no table suggests nothing"
        );
    }
}
