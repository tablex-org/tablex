//! The Partitions folder of a partitioned table, and the Partitions sub-tab of its Properties (PostgreSQL, MySQL, MariaDB).
//!
//! The driver's catalog has no kind for partitions, so they are read the way the table estimates and the extensions are: from the
//! server's own catalog (`crate::partitions` has the statements), on a session of its own, off the UI thread:
//!
//! * **Which tables are partitioned**: one statement per namespace, read when a table of it is first opened (drawn open) and kept
//!   with the load generation of the namespace's Tables folder, so a reload of that folder reads it again. A partitioned table
//!   lists a Partitions folder after its others ([`NavigatorState::set_partitioned_tables`]).
//! * **The partitions of one table**: read when its Partitions folder opens (and again on a Refresh). Each row is a table item that
//!   says its bound, rows and size beside the name. A PostgreSQL partition that is partitioned again opens onto a Partitions
//!   folder of its own.
//! * **The Properties sub-tab**: read beside the driver's description of the table; every partition of it (sub-partitions of MySQL
//!   included) in one list.
//!
//! Nothing is read for a folder or a table nobody opens. An error of the server is the folder's error row.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::table_stats::{format_bytes, format_rows, StatsKey};
use super::*;
use crate::connections::ConnectionKind;
use crate::navigator::{TableFolder, TableItemInfo};
use crate::partitions::{self as catalog, PartitionRow};
use crate::properties_model::PropertiesKey;
use crate::sql_account::catalog::TextRows;

/// The state of the read of the partitioned tables of one namespace.
enum SetState {
    Loading,
    Ready,
    /// Read and failed: not asked again until the namespace's Tables folder reloads.
    Failed,
}

struct SetEntry {
    /// The load generation of the namespace's Tables folder it was read for.
    stamp: u64,
    state: SetState,
}

/// What the app keeps of the partitions it read.
#[derive(Default)]
pub(super) struct PartitionsState {
    sets: HashMap<StatsKey, SetEntry>,
    /// The Partitions folders loaded, with how their table is partitioned (`RANGE (created_at)`; empty when unknown).
    folders: HashMap<NavigatorNodeId, String>,
    /// The rows of the loaded folders.
    items: HashMap<NavigatorNodeId, Arc<PartitionRow>>,
}

impl PartitionsState {
    /// How many namespaces were read (tests: one statement per namespace, not one per table).
    #[cfg(test)]
    pub(super) fn namespaces(&self) -> usize {
        self.sets.len()
    }
}

/// The item a partition is in its folder: its name, qualified when its table is in another schema than the folder's.
fn item_name(folder_schema: &str, row: &PartitionRow) -> String {
    if row.schema.is_empty() || row.schema == folder_schema {
        row.name.clone()
    } else {
        format!("{}.{}", row.schema, row.name)
    }
}

/// What a partition row says beside its name: the bound, the rows and the size (the same units the table estimates use), and
/// that a detach is pending.
fn detail(row: &PartitionRow) -> String {
    let mut parts: Vec<String> = Vec::new();
    if row.is_default() {
        parts.push(t!("sidebar.partition_default").into_owned());
    } else if !row.short_bound().is_empty() {
        parts.push(row.short_bound().to_owned());
    }
    parts.extend(row.rows.map(format_rows));
    let size = match (row.data, row.index) {
        (None, None) => None,
        (data, index) => Some(data.unwrap_or(0) + index.unwrap_or(0)),
    };
    parts.extend(size.map(format_bytes));
    if row.detaching {
        parts.push(t!("sidebar.partition_detaching").into_owned());
    }
    parts.join(" \u{00B7} ")
}

/// The rows of the Partitions folder `folder`, the partitions among them that are partitioned again, and what the app keeps of each.
#[allow(clippy::type_complexity)]
fn folder_children(
    folder: &NavigatorNodeId,
    rows: &[PartitionRow],
) -> (Vec<navigator::LoadedChild>, Vec<(NavigatorNodeId, (String, String))>, Vec<(NavigatorNodeId, Arc<PartitionRow>)>) {
    let NavigatorNodeId::TableFolder { schema, .. } = folder else { return Default::default() };
    let (mut children, mut nested, mut kept) = (Vec::new(), Vec::new(), Vec::new());
    for row in rows {
        let name = item_name(schema, row);
        let info = TableItemInfo { detail: detail(row), definition: Some(row.bound.clone()).filter(|bound| !bound.is_empty()) };
        let Some(child) = navigator::table_item_child(folder, &name, &name, info) else { continue };
        if row.partitioned {
            nested.push((child.id.clone(), (if row.schema.is_empty() { schema.clone() } else { row.schema.clone() }, row.name.clone())));
        }
        kept.push((child.id.clone(), Arc::new(row.clone())));
        children.push(child);
    }
    (children, nested, kept)
}

