//! Duplicate Table (no GPUI, no I/O): a table read from the catalog in, the typed changes that make a copy of it out.
//!
//! The structure is written by the typed model Schema Compare uses for a table the target lacks ([`super::compare::copy_table_changes`]:
//! the table with its columns and primary key, its plain indexes, its foreign keys), so every dialect writes it the way it already
//! writes any new table. What differs from a compare is only the names: an index (PostgreSQL, SQLite, DuckDB) or a foreign key (MySQL,
//! MariaDB, SQL Server) whose name is unique for the whole schema takes the new table's name, so the copy never clashes with the
//! original. The rows, when asked for, are one [`Change::CopyRows`] (`INSERT ... SELECT`, in the transaction of the change-set).

use std::collections::HashSet;

use engine_driver_api::sql::TableProperties;

use super::compare::copy_table_changes;
use super::{column_list, literal, table_sql, Change, DdlDialect, DdlError, Flavor, TableId};

/// What duplicating a table asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duplicate {
    /// The table, its indexes and foreign keys, and (asked for) the rows.
    pub changes: Vec<Change>,
    /// What could not be written, one line each (a generated column, an index that is not a plain one, ...): the copy lacks it.
    pub notes: Vec<String>,
}

/// The changes that copy `from` (described by `properties`, read from `namespace`) as `to`.
pub fn duplicate_table(dialect: &dyn DdlDialect, properties: &TableProperties, namespace: Option<&str>, from: &TableId, to: &TableId, copy_rows: bool) -> Duplicate {
    let (mut changes, mut notes) = copy_table_changes(dialect, properties, namespace, to);
    let flavor = dialect.flavor();
    // What the dialect cannot create next to a table (ClickHouse has data-skipping indexes and no keys) is left out, and said.
    let caps = dialect.capabilities();
    // (SQLite cannot add a key to a table, but writes it inside the CREATE TABLE.)
    for (supported, indexes) in [(caps.indexes, true), (caps.foreign_keys || dialect.inline_foreign_keys(), false)] {
        let is_noun = |change: &Change| if indexes { matches!(change, Change::CreateIndex { .. }) } else { matches!(change, Change::AddForeignKey { .. }) };
        let left_out = changes.iter().filter(|change| is_noun(change)).count();
        if !supported && left_out > 0 {
            changes.retain(|change| !is_noun(change));
            let note = if indexes {
                t!("ddl.duplicate_note_indexes", count = left_out, label = dialect.label())
            } else {
                t!("ddl.duplicate_note_foreign_keys", count = left_out, label = dialect.label())
            };
            notes.push(note.into_owned());
        }
    }
    if flavor == Flavor::ClickHouse {
        notes.push(t!("ddl.duplicate_note_clickhouse").into_owned());
    }
    // A catalog's description of a BigQuery table does not carry these into the new table.
    if dialect.quoting().bigquery {
        notes.push(t!("ddl.duplicate_note_bigquery").into_owned());
    }
    // Index names are per schema in PostgreSQL, SQLite, DuckDB, Oracle and Db2 and per database in Firebird, as its constraint names are; the names of foreign keys per database in MySQL, MariaDB and SQL Server and per schema in Oracle.
    let rename_indexes = matches!(flavor, Flavor::Postgres | Flavor::Sqlite | Flavor::Oracle | Flavor::Db2 | Flavor::Firebird);
    let rename_foreign_keys = matches!(flavor, Flavor::MySql | Flavor::SqlServer | Flavor::Oracle | Flavor::Firebird);
    let mut taken: HashSet<String> = HashSet::new();
    for change in &mut changes {
        match change {
            Change::CreateIndex { index, .. } if rename_indexes => index.name = fresh(dialect, &mut taken, &index.name, &from.name, &to.name),
            Change::AddForeignKey { foreign_key, .. } => {
                if rename_foreign_keys {
                    foreign_key.name = fresh(dialect, &mut taken, &foreign_key.name, &from.name, &to.name);
                }
                // A key that points at the table itself points at the copy.
                if foreign_key.ref_table == *from {
                    foreign_key.ref_table = to.clone();
                }
            }
            _ => {}
        }
    }
    if copy_rows {
        let columns = changes.iter().find_map(|change| match change {
            Change::CreateTable { columns, .. } => Some(columns),
            _ => None,
        });
        if let Some(columns) = columns {
            let copy = Change::CopyRows {
                table: to.clone(),
                from: from.clone(),
                columns: columns.iter().map(|column| column.name.clone()).collect(),
                identity: columns.iter().filter(|column| column.auto_increment).map(|column| column.name.clone()).collect(),
            };
            changes.push(copy);
        }
    }
    Duplicate { changes, notes }
}

