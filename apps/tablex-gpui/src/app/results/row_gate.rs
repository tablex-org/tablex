//! What the row actions (cell menu, the controls under the grid, the Delete key) offer: what a connection kind can ever
//! change, narrowed by the result on screen; and what several selected rows are acted on.

use super::super::*;
use crate::connections::ConnectionKind;
use crate::grid::{CellPosition, CellRange};
use std::borrow::Cow;
use std::ops::RangeInclusive;

/// The longest column name a menu label or a dialog title carries.
const TARGET_COLUMN_CHARS: usize = 28;

/// What the app offers on the table results of one connection kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct KindRows {
    /// Set NULL, Bulk Edit, Generate Value, Clone and Delete, and the row controls under the grid.
    pub change: bool,
    /// Sort Database Ascending / Descending.
    pub database_sort: bool,
}

/// Every kind is named, with no `_` arm: a new one stops the build until someone decides what its rows offer.
pub(in crate::app) const fn kind_rows(kind: ConnectionKind) -> KindRows {
    const fn rows(change: bool, database_sort: bool) -> KindRows {
        KindRows { change, database_sort }
    }
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Sqlite
        | ConnectionKind::Mongodb
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Clickhouse
        | ConnectionKind::Duckdb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird
        | ConnectionKind::Trino
        | ConnectionKind::Elasticsearch
        | ConnectionKind::Dynamodb
        | ConnectionKind::Spanner
        | ConnectionKind::Bigquery => rows(true, true),
        // CQL orders a read by its clustering columns only (an `ORDER BY` of any other is an error).
        ConnectionKind::Cassandra => rows(true, false),
        // A message is appended and read, never changed in place.
        ConnectionKind::Kafka => rows(false, true),
        // No table rows: Redis keys have element controls of their own, NATS has streams.
        ConnectionKind::Redis | ConnectionKind::Nats => rows(false, false),
    }
}

/// Whether rows of the kind are written with SQL (or PartiQL, CQL) `INSERT` and `UPDATE` statements: else Copy and Export do not
/// offer them.
pub(in crate::app) const fn kind_inserts_with_sql(kind: ConnectionKind) -> bool {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Sqlite
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Clickhouse
        | ConnectionKind::Duckdb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird
        | ConnectionKind::Trino
        | ConnectionKind::Cassandra
        | ConnectionKind::Dynamodb
        | ConnectionKind::Spanner
        | ConnectionKind::Bigquery => true,
        // Their SQL only reads; MongoDB has `insertMany` (`mongo/insert_many.rs`).
        ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Mongodb | ConnectionKind::Redis | ConnectionKind::Nats => false,
    }
}

/// What a column is when the driver does not say whether the server fills it (`is_generated` / `auto_increment`
/// absent from its metadata).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Unsaid {
    /// Not filled: the kind has no such column, or its driver marks every one it has.
    No,
    /// The driver answers yes or no for each column: silence is an older driver's, and updating it helps.
    OldDriver,
    /// The kind can have such columns and no driver names them.
    Unknown,
}

/// `(generated, auto-increment)`. Every kind is named: a row is only copied on a kind that is known to say, or to have
/// nothing to say, which columns to leave to the server.
pub(in crate::app) const fn unsaid_columns(kind: ConnectionKind) -> (Unsaid, Unsaid) {
    match kind {
        ConnectionKind::Postgres
        | ConnectionKind::Sqlite
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird
        | ConnectionKind::Dynamodb
        | ConnectionKind::Spanner
        | ConnectionKind::Bigquery => (Unsaid::OldDriver, Unsaid::OldDriver),
        // ClickHouse (`MATERIALIZED`, `ALIAS`, `EPHEMERAL`), DuckDB and Elasticsearch (multi-fields) mark each generated
        // column and have no auto-increment; CQL has neither.
        ConnectionKind::Clickhouse | ConnectionKind::Duckdb | ConnectionKind::Elasticsearch | ConnectionKind::Cassandra => {
            (Unsaid::No, Unsaid::No)
        }
        // A connector's table can have both, and Trino names neither.
        ConnectionKind::Trino => (Unsaid::Unknown, Unsaid::Unknown),
        // No table columns a row is copied from.
        ConnectionKind::Mongodb | ConnectionKind::Redis | ConnectionKind::Kafka | ConnectionKind::Nats => (Unsaid::No, Unsaid::No),
    }
}