/// The first cell of the first row.
fn first_cell(rows: &TextRows) -> String {
    rows.first().and_then(|row| row.first()).cloned().flatten().unwrap_or_default()
}

/// The partitions an answer carries, for `kind`: every row (MySQL's sub-partitions included) and the key of the table.
fn parse_answer(kind: ConnectionKind, key: &str, rows: &TextRows) -> (Vec<PartitionRow>, String) {
    match kind {
        ConnectionKind::Postgres => (catalog::parse_postgres(rows, catalog::key_method(key)), key.to_owned()),
        _ => (catalog::parse_mysql(rows), catalog::mysql_key(rows).unwrap_or_default()),
    }
}

/// The partitions of one table, read on `source`'s session: the key first (PostgreSQL), then the rows.
fn read_partitions(
    source: super::table_stats::StatsSource,
    key_sql: Option<String>,
    sql: String,
) -> Result<(String, TextRows), String> {
    let mut session = source.open().map_err(|error| error.to_string())?;
    let key = match key_sql {
        Some(key_sql) => first_cell(&session.rows(&key_sql).map_err(|error| error.to_string())?),
        None => String::new(),
    };
    let rows = session.rows(&sql).map_err(|error| error.to_string())?;
    Ok((key, rows))
}

impl AppRoot {
    /// The kind of `connection` when it has partitions to read.
    /// A fixture stands in for the server and has no partitions (a test that injects a catalog gets that catalog's).
    fn partitions_fixture(&self) -> bool {
        #[cfg(test)]
        if self.table_stats_injected.is_some() {
            return false;
        }
        self.scenario_ui.service.is_some()
    }

    fn partitions_kind(&self, connection: &str) -> Option<ConnectionKind> {
        self.saved_connections
            .iter()
            .find(|saved| saved.matches_id(connection))
            .filter(|saved| !saved.has_quirk(engine_connect::preset::Quirk::NoPartitions))
            .map(|saved| saved.kind)
            .filter(|kind| catalog::supported(*kind))
    }

    /// The database a session reads on: PostgreSQL's catalog is the connected database's.
    fn partitions_database(kind: ConnectionKind, database: &str) -> Option<String> {
        (kind == ConnectionKind::Postgres).then(|| database.to_owned())
    }

    /// The namespace a table row belongs to, when its connection has partitions and the row is a table.
    fn partition_set_key(&self, id: &NavigatorNodeId) -> Option<StatsKey> {
        let NavigatorNodeId::Object { connection, database, schema, .. } = id else { return None };
        self.partitions_kind(connection)?;
        (self.navigator.object_kind(id).is_none_or(|kind| kind == navigator::KindOfObject::Table))
            .then(|| StatsKey { connection: connection.clone(), database: database.clone(), schema: schema.clone() })
    }

    /// Changes whenever the Tables folder of the namespace loads again.
    fn partition_stamp(&self, key: &StatsKey) -> u64 {
        self.navigator.node_load_generation(&navigator::object_group_id(&key.connection, &key.database, &key.schema, ObjectGroup::Tables)).unwrap_or(0)
    }

    /// The open table `id` belongs to a namespace whose partitioned tables are not read (or being read) for the folders as they are now.
    pub(super) fn partition_set_missing(&self, id: &NavigatorNodeId) -> bool {
        self.partition_set_key(id).is_some_and(|key| self.partitions.sets.get(&key).is_none_or(|entry| entry.stamp != self.partition_stamp(&key)))
    }

