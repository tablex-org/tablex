// Included by `postgres.rs`: the catalog of a server whose `pg_catalog` is partial (Materialize, QuestDB), read from
// `information_schema` alone (the `information-schema-catalog` quirk of a connection preset).
//
// What it gives is what every such server has: schemas, tables and views, and their columns. There are no keys, foreign keys,
// indexes, triggers or privilege checks to read, so those lists are empty and the editing keys come from nowhere (a table is
// read-only here, or edited by a key the user declares in the app). The statements carry their names as string literals and take
// no parameter, no `LIMIT`/`OFFSET` and no cast: the server answers whatever it can and the rows are ordered, filtered and paged
// here (a catalog is small).

/// `value` as a SQL string literal (standard conforming strings: only the quote is doubled).
fn simple_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The `pg_class.relkind` letter a `information_schema.tables.table_type` stands for.
fn simple_relkind(table_type: &str) -> &'static str {
    let upper = table_type.to_ascii_uppercase();
    if upper.contains("MATERIALIZED") {
        "m"
    } else if upper.contains("VIEW") {
        "v"
    } else {
        "r"
    }
}

/// An ordinal position: an `integer` on PostgreSQL-like servers, a `bigint` on some others.
fn simple_ordinal(row: &tokio_postgres::Row, index: usize) -> Result<i32, String> {
    row.try_get::<_, i32>(index)
        .or_else(|_| row.try_get::<_, i64>(index).map(|value| value as i32))
        .map_err(|error| format!("cannot read catalog column {index}: {error}"))
}