/// `old` (a name of the original) as the copy names it, not in `taken` and no longer than the dialect allows; it joins `taken`.
fn fresh(dialect: &dyn DdlDialect, taken: &mut HashSet<String>, old: &str, from: &str, to: &str) -> String {
    let base = if !from.is_empty() && old.contains(from) {
        old.replacen(from, to, 1)
    } else {
        match to.strip_prefix(from).filter(|suffix| !suffix.is_empty()) {
            Some(suffix) => format!("{old}{suffix}"),
            None => format!("{old}_{to}"),
        }
    };
    let mut name = fit(dialect, &base, "");
    let mut n = 2;
    while !taken.insert(name.clone()) {
        name = fit(dialect, &base, &format!("_{n}"));
        n += 1;
    }
    name
}

/// `name` followed by `tail`, with `name` cut short where the dialect's limit asks for it.
fn fit(dialect: &dyn DdlDialect, name: &str, tail: &str) -> String {
    let mut kept: String = name.to_owned();
    while dialect.max_identifier_length().is_some_and(|limit| dialect.identifier_length(&format!("{kept}{tail}")) > limit) && kept.pop().is_some() {}
    format!("{kept}{tail}")
}

/// The statements of a [`Change::CopyRows`]: the rows in one `INSERT ... SELECT` with every column named (so a column that is
/// generated, or a table whose columns are in another order, cannot shift the values). SQL Server writes its identity values when
/// told to; PostgreSQL moves the sequences of the serial and identity columns past the rows copied (the copy has sequences of its own).
pub(crate) fn copy_rows_statements(dialect: &dyn DdlDialect, change: &Change) -> Result<Vec<String>, DdlError> {
    let Change::CopyRows { table, from, columns, identity } = change else {
        return Err(DdlError::Invalid("Not a copy of rows.".into()));
    };
    let (target, source, list) = (table_sql(dialect, table)?, table_sql(dialect, from)?, column_list(dialect, "copy", columns)?);
    let mut statements = Vec::new();
    let identity_insert = dialect.flavor() == Flavor::SqlServer && !identity.is_empty();
    let insert = format!("INSERT INTO {target} ({list}) SELECT {list} FROM {source}");
    if identity_insert {
        // One batch, so the setting is switched off again when the INSERT fails: it belongs to the session, not to the transaction
        // that is rolled back, and only one table of a session can have it on.
        statements.push(format!(
            "BEGIN TRY SET IDENTITY_INSERT {target} ON; {insert}; SET IDENTITY_INSERT {target} OFF; END TRY BEGIN CATCH SET IDENTITY_INSERT {target} OFF; THROW; END CATCH"
        ));
    } else {
        statements.push(insert);
    }
    if dialect.has_column_sequences() {
        for column in identity {
            let quoted = dialect.quote(column);
            statements.push(format!(
                "SELECT setval(pg_get_serial_sequence({}, {}), COALESCE(MAX({quoted}), 1), MAX({quoted}) IS NOT NULL) FROM {target}",
                literal(dialect, &target),
                literal(dialect, column)
            ));
        }
    }
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use engine_driver_api::sql::{ConstraintKind, TableColumn, TableConstraint, TableForeignKey, TableIndex};

    use super::super::{dialect_for, plan};
    use super::*;
    use crate::connections::ConnectionKind;

    fn column(name: &str, data_type: &str, primary_key: bool, auto: bool) -> TableColumn {
        TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, auto_increment: Some(auto), ..TableColumn::default() }
    }

    fn orders() -> TableProperties {
        TableProperties {
            columns: vec![column("id", "integer", true, true), column("customer_id", "integer", false, false), column("note", "text", false, false)],
            keys: Some(vec![TableConstraint { name: "orders_pkey".into(), kind: ConstraintKind::PrimaryKey, columns: vec!["id".into()], definition: None }]),
            foreign_keys: Some(vec![
                TableForeignKey {
                    name: "orders_customer_fk".into(),
                    table: "orders".into(),
                    columns: vec!["customer_id".into()],
                    referenced_table: "customers".into(),
                    referenced_columns: vec!["id".into()],
                    on_update: None,
                    on_delete: Some("CASCADE".into()),
                    definition: None,
                },
                TableForeignKey {
                    name: "orders_parent_fk".into(),
                    table: "orders".into(),
                    columns: vec!["id".into()],
                    referenced_table: "orders".into(),
                    referenced_columns: vec!["id".into()],
                    on_update: None,
                    on_delete: None,
                    definition: None,
                },
            ]),
            indexes: Some(vec![
                TableIndex { name: "orders_pkey".into(), columns: vec!["id".into()], unique: true, primary: true, method: None, definition: None },
                TableIndex { name: "orders_by_note".into(), columns: vec!["note".into()], unique: false, primary: false, method: None, definition: None },
                TableIndex { name: "idx_customer".into(), columns: vec!["customer_id".into()], unique: true, primary: false, method: None, definition: None },
            ]),
            ..TableProperties::default()
        }
    }

    fn script(kind: ConnectionKind, schema: Option<&str>, copy_rows: bool) -> (String, Duplicate) {
        let dialect = dialect_for(kind).unwrap();
        let (from, to) = (TableId { schema: schema.map(str::to_owned), name: "orders".into() }, TableId { schema: schema.map(str::to_owned), name: "orders_copy".into() });
        let duplicate = duplicate_table(dialect, &orders(), schema, &from, &to, copy_rows);
        let planned = plan(dialect, &duplicate.changes);
        assert!(planned.executable(), "{:?}", planned.first_error());
        (planned.script(), duplicate)
    }

    fn script_steps(kind: ConnectionKind, schema: Option<&str>) -> usize {
        let dialect = dialect_for(kind).unwrap();
        let (from, to) = (TableId { schema: schema.map(str::to_owned), name: "orders".into() }, TableId { schema: schema.map(str::to_owned), name: "orders_copy".into() });
        let mut properties = orders();
        properties.indexes = None;
        properties.foreign_keys = None;
        plan(dialect, &duplicate_table(dialect, &properties, schema, &from, &to, true).changes).steps().len()
    }

    #[test]
    fn postgres_writes_the_table_its_indexes_and_keys_under_names_that_cannot_clash_with_the_original() {
        let (sql, duplicate) = script(ConnectionKind::Postgres, Some("public"), false);
        assert!(sql.contains("CREATE TABLE \"public\".\"orders_copy\""), "{sql}");
        assert!(sql.contains("\"id\" serial") && sql.contains("PRIMARY KEY (\"id\")"), "{sql}");
        // Index names are per schema: they follow the new table's name.
        assert!(sql.contains("CREATE INDEX \"orders_copy_by_note\" ON \"public\".\"orders_copy\" (\"note\")"), "{sql}");
        assert!(sql.contains("CREATE UNIQUE INDEX \"idx_customer_copy\" ON \"public\".\"orders_copy\" (\"customer_id\")"), "{sql}");
        assert!(!sql.contains("\"orders_by_note\"") && !sql.contains("CREATE INDEX \"orders_pkey\""), "{sql}");
        // A foreign key of another table stays; one that points at the table itself points at the copy.
        assert!(sql.contains("REFERENCES \"public\".\"customers\" (\"id\") ON DELETE CASCADE"), "{sql}");
        assert!(sql.contains("REFERENCES \"public\".\"orders_copy\" (\"id\")"), "{sql}");
        assert!(!sql.contains("INSERT"), "no rows unless asked: {sql}");
        assert!(duplicate.notes.is_empty(), "{:?}", duplicate.notes);
    }

    #[test]
    fn postgres_copies_the_rows_and_moves_the_sequence_past_them() {
        let (sql, _) = script(ConnectionKind::Postgres, Some("public"), true);
        assert!(sql.contains("INSERT INTO \"public\".\"orders_copy\" (\"id\", \"customer_id\", \"note\") SELECT \"id\", \"customer_id\", \"note\" FROM \"public\".\"orders\";"), "{sql}");
        assert!(
            sql.contains("SELECT setval(pg_get_serial_sequence('\"public\".\"orders_copy\"', 'id'), COALESCE(MAX(\"id\"), 1), MAX(\"id\") IS NOT NULL) FROM \"public\".\"orders_copy\";"),
            "{sql}"
        );
        // Rows come after every structure change.
        assert!(sql.find("CREATE TABLE").unwrap() < sql.find("INSERT INTO").unwrap());
        assert!(sql.find("CREATE INDEX").unwrap() < sql.find("INSERT INTO").unwrap());
    }

    #[test]
    fn mysql_keeps_its_index_names_per_table_and_renames_the_foreign_keys_that_are_per_database() {
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
            let (sql, _) = script(kind, Some("shop"), true);
            assert!(sql.contains("CREATE TABLE `shop`.`orders_copy`"), "{sql}");
            assert!(sql.contains("INDEX `orders_by_note`") && sql.contains("INDEX `idx_customer`"), "{sql}");
            assert!(sql.contains("`orders_copy_customer_fk`") && sql.contains("`orders_copy_parent_fk`"), "{sql}");
            assert!(!sql.contains("CONSTRAINT `orders_customer_fk` "), "the original's name is not reused: {sql}");
            assert!(sql.contains("INSERT INTO `shop`.`orders_copy` (`id`, `customer_id`, `note`) SELECT `id`, `customer_id`, `note` FROM `shop`.`orders`;"), "{sql}");
            assert!(!sql.contains("setval"), "{sql}");
        }
    }

    #[test]
    fn sqlite_renames_its_indexes_and_puts_the_foreign_keys_inside_the_table() {
        let (sql, _) = script(ConnectionKind::Sqlite, None, true);
        assert!(sql.contains("CREATE TABLE \"orders_copy\""), "{sql}");
        assert!(sql.contains("REFERENCES \"customers\" (\"id\")"), "{sql}");
        assert!(sql.contains("CREATE INDEX \"orders_copy_by_note\" ON \"orders_copy\" (\"note\")"), "{sql}");
        assert!(sql.contains("INSERT INTO \"orders_copy\" (\"id\", \"customer_id\", \"note\") SELECT \"id\", \"customer_id\", \"note\" FROM \"orders\";"), "{sql}");
    }

    #[test]
    fn duckdb_copies_the_table_and_the_rows_without_a_sequence_to_move() {
        // DuckDB has no referential actions: its keys are the plain ones.
        let dialect = dialect_for(ConnectionKind::Duckdb).unwrap();
        let mut properties = orders();
        properties.foreign_keys.as_mut().unwrap().iter_mut().for_each(|key| key.on_delete = None);
        let (from, to) = (TableId { schema: Some("main".into()), name: "orders".into() }, TableId { schema: Some("main".into()), name: "orders_copy".into() });
        let duplicate = duplicate_table(dialect, &properties, Some("main"), &from, &to, true);
        let planned = plan(dialect, &duplicate.changes);
        assert!(planned.executable(), "{:?}", planned.first_error());
        let sql = planned.script();
        assert!(sql.contains("CREATE TABLE \"main\".\"orders_copy\""), "{sql}");
        assert!(sql.contains("CREATE INDEX \"orders_copy_by_note\" ON \"main\".\"orders_copy\""), "{sql}");
        assert!(sql.contains("INSERT INTO \"main\".\"orders_copy\""), "{sql}");
        assert!(!sql.contains("setval"), "{sql}");
    }

    #[test]
    fn sql_server_writes_the_identity_values_of_the_rows_it_copies() {
        let (sql, _) = script(ConnectionKind::Mssql, Some("dbo"), true);
        assert!(sql.contains("CREATE TABLE \"dbo\".\"orders_copy\"") || sql.contains("CREATE TABLE [dbo].[orders_copy]"), "{sql}");
        let on = sql.find("SET IDENTITY_INSERT").expect("identity insert is switched on");
        let insert = sql.find("INSERT INTO").expect("the rows");
        let off = sql.find("OFF;").expect("and off again");
        assert!(on < insert && insert < off, "{sql}");
        // A failing INSERT must not leave it on for the session: the CATCH switches it off and rethrows, in the same batch.
        let (try_at, catch_at) = (sql.find("BEGIN TRY").expect("a TRY"), sql.find("BEGIN CATCH").expect("a CATCH"));
        let rethrow = sql.find("THROW;").expect("the error goes on");
        assert!(try_at < on && insert < catch_at && catch_at < sql.rfind("OFF;").unwrap() && sql.rfind("OFF;").unwrap() < rethrow, "{sql}");
        assert_eq!(script_steps(ConnectionKind::Mssql, Some("dbo")), 2, "the table and one batch for the rows");
        assert!(!sql.contains("setval"), "{sql}");
    }

    #[test]
    fn sql_server_copies_its_nonclustered_indexes_as_the_describe_reads_them_and_says_what_it_cannot_copy() {
        let ix = |name: &str, method: &str, unique: bool, definition: &str| TableIndex {
            name: name.into(),
            columns: vec!["note".into()],
            unique,
            primary: false,
            method: Some(method.into()),
            definition: Some(definition.into()),
        };
        let mut properties = orders();
        properties.indexes = Some(vec![
            TableIndex { name: "PK_orders".into(), columns: vec!["id".into()], unique: true, primary: true, method: Some("CLUSTERED".into()), definition: None },
            ix("ix_note", "NONCLUSTERED", false, "CREATE NONCLUSTERED INDEX [ix_note] ON [dbo].[orders] ([note])"),
            ix("ux_note", "NONCLUSTERED", true, "CREATE UNIQUE NONCLUSTERED INDEX [ux_note] ON [dbo].[orders] ([note])"),
            ix("ix_desc", "NONCLUSTERED", false, "CREATE NONCLUSTERED INDEX [ix_desc] ON [dbo].[orders] ([note] DESC)"),
            ix("ix_inc", "NONCLUSTERED", false, "CREATE NONCLUSTERED INDEX [ix_inc] ON [dbo].[orders] ([note]) INCLUDE ([customer_id])"),
            ix("ix_filtered", "NONCLUSTERED", false, "CREATE NONCLUSTERED INDEX [ix_filtered] ON [dbo].[orders] ([note]) WHERE ([note] IS NOT NULL)"),
            ix("cx_note", "CLUSTERED", false, "CREATE CLUSTERED INDEX [cx_note] ON [dbo].[orders] ([note])"),
            ix("csx_note", "NONCLUSTERED COLUMNSTORE", false, "CREATE NONCLUSTERED COLUMNSTORE INDEX [csx_note] ON [dbo].[orders] ([note])"),
        ]);
        let dialect = dialect_for(ConnectionKind::Mssql).unwrap();
        let (from, to) = (TableId { schema: Some("dbo".into()), name: "orders".into() }, TableId { schema: Some("dbo".into()), name: "orders_copy".into() });
        let duplicate = duplicate_table(dialect, &properties, Some("dbo"), &from, &to, false);
        let planned = plan(dialect, &duplicate.changes);
        assert!(planned.executable(), "{:?}", planned.first_error());
        let sql = planned.script();
        assert!(sql.contains("CREATE INDEX [ix_note] ON [dbo].[orders_copy] ([note])"), "{sql}");
        assert!(sql.contains("CREATE UNIQUE INDEX [ux_note] ON [dbo].[orders_copy] ([note])"), "{sql}");
        assert_eq!(sql.matches("CREATE INDEX").count() + sql.matches("CREATE UNIQUE INDEX").count(), 2, "{sql}");
        for name in ["ix_desc", "ix_inc", "ix_filtered", "cx_note", "csx_note"] {
            assert!(duplicate.notes.iter().any(|note| note.contains(&format!("Index {name} on"))), "{name}: {:?}", duplicate.notes);
        }
        assert_eq!(duplicate.notes.iter().filter(|note| note.contains("not a plain index")).count(), 5, "{:?}", duplicate.notes);
    }

    #[test]
    fn clickhouse_copies_the_rows_with_an_insert_select() {
        let dialect = dialect_for(ConnectionKind::Clickhouse).unwrap();
        let (from, to) = (TableId { schema: Some("shop".into()), name: "orders".into() }, TableId { schema: Some("shop".into()), name: "orders_copy".into() });
        let mut properties = orders();
        properties.foreign_keys = None;
        properties.indexes = None;
        let duplicate = duplicate_table(dialect, &properties, Some("shop"), &from, &to, true);
        let planned = plan(dialect, &duplicate.changes);
        assert!(planned.executable(), "{:?}", planned.first_error());
        let sql = planned.script();
        assert!(sql.contains("ENGINE = MergeTree ORDER BY (`id`)"), "{sql}");
        assert!(sql.contains("INSERT INTO `shop`.`orders_copy` (`id`, `customer_id`, `note`) SELECT `id`, `customer_id`, `note` FROM `shop`.`orders`;"), "{sql}");
        assert_eq!(duplicate.notes.len(), 1, "the engine is said not to be copied: {:?}", duplicate.notes);
        // Indexes and foreign keys are left out and said so: ClickHouse has neither to create here.
        let with_keys = duplicate_table(dialect, &orders(), Some("shop"), &from, &to, false);
        assert!(plan(dialect, &with_keys.changes).executable());
        assert!(with_keys.notes.iter().any(|note| note.contains("index(es)")) && with_keys.notes.iter().any(|note| note.contains("foreign key(s)")), "{:?}", with_keys.notes);
        // No BEGIN: ClickHouse refuses it without experimental transactions, so the copy runs statement by statement.
        assert!(!planned.transactional);
    }

    #[test]
    fn a_generated_column_is_left_out_of_the_copy_and_said_so() {
        let mut properties = orders();
        properties.columns.push(TableColumn { name: "total".into(), data_type: "integer".into(), nullable: true, is_generated: Some(true), ..TableColumn::default() });
        let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
        let (from, to) = (TableId { schema: Some("public".into()), name: "orders".into() }, TableId { schema: Some("public".into()), name: "orders_copy".into() });
        let duplicate = duplicate_table(dialect, &properties, Some("public"), &from, &to, true);
        assert_eq!(duplicate.notes.len(), 1, "{:?}", duplicate.notes);
        let sql = plan(dialect, &duplicate.changes).script();
        assert!(!sql.contains("\"total\""), "{sql}");
    }

    #[test]
    fn index_names_stay_inside_the_dialect_limit_and_unique() {
        let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
        let mut taken = HashSet::new();
        let long = "i".repeat(60);
        let name = fresh(dialect, &mut taken, &long, "orders", "orders_copy");
        assert!(name.len() <= 63, "{name}");
        let again = fresh(dialect, &mut taken, &long, "orders", "orders_copy");
        assert_ne!(name, again);
        assert!(again.len() <= 63, "{again}");
    }

    #[test]
    fn a_name_without_the_table_in_it_takes_the_suffix_of_the_copy() {
        let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
        let mut taken = HashSet::new();
        assert_eq!(fresh(dialect, &mut taken, "by_note", "orders", "orders_copy"), "by_note_copy");
        assert_eq!(fresh(dialect, &mut taken, "by_note", "orders", "archive"), "by_note_archive");
        assert_eq!(fresh(dialect, &mut taken, "orders_idx", "orders", "orders_copy"), "orders_copy_idx");
    }

    /// Records what runs; refuses the statement that has `fail_on` in it.
    struct Runner {
        ran: Vec<String>,
        fail_on: &'static str,
    }

    impl crate::sql_ddl::apply::StatementRunner for Runner {
        fn run(&mut self, sql: &str) -> Result<(), String> {
            if sql.contains(self.fail_on) {
                return Err(format!("refused: {sql}"));
            }
            self.ran.push(sql.to_owned());
            Ok(())
        }
    }

    #[test]
    fn a_copy_with_rows_is_one_transaction_only_where_the_ddl_rolls_back() {
        for (kind, schema, transactional) in [
            (ConnectionKind::Postgres, Some("public"), true),
            (ConnectionKind::Sqlite, None, true),
            (ConnectionKind::Duckdb, Some("main"), true),
            (ConnectionKind::Mssql, Some("dbo"), true),
            (ConnectionKind::Mysql, Some("shop"), false),
            (ConnectionKind::Mariadb, Some("shop"), false),
            (ConnectionKind::Clickhouse, Some("shop"), false),
        ] {
            let dialect = dialect_for(kind).unwrap();
            let (from, to) = (TableId { schema: schema.map(str::to_owned), name: "orders".into() }, TableId { schema: schema.map(str::to_owned), name: "orders_copy".into() });
            let mut properties = orders();
            if kind == ConnectionKind::Clickhouse {
                (properties.indexes, properties.foreign_keys) = (None, None);
            }
            // DuckDB has no referential actions.
            properties.foreign_keys.iter_mut().flatten().filter(|_| kind == ConnectionKind::Duckdb).for_each(|key| key.on_delete = None);
            let planned = plan(dialect, &duplicate_table(dialect, &properties, schema, &from, &to, true).changes);
            assert!(planned.executable(), "{kind:?}: {:?}", planned.first_error());
            assert_eq!(planned.transactional, transactional, "{kind:?}");
        }
    }

    #[test]
    fn a_failed_insert_on_mysql_keeps_the_table_and_says_what_ran_and_what_failed() {
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
            let dialect = dialect_for(kind).unwrap();
            let (from, to) = (TableId { schema: Some("shop".into()), name: "orders".into() }, TableId { schema: Some("shop".into()), name: "orders_copy".into() });
            let planned = plan(dialect, &duplicate_table(dialect, &orders(), Some("shop"), &from, &to, true).changes);
            let mut runner = Runner { ran: Vec::new(), fail_on: "INSERT INTO" };
            let outcome = crate::sql_ddl::apply::apply(&planned, &mut runner);
            // No BEGIN and no ROLLBACK: each DDL statement committed as it ran, and nothing pretends to undo it.
            assert!(runner.ran.iter().all(|sql| sql != "BEGIN" && sql != "ROLLBACK" && sql != "COMMIT"), "{kind:?}: {:?}", runner.ran);
            assert!(runner.ran.iter().any(|sql| sql.starts_with("CREATE TABLE")) && runner.ran.iter().any(|sql| sql.contains("INDEX")), "{:?}", runner.ran);
            assert!(!outcome.transactional && !outcome.rolled_back && !outcome.succeeded());
            assert!(!outcome.applied.is_empty(), "the structure that ran is reported as applied");
            let steps = planned.steps();
            assert_eq!(outcome.failed.as_ref().map(|failed| failed.step), Some(steps.len() - 1), "the INSERT is the last statement");
            let report = outcome.report(&steps);
            assert!(report.contains(&format!("Statement {} of {} failed", steps.len(), steps.len())), "{report}");
            assert!(!report.contains("rolled back"), "{report}");
        }
    }
}