    /// Reads which tables of the namespace of the open table `id` are partitioned, unless that is read (or being read) for the
    /// folders as they are now. One statement per namespace. Never connects.
    pub(super) fn ensure_partition_set(&mut self, id: &NavigatorNodeId, cx: &mut Context<Self>) {
        let Some(key) = self.partition_set_key(id) else { return };
        let stamp = self.partition_stamp(&key);
        if self.partitions.sets.get(&key).is_some_and(|entry| entry.stamp == stamp) {
            return;
        }
        let Some(kind) = self.partitions_kind(&key.connection) else { return };
        let Some(sql) = catalog::partitioned_tables_sql(kind, &key.database, &key.schema) else { return };
        // A fixture stands in for the server, and has no partitions.
        if self.partitions_fixture() {
            self.partitions.sets.insert(key, SetEntry { stamp, state: SetState::Ready });
            return;
        }
        let source = match self.table_stats_source(&key.connection, Self::partitions_database(kind, &key.database)) {
            Ok(source) => source,
            Err(_) => {
                self.partitions.sets.insert(key, SetEntry { stamp, state: SetState::Failed });
                return;
            }
        };
        self.partitions.sets.insert(key.clone(), SetEntry { stamp, state: SetState::Loading });
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || -> Result<HashSet<String>, String> {
                let mut session = source.open().map_err(|error| error.to_string())?;
                let rows = session.rows(&sql).map_err(|error| error.to_string())?;
                Ok(catalog::parse_names(&rows).into_iter().collect())
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(entry) = this.partitions.sets.get_mut(&key).filter(|entry| entry.stamp == stamp && matches!(entry.state, SetState::Loading)) else { return };
                match result {
                    Ok(names) => {
                        entry.state = SetState::Ready;
                        this.navigator.set_partitioned_tables(&key.connection, &key.database, &key.schema, &names);
                        this.navigator_ui.generation = this.navigator.generation();
                    }
                    Err(_) => entry.state = SetState::Failed,
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Loads the Partitions folder `request` asks for. `false`: `request` is not one.
    pub(super) fn dispatch_partitions_load(&mut self, request: &LoadRequest, generation: u64, cx: &mut Context<Self>) -> bool {
        let LoadRequest::TableFolder { connection, database, schema, object, folder: TableFolder::Partitions } = request else { return false };
        let Some(kind) = self.partitions_kind(connection) else {
            self.apply_navigator_load(request, generation, Ok(Vec::new()), cx);
            return true;
        };
        let Some(sql) = catalog::partitions_sql(kind, database, schema, object) else {
            self.apply_navigator_load(request, generation, Ok(Vec::new()), cx);
            return true;
        };
        if self.partitions_fixture() {
            self.apply_navigator_load(request, generation, Ok(Vec::new()), cx);
            return true;
        }
        let source = match self.table_stats_source(connection, Self::partitions_database(kind, database)) {
            Ok(source) => source,
            Err(error) => {
                self.apply_navigator_load(request, generation, Err(error), cx);
                return true;
            }
        };
        let key_sql = catalog::partition_key_sql(kind, schema, object);
        let work = cx.background_executor().spawn(async move { smol::unblock(move || read_partitions(source, key_sql, sql)).await });
        let request = request.clone();
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let folder = request.parent_id();
                let children = result.map(|(key, rows)| {
                    let (parsed, key) = parse_answer(kind, &key, &rows);
                    let (children, nested, kept) = folder_children(&folder, &catalog::folder_rows(&parsed));
                    this.partitions.folders.insert(folder.clone(), key);
                    this.partitions.items.retain(|id, _| !is_item_of(id, &folder));
                    this.partitions.items.extend(kept);
                    this.navigator.set_nested_partitions(nested);
                    children
                });
                this.apply_navigator_load(&request, generation, children, cx);
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// How the table of the Partitions folder `folder` is partitioned (`RANGE (created_at)`), once its folder is loaded.
    pub(super) fn partition_key_text(&self, folder: &NavigatorNodeId) -> Option<&str> {
        self.partitions.folders.get(folder).map(String::as_str).filter(|key| !key.is_empty())
    }

    /// What the app read of the partition row `id`.
    pub(super) fn partition_row(&self, id: &NavigatorNodeId) -> Option<Arc<PartitionRow>> {
        self.partitions.items.get(id).cloned()
    }

    /// The partition entries of the object menu on the Partitions folder or partition row `id`, by what its dialect can do:
    /// PostgreSQL's partitions are tables (detach, attach, create, drop); MySQL's and MariaDB's are names inside the table (truncate,
    /// drop and add where the table is RANGE or LIST; MariaDB 10.7 and later can also turn one into a table).
    pub(super) fn partition_menu_items(&self, id: &NavigatorNodeId) -> Vec<super::object_actions::ObjectMenuItem> {
        use super::object_actions::ObjectMenuItem as Item;
        let (NavigatorNodeId::TableItem { connection, .. } | NavigatorNodeId::TableFolder { connection, .. }) = id else { return Vec::new() };
        let Some(kind) = self.partitions_kind(connection) else { return Vec::new() };
        let on_row = matches!(id, NavigatorNodeId::TableItem { .. });
        let row = self.partition_row(id);
        if on_row && row.is_none() {
            return Vec::new();
        }
        if kind == ConnectionKind::Postgres {
            return if on_row { vec![Item::DetachPartition, Item::AttachPartition, Item::CreatePartition, Item::DropPartition] } else { vec![Item::AttachPartition, Item::CreatePartition] };
        }
        // RANGE and LIST tables take partitions added and dropped by name; HASH and KEY ones are changed by count.
        let method = match &row {
            Some(row) => row.method.clone(),
            None => self.partition_key_text(id).map(|key| catalog::key_method(key).to_owned()).unwrap_or_default(),
        };
        let by_name = matches!(method.as_str(), "RANGE" | "LIST" | "RANGE COLUMNS" | "LIST COLUMNS");
        let mut items = Vec::new();
        if on_row {
            items.push(Item::TruncatePartition);
            if by_name {
                items.push(Item::DropPartition);
            }
        }
        if by_name {
            items.push(Item::AddPartition);
        }
        if on_row && kind == ConnectionKind::Mariadb && self.driver_runtime.server_versions.get(connection).is_some_and(|version| *version >= 100_700) {
            items.push(Item::ConvertPartition);
        }
        items
    }

    /// The Partitions folders of `connection` / `database` that are loaded.
    pub(super) fn loaded_partition_folders(&self, connection: &str, database: &str) -> Vec<NavigatorNodeId> {
        self.partitions
            .folders
            .keys()
            .filter(|id| matches!(id, NavigatorNodeId::TableFolder { connection: c, database: d, .. } if c == connection && d == database))
            .cloned()
            .collect()
    }

    /// The partitions of the table `key` for its Properties, read beside the driver's description on a session of its own. The task
    /// answers `None` when the table has none (or the connection has no partitions, or they could not be read): the sub-tab is then
    /// not shown. `None` here: nothing to read.
    pub(super) fn spawn_partitions_read(&self, key: &PropertiesKey, cx: &mut Context<Self>) -> Option<gpui::Task<Option<Vec<PartitionRow>>>> {
        let kind = self.partitions_kind(&key.connection)?;
        let sql = catalog::partitions_sql(kind, &key.database, &key.schema, &key.object)?;
        if self.partitions_fixture() {
            return None;
        }
        let source = self.table_stats_source(&key.connection, Self::partitions_database(kind, &key.database)).ok()?;
        let key_sql = catalog::partition_key_sql(kind, &key.schema, &key.object);
        Some(cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let (key, rows) = read_partitions(source, key_sql, sql).ok()?;
                let (parsed, _) = parse_answer(kind, &key, &rows);
                Some(parsed).filter(|parsed| !parsed.is_empty())
            })
            .await
        }))
    }

