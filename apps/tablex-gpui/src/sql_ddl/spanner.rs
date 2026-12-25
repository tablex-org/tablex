//! Cloud Spanner DDL, one impl per database dialect. Not transactional: every schema change is an operation of its own that stays.
//!
//! GoogleSQL names with backticks, puts `PRIMARY KEY (..)` after the column list and a column's default in parentheses; the
//! PostgreSQL dialect quotes with `"` and writes the key inside the list. [`super::dialect_for`] answers GoogleSQL's, which has the
//! same capabilities as the other; [`super::dialect_of`] picks by the dialect the connection reported, and whatever writes SQL
//! must ask that one.
//!
//! Not written from here (run them in a SQL tab): a change of a column's type, nullability or default (`ALTER COLUMN` restates the
//! column in GoogleSQL, and an option it does not repeat, such as `allow_commit_timestamp`, would be lost), a renamed column or
//! view (Spanner has neither), a changed primary key (fixed when the table is made), and comments.

use super::{
    column_list, default_sql, ident, index_columns, named_fk, objects, table_sql, type_sql, Change, ColumnSpec, DdlCapabilities,
    DdlDialect, DdlError, ForeignKeySpec, NameRules, NamespaceKind, ObjectCapabilities, TableId,
};
use crate::sql_table::SqlDialect;

pub(super) struct Spanner {
    postgres: bool,
}

impl Spanner {
    pub(super) const fn postgres() -> Self {
        Self { postgres: true }
    }
}

pub(super) static GOOGLE: Spanner = Spanner { postgres: false };
pub(super) static POSTGRES: Spanner = Spanner { postgres: true };

fn refuse(what: &str) -> DdlError {
    DdlError::Unsupported(format!("Spanner {what}; write the statement in a SQL tab."))
}

impl Spanner {
    /// `name type [NOT NULL] [DEFAULT ..]`
    fn column_definition(&self, column: &ColumnSpec) -> Result<String, DdlError> {
        if column.auto_increment {
            return Err(refuse("has no auto-increment column (use a sequence or a UUID default)"));
        }
        if column.comment.as_deref().is_some_and(|comment| !comment.is_empty()) {
            return Err(refuse("keeps no column comments"));
        }
        let mut sql = format!("{} {}", ident(self, "column", &column.name)?, type_sql(self, &column.data_type)?);
        if !column.nullable {
            sql.push_str(" NOT NULL");
        }
        if let Some(default) = column.default.as_deref().filter(|default| !default.trim().is_empty()) {
            let default = default_sql(self, default)?;
            sql.push_str(&if self.postgres { format!(" DEFAULT {default}") } else { format!(" DEFAULT ({default})") });
        }
        Ok(sql)
    }

    /// An index lives in the schema of its table: GoogleSQL names it there when it is made and dropped; the PostgreSQL dialect
    /// names it bare when it is made (`qualified` false) and in its schema when it is dropped.
    fn index_name(&self, table: &TableId, name: &str, qualified: bool) -> Result<String, DdlError> {
        ident(self, "index", name)?;
        let schema = table.schema.clone().filter(|_| qualified);
        table_sql(self, &TableId { schema, name: name.to_owned() })
    }

    /// A table of the default schema may be named with it (`public`) or without one.
    fn in_named_schema(&self, table: &TableId) -> bool {
        table.schema.as_deref().is_some_and(|schema| !schema.is_empty() && !(self.postgres && schema == "public"))
    }
}

impl DdlDialect for Spanner {
    fn flavor(&self) -> super::Flavor {
        super::Flavor::Postgres
    }

