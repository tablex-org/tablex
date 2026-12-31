//! Google BigQuery DDL. Not transactional: every statement is a job of its own, and what it changed stays.
//!
//! It names and quotes as [`super::spanner::GOOGLE`] does; the statements differ: keys are declared and `NOT ENFORCED` (and may
//! be changed), a column's default stands before `NOT NULL`, comments are `OPTIONS (description = …)`, tables and columns are
//! renamed, a dataset is a schema, and there is no index.
//!
//! Not written from here (run them in a SQL tab): a change of a column's type, nullability, default or description (`ALTER
//! COLUMN`), a renamed view or dataset, partitioning, clustering and the other table options.

use super::{
    column_list, default_sql, ident, literal, named_fk, objects, table_sql, type_sql, Change, ColumnSpec, DdlCapabilities,
    DdlDialect, DdlError, FkAction, ForeignKeySpec, NameRules, NamespaceKind, ObjectCapabilities,
};
use crate::sql_table::SqlDialect;

pub(super) struct BigQuery;

fn refuse(what: &str) -> DdlError {
    DdlError::Unsupported(format!("BigQuery {what}; write the statement in a SQL tab."))
}

impl BigQuery {
    /// ` OPTIONS (description = '…')`, or nothing.
    fn description(&self, comment: Option<&str>) -> String {
        match comment.filter(|comment| !comment.is_empty()) {
            Some(comment) => format!(" OPTIONS (description = {})", literal(self, comment)),
            None => String::new(),
        }
    }

    /// The default of a column, as it is written after `DEFAULT`.
    fn default_of(&self, column: &ColumnSpec) -> Result<Option<String>, DdlError> {
        column.default.as_deref().filter(|default| !default.trim().is_empty()).map(|default| default_sql(self, default)).transpose()
    }

    fn name_and_type(&self, column: &ColumnSpec) -> Result<String, DdlError> {
        if column.auto_increment {
            return Err(refuse("has no auto-increment column (use a default such as GENERATE_UUID())"));
        }
        Ok(format!("{} {}", ident(self, "column", &column.name)?, type_sql(self, &column.data_type)?))
    }

    /// `name type [DEFAULT ..] [NOT NULL] [OPTIONS (..)]`
    fn column_definition(&self, column: &ColumnSpec) -> Result<String, DdlError> {
        let mut sql = self.name_and_type(column)?;
        if let Some(default) = self.default_of(column)? {
            sql.push_str(&format!(" DEFAULT {default}"));
        }
        if !column.nullable {
            sql.push_str(" NOT NULL");
        }
        sql.push_str(&self.description(column.comment.as_deref()));
        Ok(sql)
    }
}

impl DdlDialect for BigQuery {
    fn flavor(&self) -> super::Flavor {
        super::Flavor::Postgres
    }