/// What a row menu was built on: everything that says which row and column a display position is, and what was selected.
/// Its items, and the dialogs they open, act on exactly this or refuse, whatever changed it.
pub(in crate::app) struct MenuTarget {
    /// The loaded rows and their order. It does not see rows staged among them, which `staged` does.
    page: crate::grid::PageKey<crate::grid_source::GridContentSource>,
    /// The column shown at each display position.
    columns: Vec<usize>,
    /// The rows staged for insert, which move the loaded rows under them, and the deletions.
    staged: Vec<crate::workspace::PendingSqlRow>,
    /// Counts the changes of the MongoDB staged list (undo, redo, a Commit).
    documents: u64,
    cell: Option<CellPosition>,
    /// What Set NULL, Bulk Edit and Generate Value act on.
    blocks: Vec<CellRange>,
    /// What Delete takes.
    rows: Vec<usize>,
}

/// The cell menu of a right-clicked cell, as the builder draws it. Made from metadata and the selection alone: no
/// cell of the selected rows is read.
pub(in crate::app) struct CellMenu {
    pub target: std::rc::Rc<MenuTarget>,
    /// Several rows are selected, the clicked one among them.
    pub several: bool,
    /// The clicked row is staged for insert.
    pub staged_row: bool,
    /// `None`: the result can never be edited.
    pub edit: Option<EditItems>,
    pub clone: Option<CloneItem>,
    /// The rows Delete takes and whether it can run now; `None`: not offered.
    pub delete: Option<(usize, bool)>,
}

pub(in crate::app) struct EditItems {
    /// Set NULL can act now.
    pub set_null: bool,
    /// Bulk Edit and Generate Value can.
    pub values: bool,
    /// Whole rows: what all three act on ("createdAt, 13 rows").
    pub target: Option<String>,
}

pub(in crate::app) struct CloneItem {
    /// How many rows are copied.
    pub rows: usize,
    /// Why it cannot run, and whether updating the driver is the way out.
    pub blocked: Option<(Cow<'static, str>, bool)>,
}

/// `action`, naming what it acts on when that is more than what the words say.
pub(in crate::app) fn named_on(action: Cow<'_, str>, target: Option<&str>) -> gpui::SharedString {
    match target {
        Some(target) => t!("grid.action_on", action = action, target = target).into_owned().into(),
        None => action.into_owned().into(),
    }
}

fn clip_column(name: &str) -> Cow<'_, str> {
    if name.chars().count() <= TARGET_COLUMN_CHARS {
        return name.into();
    }
    name.chars().take(TARGET_COLUMN_CHARS - 1).chain(['\u{2026}']).collect::<String>().into()
}

impl AppRoot {
    /// The tab's database sorts a read by any column (the result may still not be one it can sort).
    pub(in crate::app) fn database_sort_offered(&self, tab_id: u64) -> bool {
        self.tab_connection_kind(tab_id).is_none_or(|kind| kind_rows(kind).database_sort)
    }

    /// SQL INSERT is a format of the tab's connection (it may still need a connected table).
    pub(in crate::app) fn sql_insert_offered(&self, tab_id: u64) -> bool {
        self.sql_copy_offered(tab_id) && self.tab_connection_kind(tab_id).is_none_or(kind_inserts_with_sql)
    }

    /// The kind's answer, and a MongoDB view's: it is only read. A tab of no saved connection (a scenario's) is not held back.
    pub(in crate::app) fn kind_changes_rows(&self, tab_id: u64) -> bool {
        self.tab_connection_kind(tab_id).is_none_or(|kind| kind_rows(kind).change)
            && self.mongo_collection_kind(tab_id) != crate::mongo_result::MongoCollectionKind::View
    }