impl PostgresConn {
    /// The schemas of the database, without the system ones. A server without `information_schema.schemata` (QuestDB) has the
    /// schemas its tables are in.
    pub(crate) async fn simple_schemas(&self, db: &str) -> Result<Vec<String>, String> {
        let client = self.client_for_database(db).await?;
        let rows = match client.query("SELECT schema_name FROM information_schema.schemata", &[]).await {
            Ok(rows) => rows,
            Err(error) if error.as_db_error().is_some() => client
                .query("SELECT table_schema FROM information_schema.tables", &[])
                .await
                .map_err(|error| postgres_error_detail(&error))?,
            Err(error) => return Err(postgres_error_detail(&error)),
        };
        let mut names: Vec<String> = rows
            .iter()
            .map(|row| catalog_cell(row, 0))
            .collect::<Result<_, String>>()?;
        names.retain(|name| name != "information_schema" && !name.starts_with("pg_"));
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// The tables and views of a schema as `(name, relkind)`, tables first, each in name order.
    pub(crate) async fn simple_objects(
        &self,
        db: &str,
        schema: &str,
    ) -> Result<Vec<(String, &'static str)>, String> {
        let rows = self
            .client_for_database(db)
            .await?
            .query(
                &format!(
                    "SELECT table_name, table_type FROM information_schema.tables WHERE table_schema = {}",
                    simple_literal(schema)
                ),
                &[],
            )
            .await
            .map_err(|error| postgres_error_detail(&error))?;
        let mut objects: Vec<(String, &'static str)> = rows
            .iter()
            .map(|row| {
                let name: String = catalog_cell(row, 0)?;
                let table_type: String = catalog_cell(row, 1)?;
                Ok((name, simple_relkind(&table_type)))
            })
            .collect::<Result<_, String>>()?;
        objects.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        Ok(objects)
    }

    /// The columns of the tables and views of a schema (of one `table` when given) as `(table, ordinal, column)`, in table name
    /// (binary) then ordinal order.
    pub(crate) async fn simple_columns(
        &self,
        db: &str,
        schema: &str,
        table: Option<&str>,
    ) -> Result<Vec<(String, i32, SqlColumn)>, String> {
        let mut sql = format!(
            "SELECT table_name, ordinal_position, column_name, data_type, is_nullable, column_default \
             FROM information_schema.columns WHERE table_schema = {}",
            simple_literal(schema)
        );
        if let Some(table) = table {
            sql.push_str(&format!(" AND table_name = {}", simple_literal(table)));
        }
        let rows = self
            .client_for_database(db)
            .await?
            .query(&sql, &[])
            .await
            .map_err(|error| postgres_error_detail(&error))?;
        let mut columns: Vec<(String, i32, SqlColumn)> = rows
            .iter()
            .map(|row| {
                let nullable: String = catalog_cell(row, 4)?;
                let default: Option<String> = catalog_cell(row, 5)?;
                Ok((
                    catalog_cell(row, 0)?,
                    simple_ordinal(row, 1)?,
                    SqlColumn {
                        name: catalog_cell(row, 2)?,
                        data_type: catalog_cell(row, 3)?,
                        nullable: nullable.eq_ignore_ascii_case("YES"),
                        primary_key: false,
                        default_expression: default.filter(|text| !text.is_empty()),
                        is_generated: Some(false),
                        auto_increment: Some(false),
                        comment: None,
                    },
                ))
            })
            .collect::<Result<_, String>>()?;
        columns.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        Ok(columns)
    }

    /// The properties of one table or view: its columns and a `CREATE` of them (a view's text is read when the server keeps it).
    /// Keys, foreign keys, indexes and triggers are not read: they are empty.
    pub(crate) async fn simple_table_properties(
        &self,
        db: &str,
        schema: &str,
        table: &str,
    ) -> Result<SqlTableProperties, String> {
        let objects = self.simple_objects(db, schema).await?;
        let Some((_, relkind)) = objects.iter().find(|(name, _)| name == table) else {
            return Err(format!("{TABLE_NOT_FOUND_PREFIX}{schema}.{table}"));
        };
        let columns: Vec<SqlColumn> = self
            .simple_columns(db, schema, Some(table))
            .await?
            .into_iter()
            .map(|(_, _, column)| column)
            .collect();
        let ddl = if *relkind == "r" {
            build_postgres_table_ddl(schema, table, &columns, &[], &[], &[], &[], None, &[])
        } else {
            // The text of the view, when the server has `information_schema.views` and keeps it.
            let definition = match self.client_for_database(db).await?
                .query(
                    &format!(
                        "SELECT view_definition FROM information_schema.views WHERE table_schema = {} AND table_name = {}",
                        simple_literal(schema),
                        simple_literal(table)
                    ),
                    &[],
                )
                .await
            {
                Ok(rows) => rows.first().and_then(|row| row.try_get::<_, Option<String>>(0).ok().flatten()),
                Err(_) => None,
            };
            build_postgres_view_ddl(schema, table, *relkind == "m", definition.as_deref().unwrap_or_default(), &[], None)
        };
        Ok(SqlTableProperties {
            columns,
            constraints: Vec::new(),
            foreign_keys: Vec::new(),
            indexes: Vec::new(),
            references: Vec::new(),
            triggers: Vec::new(),
            ddl,
        })
    }
}

/// One page of `objects` for the navigator: only the `relkind` when given, only the names that contain `filter` (a literal,
/// case-insensitive substring), `limit` of them after `offset`.
fn simple_objects_page(
    objects: Vec<(String, &'static str)>,
    filter: Option<&str>,
    relkind: Option<&str>,
    offset: usize,
    limit: usize,
) -> Vec<(SqlObject, Option<String>)> {
    let filter = filter.filter(|filter| !filter.is_empty()).map(str::to_lowercase);
    objects
        .into_iter()
        .filter(|(name, kind)| {
            relkind.is_none_or(|wanted| wanted == *kind)
                && filter.as_ref().is_none_or(|filter| name.to_lowercase().contains(filter.as_str()))
        })
        .skip(offset)
        .take(limit)
        .filter_map(|(name, kind)| {
            SqlObjectKind::from_postgres_relkind(kind).map(|kind| (SqlObject { name, kind }, None))
        })
        .collect()
}

/// The columns after the cursor `(table, ordinal)` (the first when `None`), `limit` of them.
fn simple_columns_page(
    columns: Vec<(String, i32, SqlColumn)>,
    after: Option<(&str, i32)>,
    limit: usize,
) -> Vec<(String, i32, SqlColumn)> {
    columns
        .into_iter()
        .filter(|(table, ordinal, _)| {
            after.is_none_or(|(after_table, after_ordinal)| {
                (table.as_str(), *ordinal) > (after_table, after_ordinal)
            })
        })
        .take(limit)
        .collect()
}

#[cfg(test)]
mod simple_tests {
    use super::*;

    fn column(name: &str) -> SqlColumn {
        SqlColumn {
            name: name.into(),
            data_type: "integer".into(),
            nullable: true,
            primary_key: false,
            default_expression: None,
            is_generated: Some(false),
            auto_increment: Some(false),
            comment: None,
        }
    }

    #[test]
    fn names_are_literals_and_table_types_are_relkinds() {
        assert_eq!(simple_literal("o'brien"), "'o''brien'");
        assert_eq!(simple_relkind("BASE TABLE"), "r");
        assert_eq!(simple_relkind("VIEW"), "v");
        assert_eq!(simple_relkind("MATERIALIZED VIEW"), "m");
        assert_eq!(simple_relkind("SOURCE"), "r");
    }

    #[test]
    fn the_objects_are_filtered_by_kind_and_name_and_paged_after_the_offset() {
        let objects = vec![("a_tbl".to_owned(), "r"), ("Big".to_owned(), "r"), ("z_tbl".to_owned(), "r"), ("v1".to_owned(), "v"), ("mv".to_owned(), "m")];
        let names = |page: Vec<(SqlObject, Option<String>)>| page.into_iter().map(|(object, _)| object.name).collect::<Vec<_>>();
        assert_eq!(names(simple_objects_page(objects.clone(), None, None, 0, 10)), ["a_tbl", "Big", "z_tbl", "v1", "mv"]);
        assert_eq!(names(simple_objects_page(objects.clone(), None, Some("m"), 0, 10)), ["mv"]);
        assert_eq!(names(simple_objects_page(objects.clone(), Some("TBL"), None, 0, 10)), ["a_tbl", "z_tbl"]);
        assert_eq!(names(simple_objects_page(objects.clone(), None, None, 1, 2)), ["Big", "z_tbl"]);
        // A `_` of the filter is a letter, not a wildcard.
        assert!(simple_objects_page(objects, Some("a%"), None, 0, 10).is_empty());
    }

    #[test]
    fn the_columns_continue_after_the_cursor_in_table_then_ordinal_order() {
        let columns = vec![
            ("a".to_owned(), 0, column("x")),
            ("a".to_owned(), 1, column("y")),
            ("b".to_owned(), 0, column("z")),
        ];
        let names = |page: Vec<(String, i32, SqlColumn)>| page.into_iter().map(|(_, _, column)| column.name).collect::<Vec<_>>();
        assert_eq!(names(simple_columns_page(columns.clone(), None, 2)), ["x", "y"]);
        assert_eq!(names(simple_columns_page(columns.clone(), Some(("a", 0)), 5)), ["y", "z"]);
        assert_eq!(names(simple_columns_page(columns, Some(("b", 0)), 5)), Vec::<String>::new());
    }
}