    fn label(&self) -> &'static str {
        "BigQuery"
    }

    fn quoting(&self) -> SqlDialect {
        SqlDialect::BIGQUERY
    }

    fn transactional(&self) -> bool {
        false
    }

    fn schema_is_database(&self) -> bool {
        false
    }

    fn max_identifier_length(&self) -> Option<usize> {
        Some(1024)
    }

    /// Column names do not tell case apart.
    fn name_rules(&self) -> NameRules {
        NameRules::IGNORE_CASE
    }

    fn capabilities(&self) -> DdlCapabilities {
        DdlCapabilities { indexes: false, foreign_keys: true, primary_key_edit: true, column_comments: false, alter_column: false }
    }

    fn object_capabilities(&self) -> ObjectCapabilities {
        ObjectCapabilities {
            drop_cascade: false,
            truncate_statement: true,
            truncate_options: false,
            drop_list: false,
            truncate_list: false,
            rename_view: false,
            materialized_views: true,
            create_namespace: &[NamespaceKind::Schema],
            drop_namespace: &[NamespaceKind::Schema],
            rename_namespace: &[],
        }
    }

    fn common_types(&self) -> &'static [&'static str] {
        &["INT64", "FLOAT64", "NUMERIC", "BIGNUMERIC", "BOOL", "STRING", "STRING(255)", "BYTES", "DATE", "DATETIME", "TIME", "TIMESTAMP", "INTERVAL", "JSON", "GEOGRAPHY", "ARRAY<STRING>", "STRUCT<name STRING>", "RANGE<DATE>"]
    }

    fn statements(&self, change: &Change, _inline: &[ForeignKeySpec]) -> Result<Vec<String>, DdlError> {
        Ok(match change {
            Change::CreateTable { table, columns, primary_key, comment } => {
                if columns.is_empty() {
                    return Err(DdlError::Invalid(format!("Table {table} has no column.")));
                }
                let mut definitions = columns.iter().map(|column| self.column_definition(column)).collect::<Result<Vec<_>, _>>()?;
                if !primary_key.is_empty() {
                    definitions.push(format!("PRIMARY KEY ({}) NOT ENFORCED", column_list(self, "primary key", primary_key)?));
                }
                vec![format!("CREATE TABLE {} (\n  {}\n){}", table_sql(self, table)?, definitions.join(",\n  "), self.description(comment.as_deref()))]
            }
            Change::DropTable { table, cascade } => vec![objects::drop_statement(self, "TABLE", table, *cascade)?],
            Change::DropView { table, materialized, cascade } => {
                vec![objects::drop_statement(self, objects::view_keyword(self, *materialized)?, table, *cascade)?]
            }
            Change::RenameTable { table, to } => {
                objects::checked_name(self, "table", to)?;
                // The new name is bare: a table stays in its dataset.
                vec![format!("ALTER TABLE {} RENAME TO {}", table_sql(self, table)?, self.quote(to))]
            }
            Change::RenameView { .. } => return Err(refuse("cannot rename a view")),
            Change::TruncateTable { table, restart_identity, cascade } => objects::truncate_statements(self, table, *restart_identity, *cascade)?,
            Change::CreateNamespace { kind, name } => objects::create_namespace(self, *kind, name)?,
            Change::DropNamespace { kind, name, cascade } => objects::drop_namespace(self, *kind, name, *cascade)?,
            Change::RenameNamespace { .. } => return Err(refuse("cannot rename a dataset")),
            Change::AddColumn { table, column } => {
                if !column.nullable {
                    return Err(refuse("cannot add a NOT NULL column to a table"));
                }
                let target = table_sql(self, table)?;
                let mut statements = vec![format!("ALTER TABLE {target} ADD COLUMN {}{}", self.name_and_type(column)?, self.description(column.comment.as_deref()))];
                // A new column takes its default by a statement of its own.
                if let Some(default) = self.default_of(column)? {
                    statements.push(format!("ALTER TABLE {target} ALTER COLUMN {} SET DEFAULT {default}", ident(self, "column", &column.name)?));
                }
                statements
            }
            Change::DropColumn { table, column } => {
                vec![format!("ALTER TABLE {} DROP COLUMN {}", table_sql(self, table)?, ident(self, "column", column)?)]
            }
            Change::RenameColumn { table, from, to } => {
                objects::checked_name(self, "column", to)?;
                vec![format!("ALTER TABLE {} RENAME COLUMN {} TO {}", table_sql(self, table)?, ident(self, "column", from)?, self.quote(to))]
            }
            Change::AlterColumn { .. } => return Err(refuse("changes a column by ALTER COLUMN, which is not written from here")),
            Change::SetPrimaryKey { table, columns, previous } => {
                let target = table_sql(self, table)?;
                let mut statements = Vec::new();
                if previous.is_some() {
                    statements.push(format!("ALTER TABLE {target} DROP PRIMARY KEY"));
                }
                if !columns.is_empty() {
                    statements.push(format!("ALTER TABLE {target} ADD PRIMARY KEY ({}) NOT ENFORCED", column_list(self, "primary key", columns)?));
                }
                statements
            }
            Change::CreateIndex { .. } | Change::DropIndex { .. } => return Err(refuse("has no indexes of this kind")),
            Change::AddForeignKey { table, foreign_key } => {
                if [foreign_key.on_update, foreign_key.on_delete].into_iter().flatten().any(|action| action != FkAction::NoAction) {
                    return Err(refuse("does not enforce a foreign key, so it has no ON DELETE or ON UPDATE action"));
                }
                let mut key = foreign_key.clone();
                (key.on_update, key.on_delete) = (None, None);
                vec![format!("ALTER TABLE {} ADD {} NOT ENFORCED", table_sql(self, table)?, named_fk(self, &key, false)?)]
            }
            Change::DropForeignKey { table, name } => {
                vec![format!("ALTER TABLE {} DROP CONSTRAINT {}", table_sql(self, table)?, ident(self, "foreign key", name)?)]
            }
            Change::SyncRows { statements, .. } => return Ok(statements.clone()),
            Change::CopyRows { .. } => return super::duplicate::copy_rows_statements(self, change),
            Change::Account(account) => return self.account_statements(account, crate::sql_account::Reveal::Redacted),
            Change::Partition(partition) => return self.partition_statements(partition),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::connections::ConnectionKind;
    use crate::sql_table::SqlDialect;

    fn dialect() -> &'static dyn DdlDialect {
        dialect_of(ConnectionKind::Bigquery, Some(SqlDialect::BIGQUERY)).unwrap()
    }

    fn column(name: &str, data_type: &str, nullable: bool) -> ColumnSpec {
        ColumnSpec { name: name.into(), data_type: data_type.into(), nullable, ..ColumnSpec::default() }
    }

    fn sql(change: Change) -> String {
        dialect().statements(&change, &[]).unwrap_or_else(|error| panic!("{error}")).join(";\n")
    }

    fn refused(change: Change) -> String {
        dialect().statements(&change, &[]).expect_err("is refused").to_string()
    }

    #[test]
    fn a_table_declares_its_keys_unenforced_and_takes_nested_types() {
        let mut note = column("note", "STRING", false);
        note.default = Some("it's \\".into());
        note.comment = Some("say \"hi\"".into());
        let nested = column("lines", "ARRAY<STRUCT<sku STRING, n INT64>>", true);
        let create = Change::CreateTable { table: TableId::new(Some("shop"), "Orders"), columns: vec![column("id", "INT64", false), note, nested.clone()], primary_key: vec!["id".into()], comment: Some("orders".into()) };
        assert_eq!(
            sql(create),
            "CREATE TABLE `shop`.`Orders` (\n  `id` INT64 NOT NULL,\n  `note` STRING DEFAULT 'it\\'s \\\\' NOT NULL OPTIONS (description = 'say \"hi\"'),\n  `lines` ARRAY<STRUCT<sku STRING, n INT64>>,\n  PRIMARY KEY (`id`) NOT ENFORCED\n) OPTIONS (description = 'orders')"
        );
        // A key is not needed.
        let keyless = Change::CreateTable { table: TableId::new(Some("shop"), "log"), columns: vec![column("at", "TIMESTAMP", true)], primary_key: vec![], comment: None };
        assert_eq!(sql(keyless), "CREATE TABLE `shop`.`log` (\n  `at` TIMESTAMP\n)");
        // A comma outside every bracket would start another column.
        let two = Change::AddColumn { table: TableId::new(Some("shop"), "log"), column: column("x", "INT64, y INT64", true) };
        assert!(refused(two).contains("','"));
    }

    #[test]
    fn objects_are_changed_as_bigquery_can() {
        let table = TableId::new(Some("d"), "t");
        assert_eq!(sql(Change::DropTable { table: table.clone(), cascade: false }), "DROP TABLE `d`.`t`");
        assert_eq!(sql(Change::DropView { table: table.clone(), materialized: true, cascade: false }), "DROP MATERIALIZED VIEW `d`.`t`");
        assert_eq!(sql(Change::RenameTable { table: table.clone(), to: "u".into() }), "ALTER TABLE `d`.`t` RENAME TO `u`");
        assert_eq!(sql(Change::RenameColumn { table: table.clone(), from: "a".into(), to: "b".into() }), "ALTER TABLE `d`.`t` RENAME COLUMN `a` TO `b`");
        assert_eq!(sql(Change::DropColumn { table: table.clone(), column: "a".into() }), "ALTER TABLE `d`.`t` DROP COLUMN `a`");
        assert_eq!(sql(Change::TruncateTable { table: table.clone(), restart_identity: false, cascade: false }), "TRUNCATE TABLE `d`.`t`");
        assert_eq!(sql(Change::CreateNamespace { kind: NamespaceKind::Schema, name: "sales".into() }), "CREATE SCHEMA `sales`");
        assert_eq!(sql(Change::DropNamespace { kind: NamespaceKind::Schema, name: "sales".into(), cascade: false }), "DROP SCHEMA `sales`");
        let mut added = column("c", "BOOL", true);
        added.default = Some("false".into());
        assert_eq!(sql(Change::AddColumn { table: table.clone(), column: added }), "ALTER TABLE `d`.`t` ADD COLUMN `c` BOOL;\nALTER TABLE `d`.`t` ALTER COLUMN `c` SET DEFAULT false");
        assert!(refused(Change::AddColumn { table: table.clone(), column: column("c", "BOOL", false) }).contains("NOT NULL"));
        let previous = Some(PrimaryKeyRef { name: None, columns: vec!["a".into()] });
        assert_eq!(sql(Change::SetPrimaryKey { table: table.clone(), columns: vec!["b".into()], previous: previous.clone() }), "ALTER TABLE `d`.`t` DROP PRIMARY KEY;\nALTER TABLE `d`.`t` ADD PRIMARY KEY (`b`) NOT ENFORCED");
        assert_eq!(sql(Change::SetPrimaryKey { table: table.clone(), columns: vec![], previous }), "ALTER TABLE `d`.`t` DROP PRIMARY KEY");
        let key = ForeignKeySpec { name: "fk".into(), columns: vec!["a".into()], ref_table: TableId::new(Some("d"), "p"), ref_columns: vec!["id".into()], on_delete: None, on_update: None };
        assert_eq!(sql(Change::AddForeignKey { table: table.clone(), foreign_key: key.clone() }), "ALTER TABLE `d`.`t` ADD CONSTRAINT `fk` FOREIGN KEY (`a`) REFERENCES `d`.`p` (`id`) NOT ENFORCED");
        let cascading = ForeignKeySpec { on_delete: Some(FkAction::Cascade), ..key };
        assert!(refused(Change::AddForeignKey { table: table.clone(), foreign_key: cascading }).contains("ON DELETE"));
        for change in [
            Change::AlterColumn { table: table.clone(), from: column("c", "INT64", true), to: column("c", "NUMERIC", true) },
            Change::RenameView { table: table.clone(), to: "w".into(), materialized: false },
            Change::CreateIndex { table: table.clone(), index: IndexSpec { name: "i".into(), columns: vec!["a".into()], unique: false } },
        ] {
            assert!(refused(change.clone()).contains("SQL tab"), "{change:?}");
        }
        assert!(dialect().capabilities().primary_key_edit && !dialect().capabilities().indexes && !dialect().transactional());
        assert_eq!(dialect_for(ConnectionKind::Bigquery).unwrap().quoting(), SqlDialect::BIGQUERY);
    }
}