    /// Why the table's columns do not tell which of them a copy leaves to the server, if they do not.
    pub(in crate::app) fn untold_columns(&self, tab_id: u64) -> Option<super::mutations::CloneBlocker> {
        use super::mutations::CloneBlocker;
        let columns = &self.workspace.runtime(tab_id)?.structure_columns;
        // A tab of no saved connection (a scenario's) is read as a driver that answers.
        let (generated, auto_increment) = self
            .tab_connection_kind(tab_id)
            .map_or((Unsaid::OldDriver, Unsaid::OldDriver), unsaid_columns);
        let unsaid = [
            (generated, columns.iter().any(|column| column.is_generated.is_none())),
            (auto_increment, columns.iter().any(|column| column.auto_increment.is_none())),
        ];
        let silent = |answer: Unsaid| unsaid.iter().any(|(kind, silent)| *silent && *kind == answer);
        if silent(Unsaid::Unknown) {
            Some(CloneBlocker::NotTold)
        } else {
            silent(Unsaid::OldDriver).then_some(CloneBlocker::NoMetadata)
        }
    }

    /// Rows of a table on an open connection that can be changed: SQL Clone and Delete act on these.
    pub(in crate::app) fn sql_rows_changeable(&self, tab_id: u64) -> bool {
        self.sql_table_connected(tab_id) && self.kind_changes_rows(tab_id)
    }

    /// The rows of the selected cells when there are several and `cell` is one of them.
    pub(in crate::app) fn several_selected_rows(&self, tab_id: u64, cell: CellPosition) -> Option<RangeInclusive<usize>> {
        self.selected_rows_include(tab_id, cell).then(|| self.selected_row_range(tab_id))?
    }

    /// The rows of the selected cells when there are several: a block of cells or whole rows, never picked columns.
    fn selected_row_range(&self, tab_id: u64) -> Option<RangeInclusive<usize>> {
        if self.view(tab_id).grid_ui.selection.borrow().columns.is_some() {
            return None;
        }
        let range = self.view(tab_id).grid_ui.selection.borrow().range?.normalized();
        let end = range.end.row.min(self.grid(tab_id).row_count().checked_sub(1)?);
        (range.start.row < end).then_some(range.start.row..=end)
    }

    /// Whole rows are selected (every column shown, no picked columns) and the menu's cell is in them: the block of its
    /// column alone, which Set NULL, Bulk Edit and Generate Value act on then.
    pub(in crate::app) fn whole_rows_target(&self, tab_id: u64) -> Option<CellRange> {
        let cell = self.view(tab_id).grid_ui.context_cell?;
        if !self.selected_rows_include(tab_id, cell) {
            return None;
        }
        let range = self.view(tab_id).grid_ui.selection.borrow().range?.normalized();
        (range.start.column == 0 && range.end.column + 1 == self.display_column_count(tab_id)).then_some(CellRange {
            start: CellPosition { row: range.start.row, column: cell.column },
            end: CellPosition { row: range.end.row, column: cell.column },
        })
    }

    /// The blocks an edit of the selection acts on.
    pub(in crate::app) fn edit_blocks(&self, tab_id: u64) -> Vec<CellRange> {
        match self.whole_rows_target(tab_id) {
            Some(target) => vec![target],
            None => self.selection_blocks(tab_id),
        }
    }

    /// The name of the whole-rows target, for a label.
    pub(in crate::app) fn edit_target_label(&self, tab_id: u64) -> Option<String> {
        let target = self.whole_rows_target(tab_id)?;
        let source = self.source_column_for_display(tab_id, target.start.column)?;
        let column = clip_column(self.grid(tab_id).column_name(source)?);
        Some(
            match target.end.row - target.start.row + 1 {
                1 => t!("grid.target_one_row", column = column),
                count => t!("grid.target_rows", column = column, count = count),
            }
            .into_owned(),
        )
    }