    fn label(&self) -> &'static str {
        "Spanner"
    }

    fn truncate_limit(&self) -> Option<std::borrow::Cow<'static, str>> {
        Some(t!("ddl.warn_truncate_limit"))
    }

    fn quoting(&self) -> SqlDialect {
        if self.postgres {
            SqlDialect::SPANNER_POSTGRES
        } else {
            SqlDialect::SPANNER
        }
    }

    fn transactional(&self) -> bool {
        false
    }

    fn schema_is_database(&self) -> bool {
        false
    }

    fn max_identifier_length(&self) -> Option<usize> {
        Some(128)
    }

    /// GoogleSQL does not tell the case of names apart.
    fn name_rules(&self) -> NameRules {
        if self.postgres {
            NameRules::EXACT
        } else {
            NameRules::IGNORE_CASE
        }
    }

    fn capabilities(&self) -> DdlCapabilities {
        DdlCapabilities { indexes: true, foreign_keys: true, primary_key_edit: false, column_comments: false, alter_column: false }
    }

    fn object_capabilities(&self) -> ObjectCapabilities {
        ObjectCapabilities {
            drop_cascade: false,
            truncate_statement: false,
            truncate_options: false,
            drop_list: false,
            truncate_list: false,
            rename_view: false,
            materialized_views: false,
            create_namespace: &[NamespaceKind::Schema],
            drop_namespace: &[NamespaceKind::Schema],
            rename_namespace: &[],
        }
    }

    fn common_types(&self) -> &'static [&'static str] {
        if self.postgres {
            &["bigint", "double precision", "real", "numeric", "boolean", "varchar", "varchar(255)", "text", "bytea", "date", "timestamptz", "jsonb", "uuid", "text[]"]
        } else {
            &["INT64", "FLOAT64", "FLOAT32", "NUMERIC", "BOOL", "STRING(MAX)", "STRING(255)", "BYTES(MAX)", "DATE", "TIMESTAMP", "JSON", "UUID", "ARRAY<STRING(MAX)>"]
        }
    }

    fn statements(&self, change: &Change, _inline: &[ForeignKeySpec]) -> Result<Vec<String>, DdlError> {
        Ok(match change {
            Change::CreateTable { table, columns, primary_key, comment } => {
                if columns.is_empty() {
                    return Err(DdlError::Invalid(format!("Table {table} has no column.")));
                }
                if primary_key.is_empty() {
                    return Err(DdlError::Invalid(format!("Table {table} needs a primary key: Spanner stores its rows by it.")));
                }
                if comment.as_deref().is_some_and(|comment| !comment.is_empty()) {
                    return Err(refuse("keeps no table comments"));
                }
                let mut definitions = columns.iter().map(|column| self.column_definition(column)).collect::<Result<Vec<_>, _>>()?;
                let key = column_list(self, "primary key", primary_key)?;
                if self.postgres {
                    definitions.push(format!("PRIMARY KEY ({key})"));
                }
                let after = if self.postgres { String::new() } else { format!(" PRIMARY KEY ({key})") };
                vec![format!("CREATE TABLE {} (\n  {}\n){after}", table_sql(self, table)?, definitions.join(",\n  "))]
            }
            Change::DropTable { table, cascade } => vec![objects::drop_statement(self, "TABLE", table, *cascade)?],
            Change::DropView { table, materialized, cascade } => {
                vec![objects::drop_statement(self, objects::view_keyword(self, *materialized)?, table, *cascade)?]
            }
            Change::RenameTable { table, to } => {
                objects::checked_name(self, "table", to)?;
                // Seen on the emulator: the PostgreSQL dialect takes a bare new name only, and `ALTER TABLE s.t RENAME TO u`
                // moves the table out of `s` into `public`.
                if self.postgres && self.in_named_schema(table) {
                    return Err(refuse("would move a renamed table of a named schema into public"));
                }
                let target = TableId { schema: table.schema.clone().filter(|_| !self.postgres), name: to.clone() };
                vec![format!("ALTER TABLE {} RENAME TO {}", table_sql(self, table)?, table_sql(self, &target)?)]
            }
            Change::RenameView { .. } => return Err(refuse("cannot rename a view")),
            Change::TruncateTable { table, restart_identity, cascade } => {
                if *restart_identity || *cascade {
                    return Err(refuse("has no TRUNCATE, so no RESTART IDENTITY or CASCADE"));
                }
                // No TRUNCATE, and a DELETE needs a WHERE.
                vec![format!("DELETE FROM {} WHERE true", table_sql(self, table)?)]
            }
            Change::CreateNamespace { kind, name } => objects::create_namespace(self, *kind, name)?,
            Change::DropNamespace { kind, name, cascade } => objects::drop_namespace(self, *kind, name, *cascade)?,
            Change::RenameNamespace { .. } => return Err(refuse("cannot rename a schema")),
            Change::AddColumn { table, column } => {
                vec![format!("ALTER TABLE {} ADD COLUMN {}", table_sql(self, table)?, self.column_definition(column)?)]
            }
            Change::DropColumn { table, column } => {
                vec![format!("ALTER TABLE {} DROP COLUMN {}", table_sql(self, table)?, ident(self, "column", column)?)]
            }
            Change::RenameColumn { .. } => return Err(refuse("cannot rename a column")),
            Change::AlterColumn { .. } => return Err(refuse("restates a column to alter it, and could lose an option of it")),
            Change::SetPrimaryKey { .. } => return Err(refuse("fixes a primary key when the table is made")),
            Change::CreateIndex { table, index } => vec![format!(
                "CREATE {}INDEX {} ON {} ({})",
                if index.unique { "UNIQUE " } else { "" },
                self.index_name(table, &index.name, !self.postgres)?,
                table_sql(self, table)?,
                index_columns(self, index)?
            )],
            Change::DropIndex { table, name } => vec![format!("DROP INDEX {}", self.index_name(table, name, true)?)],
            Change::AddForeignKey { table, foreign_key } => {
                if foreign_key.on_update.is_some_and(|action| action != super::FkAction::NoAction) {
                    return Err(refuse("has no ON UPDATE action for a foreign key"));
                }
                let mut key = foreign_key.clone();
                key.on_update = None;
                vec![format!("ALTER TABLE {} ADD {}", table_sql(self, table)?, named_fk(self, &key, false)?)]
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

    fn google() -> &'static dyn DdlDialect {
        dialect_of(ConnectionKind::Spanner, Some(SqlDialect::SPANNER)).unwrap()
    }

    fn postgres() -> &'static dyn DdlDialect {
        dialect_of(ConnectionKind::Spanner, Some(SqlDialect::SPANNER_POSTGRES)).unwrap()
    }

    fn column(name: &str, data_type: &str, nullable: bool) -> ColumnSpec {
        ColumnSpec { name: name.into(), data_type: data_type.into(), nullable, ..ColumnSpec::default() }
    }

    fn sql(d: &dyn DdlDialect, change: Change) -> String {
        d.statements(&change, &[]).unwrap_or_else(|error| panic!("{error}")).join(";\n")
    }

    fn refused(d: &dyn DdlDialect, change: Change) -> String {
        d.statements(&change, &[]).expect_err("is refused").to_string()
    }

    #[test]
    fn a_table_has_its_key_after_the_columns_in_googlesql_and_inside_them_in_postgresql() {
        let table = TableId::new(Some(""), "Orders");
        let mut note = column("Note", "STRING(MAX)", true);
        note.default = Some("it's \\ \"a\"\nline 🙂".into());
        let create = Change::CreateTable { table, columns: vec![column("Id", "INT64", false), note], primary_key: vec!["Id".into()], comment: None };
        assert_eq!(sql(google(), create), "CREATE TABLE `Orders` (\n  `Id` INT64 NOT NULL,\n  `Note` STRING(MAX) DEFAULT ('it\\'s \\\\ \"a\"\\nline 🙂')\n) PRIMARY KEY (`Id`)");
        let mut note = column("note", "text", true);
        note.default = Some("it's \\".into());
        let create = Change::CreateTable { table: TableId::new(Some("app"), "orders"), columns: vec![column("id", "bigint", false), note], primary_key: vec!["id".into()], comment: None };
        assert_eq!(sql(postgres(), create), "CREATE TABLE \"app\".\"orders\" (\n  \"id\" bigint NOT NULL,\n  \"note\" text DEFAULT 'it''s \\',\n  PRIMARY KEY (\"id\")\n)");
        let keyless = Change::CreateTable { table: TableId::new(None, "t"), columns: vec![column("a", "INT64", true)], primary_key: vec![], comment: None };
        assert!(refused(google(), keyless).contains("primary key"));
    }

    #[test]
    fn objects_are_changed_as_each_dialect_can() {
        let named = TableId::new(Some("s"), "t");
        let default = TableId::new(Some(""), "t");
        assert_eq!(sql(google(), Change::DropTable { table: default.clone(), cascade: false }), "DROP TABLE `t`");
        assert_eq!(sql(google(), Change::RenameTable { table: named.clone(), to: "u".into() }), "ALTER TABLE `s`.`t` RENAME TO `s`.`u`");
        assert_eq!(sql(postgres(), Change::RenameTable { table: TableId::new(Some("public"), "t"), to: "u".into() }), "ALTER TABLE \"public\".\"t\" RENAME TO \"u\"");
        assert!(refused(postgres(), Change::RenameTable { table: named.clone(), to: "u".into() }).contains("public"));
        assert_eq!(sql(google(), Change::TruncateTable { table: default.clone(), restart_identity: false, cascade: false }), "DELETE FROM `t` WHERE true");
        let index = IndexSpec { name: "ix".into(), columns: vec!["a".into()], unique: true };
        assert_eq!(sql(google(), Change::CreateIndex { table: named.clone(), index: index.clone() }), "CREATE UNIQUE INDEX `s`.`ix` ON `s`.`t` (`a`)");
        assert_eq!(sql(postgres(), Change::CreateIndex { table: named.clone(), index }), "CREATE UNIQUE INDEX \"ix\" ON \"s\".\"t\" (\"a\")");
        assert_eq!(sql(postgres(), Change::DropIndex { table: named.clone(), name: "ix".into() }), "DROP INDEX \"s\".\"ix\"");
        assert_eq!(sql(google(), Change::AddColumn { table: default.clone(), column: column("c", "BOOL", true) }), "ALTER TABLE `t` ADD COLUMN `c` BOOL");
        for change in [
            Change::AlterColumn { table: default.clone(), from: column("c", "INT64", true), to: column("c", "NUMERIC", true) },
            Change::RenameColumn { table: default.clone(), from: "a".into(), to: "b".into() },
            Change::RenameView { table: default.clone(), to: "w".into(), materialized: false },
            Change::SetPrimaryKey { table: default.clone(), columns: vec!["a".into()], previous: None },
        ] {
            assert!(refused(google(), change.clone()).contains("SQL tab"), "{change:?}");
        }
        assert!(!google().capabilities().alter_column && !google().transactional());
        // The kind alone answers GoogleSQL's; a mode or a dialect picks the database's own.
        assert_eq!(dialect_for(ConnectionKind::Spanner).unwrap().quoting(), SqlDialect::SPANNER);
        assert_eq!(dialect_in_mode(ConnectionKind::Spanner, "postgresql").unwrap().quoting(), SqlDialect::SPANNER_POSTGRES);
        assert_eq!(dialect_in_mode(ConnectionKind::Spanner, "googlesql").unwrap().quoting(), SqlDialect::SPANNER);
    }
}