    /// An applied partition change: the folder of the table lists its partitions again, the table's Properties read them again, and
    /// where partitions are tables (PostgreSQL) the Tables folder, which lists or leaves out the one that moved.
    pub(super) fn refresh_after_partition_change(&mut self, origin: &super::structure_edit::apply::TableOrigin, change: &crate::sql_ddl::PartitionChange, cx: &mut Context<Self>) {
        use crate::sql_ddl::PartitionChange;
        let parent = NavigatorNodeId::Object {
            connection: origin.connection.clone(),
            database: origin.database.clone(),
            schema: origin.schema.clone(),
            object: origin.object.clone(),
        };
        if let Some(folder) = parent.table_folder(TableFolder::Partitions) {
            self.reload_navigator_node(&folder, cx);
        }
        self.invalidate_table_properties(&parent);
        if matches!(change, PartitionChange::Detach { .. } | PartitionChange::Attach { .. } | PartitionChange::Create { .. } | PartitionChange::Convert { .. }) {
            let tables = navigator::object_group_id(&origin.connection, &origin.database, &origin.schema, ObjectGroup::Tables);
            self.reload_navigator_node(&tables, cx);
        }
        // The rows of a table that was detached or attached moved: its tabs read again.
        if let PartitionChange::Detach { child, .. } | PartitionChange::Attach { child, .. } | PartitionChange::Create { child, .. } = change {
            let moved = super::structure_edit::apply::TableOrigin { object: child.name.clone(), schema: child.schema.clone().unwrap_or_else(|| origin.schema.clone()), ..origin.clone() };
            self.refresh_table_tabs_after_apply(&moved, cx);
        }
    }

