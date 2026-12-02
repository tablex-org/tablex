//! The Extensions folder of a PostgreSQL schema: the extensions installed in it (`pg_extension`), each with its version beside the
//! name. A listing for reading: the rows have no source to open and no action but Copy Name.
//!
//! The driver's catalog has no kind for them, so the folder is read the way the table estimates are: one statement, on a session of
//! its own (never a SQL tab's), off the UI thread, when the folder is first opened (and again on a Refresh). Nothing is read for a
//! folder nobody expands.

use super::*;
use crate::connections::ConnectionKind;
use crate::sql_account::catalog::TextRows;
use crate::sql_ddl::{dialect_for, literal};

/// The statement that lists the extensions installed in `schema`; `None` for a kind that has none.
pub(super) fn extensions_sql(kind: ConnectionKind, schema: &str) -> Option<String> {
    let dialect = dialect_for(kind).filter(|_| kind == ConnectionKind::Postgres)?;
    Some(format!(
        "SELECT e.extname, e.extversion FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace WHERE n.nspname = {} ORDER BY e.extname",
        literal(dialect, schema)
    ))
}

/// The rows of the folder `parent` (a schema's Extensions group) from the answer of [`extensions_sql`].
pub(super) fn extension_children(connection: &str, database: &str, schema: &str, rows: &TextRows) -> Vec<navigator::LoadedChild> {
    rows.iter()
        .filter_map(|row| {
            let name = row.first()?.as_deref()?;
            let version = row.get(1).and_then(|version| version.as_deref()).unwrap_or_default();
            Some(navigator::extension_child(connection, database, schema, name, version))
        })
        .collect()
}

impl AppRoot {
    /// Loads the Extensions folder `request` asks for. `false`: `request` is not one.
    pub(super) fn dispatch_extensions_load(&mut self, request: &LoadRequest, generation: u64, cx: &mut Context<Self>) -> bool {
        let LoadRequest::Objects { connection, database, schema, group: ObjectGroup::Extensions } = request else { return false };
        let Some(kind) = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).map(|saved| saved.kind) else { return false };
        let Some(sql) = extensions_sql(kind, schema) else {
            self.apply_navigator_load(request, generation, Ok(Vec::new()), cx);
            return true;
        };
        let source = match self.table_stats_source(connection, Some(database.clone())) {
            Ok(source) => source,
            Err(error) => {
                self.apply_navigator_load(request, generation, Err(error), cx);
                return true;
            }
        };
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || -> Result<TextRows, String> {
                let mut session = source.open().map_err(|error| error.to_string())?;
                session.rows(&sql).map_err(|error| error.to_string())
            })
            .await
        });
        let (request, connection, database, schema) = (request.clone(), connection.clone(), database.clone(), schema.clone());
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                let children = result.map(|rows| extension_children(&connection, &database, &schema, &rows));
                this.apply_navigator_load(&request, generation, children, cx);
                cx.notify();
            });
        })
        .detach();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_postgresql_lists_extensions_and_the_schema_is_a_literal() {
        let sql = extensions_sql(ConnectionKind::Postgres, "we'ird").unwrap();
        assert!(sql.contains("pg_extension") && sql.contains("n.nspname = 'we''ird'") && sql.ends_with("ORDER BY e.extname"), "{sql}");
        for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb, ConnectionKind::Sqlite, ConnectionKind::Duckdb, ConnectionKind::Clickhouse, ConnectionKind::Mssql] {
            assert!(extensions_sql(kind, "public").is_none(), "{kind:?}");
        }
    }
}