    /// The footer's "Duplicate Selected": the cell menu's Clone over the selected rows, with its gates.
    pub(in crate::app) fn footer_clone(&self, tab_id: u64) -> CloneItem {
        self.clone_item(tab_id, self.selected_row_range(tab_id))
    }

    pub(in crate::app) fn footer_duplicate(&mut self, tab_id: u64, target: &MenuTarget, window: &mut Window, cx: &mut Context<Self>) {
        if !self.menu_still_holds(tab_id, target, cx) {
            return;
        }
        match self.selected_row_range(tab_id) {
            Some(rows) => self.clone_selected_rows(tab_id, rows, window, cx),
            None => self.open_mongo_duplicate_row_editor(tab_id, window, cx),
        }
    }

    pub(in crate::app) fn menu_target(&self, tab_id: u64) -> MenuTarget {
        let runtime = self.workspace.runtime(tab_id);
        MenuTarget {
            page: self.grid(tab_id).page_key(),
            columns: self.view(tab_id).grid_ui.visible_columns.clone(),
            staged: runtime.map_or_else(Vec::new, |runtime| runtime.pending_sql_rows.clone()),
            documents: runtime.map_or(0, |runtime| runtime.mongo.mutations.revision()),
            cell: self.view(tab_id).grid_ui.context_cell,
            blocks: self.edit_blocks(tab_id),
            rows: self.rows_to_delete(tab_id),
        }
    }

    pub(in crate::app) fn target_holds(&self, tab_id: u64, target: &MenuTarget) -> bool {
        let now = self.menu_target(tab_id);
        target.page.is(self.grid(tab_id))
            && target.columns == now.columns
            && target.staged == now.staged
            && target.documents == now.documents
            && target.cell == now.cell
            && target.blocks == now.blocks
            && target.rows == now.rows
    }

    /// Whether a menu item may still act; says why in the status row when it may not.
    pub(in crate::app) fn menu_still_holds(&mut self, tab_id: u64, target: &MenuTarget, cx: &mut Context<Self>) -> bool {
        let holds = self.target_holds(tab_id, target);
        if !holds {
            self.view_mut(tab_id).detail_ui.error = Some(t!("grid.edit_target_changed").into_owned());
            self.notify_tab(tab_id, cx);
        }
        holds
    }