    /// Opens the partition row `id`: PostgreSQL's as the table it is, MySQL's and MariaDB's as a `SELECT` of the table limited to the
    /// partition, in a new SQL tab that runs.
    pub(super) fn open_partition(&mut self, id: &NavigatorNodeId, cx: &mut Context<Self>) {
        let NavigatorNodeId::TableItem { connection, database, schema, object, .. } = id else { return };
        let Some(row) = self.partition_row(id) else { return };
        let Some(kind) = self.partitions_kind(connection) else { return };
        if kind == ConnectionKind::Postgres {
            let child_schema = if row.schema.is_empty() { schema.as_str() } else { row.schema.as_str() };
            return self.open_sql_table_data_tab(&row.name, connection, database, child_schema, &row.name, cx);
        }
        let Some(dialect) = crate::sql_ddl::dialect_for(kind) else { return };
        let place = Some(schema.as_str()).filter(|schema| !schema.is_empty()).unwrap_or(database.as_str());
        let sql = format!("SELECT * FROM {}.{} PARTITION ({})", dialect.quote(place), dialect.quote(object), dialect.quote(&row.name));
        let table = NavigatorNodeId::Object { connection: connection.clone(), database: database.clone(), schema: schema.clone(), object: object.clone() };
        if !self.open_new_query_for_node(&table, cx) {
            return;
        }
        let Some(tab_id) = self.workspace.active_tab_mut().map(|tab| {
            tab.sql = sql.clone();
            tab.id
        }) else {
            return;
        };
        self.run_typed_sql(tab_id, sql, true, cx);
    }
}

/// Whether the TableItem `id` is a row of the Partitions folder `folder`.
fn is_item_of(id: &NavigatorNodeId, folder: &NavigatorNodeId) -> bool {
    match (id, folder) {
        (
            NavigatorNodeId::TableItem { connection, database, schema, object, .. },
            NavigatorNodeId::TableFolder { connection: c, database: d, schema: s, object: o, .. },
        ) => connection == c && database == d && schema == s && object == o,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, bound: &str) -> PartitionRow {
        PartitionRow { name: name.into(), bound: bound.into(), method: "RANGE".into(), ..Default::default() }
    }

    fn folder(object: &str) -> NavigatorNodeId {
        NavigatorNodeId::TableFolder { connection: "c".into(), database: "d".into(), schema: "public".into(), object: object.into(), folder: TableFolder::Partitions }
    }

    #[test]
    fn a_partition_row_says_its_bound_rows_and_size_and_a_pending_detach() {
        let full = PartitionRow { rows: Some(1_200_000), data: Some(47_185_920), ..row("p", "FOR VALUES FROM (1) TO (2)") };
        assert_eq!(detail(&full), "FROM (1) TO (2) \u{00B7} 1.2M rows \u{00B7} 45 MB");
        // The default partition says so; an unknown estimate says nothing; MySQL's size is data plus index.
        assert_eq!(detail(&row("d", "DEFAULT")), "default");
        let mysql = PartitionRow { rows: Some(3), data: Some(16_384), index: Some(16_384), ..row("p", "LESS THAN (2025)") };
        assert_eq!(detail(&mysql), "LESS THAN (2025) \u{00B7} 3 rows \u{00B7} 32 KB");
        assert_eq!(detail(&PartitionRow { detaching: true, ..row("p", "") }), "detaching");
        assert_eq!(detail(&row("hash", "")), "");
    }

    #[test]
    fn the_rows_of_a_folder_are_items_named_after_their_table_and_the_partitioned_ones_are_nested() {
        let rows = [
            PartitionRow { schema: "public".into(), partitioned: true, ..row("events_old", "FOR VALUES FROM (0) TO (10)") },
            PartitionRow { schema: "archive".into(), ..row("events_2020", "DEFAULT") },
        ];
        let (children, nested, kept) = folder_children(&folder("events"), &rows);
        let labels: Vec<_> = children.iter().map(|child| child.label.as_str()).collect();
        assert_eq!(labels, ["events_old", "archive.events_2020"], "a partition in another schema is told apart");
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].1, ("public".to_owned(), "events_old".to_owned()));
        assert_eq!(kept.len(), 2);
        assert_eq!(children[0].item.as_ref().and_then(|item| item.definition.as_deref()), Some("FOR VALUES FROM (0) TO (10)"));
        assert!(is_item_of(&children[0].id, &folder("events")) && !is_item_of(&children[0].id, &folder("other")));
    }
}