    /// Clone on the menu's target: the selected rows when it was opened on several of them, else its row.
    pub(in crate::app) fn menu_clone(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.view(tab_id).grid_ui.context_cell else {
            return;
        };
        if let Some(rows) = self.several_selected_rows(tab_id, cell) {
            self.clone_selected_rows(tab_id, rows, window, cx);
        } else if self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_find()) {
            self.select_grid_cell(tab_id, cell);
            self.open_mongo_duplicate_row_editor(tab_id, window, cx);
        } else if self.sql_rows_changeable(tab_id) {
            self.clone_context_sql_row(tab_id, cell.row, window, cx);
        }
    }

    /// Delete on the menu's target: the selected rows when it was opened on one of them, else the row it was opened on.
    /// "Discard New Row" takes back that row only.
    pub(in crate::app) fn menu_delete(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.view(tab_id).grid_ui.context_cell else {
            return;
        };
        if self.grid(tab_id).is_staged_row(cell.row) || !self.selected_rows_include(tab_id, cell) {
            self.select_grid_cell(tab_id, cell);
        }
        self.confirm_delete_selected_row(tab_id, window, cx);
    }

    pub(in crate::app) fn cell_menu(&self, tab_id: u64) -> Option<CellMenu> {
        let cell = self.view(tab_id).grid_ui.context_cell?;
        let several = self.several_selected_rows(tab_id, cell);
        let mongo = self.workspace.tab(tab_id)?.query_mode.is_mongo_find();
        let changeable = if mongo { self.kind_changes_rows(tab_id) } else { self.sql_rows_changeable(tab_id) };
        Some(CellMenu {
            target: std::rc::Rc::new(self.menu_target(tab_id)),
            several: several.is_some(),
            staged_row: self.grid(tab_id).is_staged_row(cell.row),
            edit: self.edit_items(tab_id, cell),
            clone: changeable.then(|| self.clone_item(tab_id, several)),
            delete: changeable.then(|| {
                let rows = if self.selected_rows_include(tab_id, cell) {
                    self.rows_to_delete(tab_id).len()
                } else {
                    1
                };
                // Nothing is deleted while a Commit or an Apply is changing the rows.
                let applying = self.workspace.runtime(tab_id).is_some_and(|runtime| runtime.sql_apply_running);
                (rows, !applying && !self.mongo_commit_running(tab_id))
            }),
        })
    }

    /// Set NULL, Bulk Edit and Generate Value on the menu opened at `cell`.
    fn edit_items(&self, tab_id: u64, cell: CellPosition) -> Option<EditItems> {
        let tab = self.workspace.tab(tab_id)?;
        // Only a table or a collection has a key to write by; other results (queries, pipelines, commands) never do.
        if !(tab.query_mode.is_mongo_find() || tab.query_mode.is_sql_table()) || !self.kind_changes_rows(tab_id) {
            return None;
        }
        let runtime = self.workspace.runtime(tab_id)?;
        let blocks = self.edit_blocks(tab_id);
        let target = self.edit_target_label(tab_id);
        let selected = |row: &usize| blocks.iter().any(|block| (block.start.row..=block.end.row).contains(row));
        // One column: its metadata decides. Cells of several columns are checked by the action.
        let column = blocks
            .first()
            .map(|block| block.start.column)
            .filter(|column| blocks.iter().all(|block| block.start.column == *column && block.end.column == *column));
        let grid = self.grid(tab_id);
        if grid.is_staged_row(cell.row) {
            // An insert sends NULL for any column that takes it, keys too.
            let nullable = column.is_none_or(|column| {
                let Some(name) = self.source_column_for_display(tab_id, column).and_then(|source| grid.column_name(source)) else {
                    return false;
                };
                self.sql_insert_columns(tab_id)
                    .iter()
                    .any(|catalog| catalog.name == name && catalog.is_generated != Some(true) && catalog.nullable)
            });
            return Some(EditItems { set_null: nullable && !runtime.sql_apply_running, values: false, target });
        }
        // Read-only, no key, an Apply in flight, or a selected row that is new or staged for deletion.
        let open = self.column_edit_blocker(tab_id).is_none()
            && !runtime.sql_apply_running
            && !runtime.pending_deleted_rows.iter().any(selected)
            && !grid.staged_rows().iter().any(selected);
        let (value, null) = column.map_or((true, true), |column| self.column_takes(tab_id, column));
        Some(EditItems { set_null: open && null, values: open && value, target })
    }

    /// Whether the column at display `column` takes a value, and whether it takes NULL.
    fn column_takes(&self, tab_id: u64, column: usize) -> (bool, bool) {
        let Some(source) = self.source_column_for_display(tab_id, column) else {
            return (false, false);
        };
        let Some(name) = self.grid(tab_id).column_name(source) else {
            return (false, false);
        };
        let mongo = self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_find());
        let catalog = self
            .workspace
            .runtime(tab_id)
            .and_then(|runtime| runtime.structure_columns.iter().find(|catalog| catalog.name == name));
        let value = name != "_id"
            && !catalog.is_some_and(|catalog| catalog.primary_key)
            && (mongo || self.sql_column_read_only_reason(tab_id, source).is_none());
        (value, value && (mongo || catalog.is_none_or(|catalog| catalog.nullable)))
    }

    fn clone_item(&self, tab_id: u64, several: Option<RangeInclusive<usize>>) -> CloneItem {
        let rows = several.as_ref().map_or(1, |rows| rows.end() - rows.start() + 1);
        let mongo = self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_find());
        let blocked = if self.mongo_commit_running(tab_id) {
            Some((t!("grid.wait_for_commit"), false))
        } else if mongo {
            // The documents of a selection are read up to this many.
            let most = crate::mongo_result::RowFieldsCache::CAPACITY;
            if several.is_some() && self.workspace.runtime(tab_id).is_some_and(|runtime| runtime.mongo.page_is_partial) {
                Some((t!("grid.clone_partial_documents"), false))
            } else {
                (rows > most).then(|| (t!("grid.clone_blocked_too_many", count = most), false))
            }
        } else if let Some(blocker) = self.sql_clone_blocker(tab_id) {
            Some((blocker.reason(), blocker == super::mutations::CloneBlocker::NoMetadata))
        } else {
            several.and_then(|several| {
                if self.grid(tab_id).staged_rows().iter().any(|row| several.contains(row)) {
                    return Some((t!("grid.clone_blocked_staged"), false));
                }
                let keys = self.clone_manual_keys(tab_id);
                (!keys.is_empty()).then(|| (t!("grid.clone_blocked_keys", columns = keys.join(", ")), false))
            })
        };
        CloneItem { rows, blocked }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_column_name_is_clipped() {
        assert_eq!(clip_column("createdAt"), "createdAt");
        let long = "\u{e9}".repeat(TARGET_COLUMN_CHARS + 5);
        let clipped = clip_column(&long);
        assert_eq!(clipped.chars().count(), TARGET_COLUMN_CHARS);
        assert!(clipped.ends_with('\u{2026}'));
    }

    /// What a silent column means on every kind. A new kind has to be added here and in [`unsaid_columns`].
    #[test]
    fn every_kind_states_what_a_silent_column_is() {
        use ConnectionKind::*;
        use Unsaid::{No, OldDriver, Unknown};
        let expected = [
            (Postgres, OldDriver), (Sqlite, OldDriver), (Mongodb, No), (Mysql, OldDriver), (Mariadb, OldDriver), (Redis, No),
            (Clickhouse, No), (Duckdb, No), (Mssql, OldDriver), (Oracle, OldDriver), (Db2, OldDriver), (Firebird, OldDriver),
            (Trino, Unknown), (Cassandra, No), (Elasticsearch, No), (Kafka, No), (Nats, No), (Dynamodb, OldDriver), (Spanner, OldDriver), (Bigquery, OldDriver),
        ];
        assert_eq!(expected.map(|(kind, _)| kind), ConnectionKind::ALL);
        for (kind, unsaid) in expected {
            assert_eq!(unsaid_columns(kind), (unsaid, unsaid), "{kind:?}");
        }
    }

    /// Which items every kind's table results get. A new kind has to be added here and in [`kind_rows`].
    #[test]
    fn every_kind_states_what_its_rows_offer() {
        use ConnectionKind::*;
        // (kind, edit, clone and delete; database sort)
        let expected = [
            (Postgres, true, true),
            (Sqlite, true, true),
            (Mongodb, true, true),
            (Mysql, true, true),
            (Mariadb, true, true),
            (Redis, false, false),
            (Clickhouse, true, true),
            (Duckdb, true, true),
            (Mssql, true, true),
            (Oracle, true, true),
            (Db2, true, true),
            (Firebird, true, true),
            (Trino, true, true),
            (Cassandra, true, false),
            (Elasticsearch, true, true),
            (Kafka, false, true),
            (Nats, false, false),
            (Dynamodb, true, true),
            (Spanner, true, true),
            (Bigquery, true, true),
        ];
        assert_eq!(expected.map(|(kind, ..)| kind), ConnectionKind::ALL);
        for (kind, change, database_sort) in expected {
            assert_eq!(kind_rows(kind), KindRows { change, database_sort }, "{kind:?}");
            // A kind whose tree opens table tabs, but for Kafka, changes rows.
            let tables = kind == Mongodb || crate::navigator::sql_driver::is_sql_kind(kind);
            assert_eq!(change, tables && kind != Kafka, "{kind:?}");
        }
    }
}
