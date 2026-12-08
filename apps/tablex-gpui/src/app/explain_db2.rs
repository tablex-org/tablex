//! Explain on Db2: where its `EXPLAIN_*` tables are.
//!
//! Db2 writes a plan into explain tables and `engine_plan` reads it back from them, so the statement it builds names the schema
//! they are in. `EXPLAIN` itself looks in the schema of the connected user first and in `SYSTOOLS` second; this does the same, once
//! per connection, on a session of its own (never the editor's: a manual transaction of the tab must not see it):
//!
//! * the user's own tables, or else the shared ones in `SYSTOOLS`, are used as they are;
//! * with neither, the user is asked before anything is created: **Create** runs
//!   `CALL SYSPROC.SYSINSTALLOBJECTS('EXPLAIN', 'C', NULL, '<user>')`, which makes the tables in the user's own schema (no server
//!   setting changes, no other schema is touched), and the Explain goes on. The server's own message is shown when it refuses
//!   (the privilege to create tables in the schema is missing).
//!
//! What is found is kept until the connection is released, so only the first Explain of a connection pays for the look.

use gpui::{Context, Window};

use super::*;
use crate::sql_account::catalog::{ReadError, TextRows};
use engine_plan::{ExplainMode, DB2_DEFAULT_TABLES};

/// The explain tables an Explain writes and reads (the rest of the set it fills is made with them).
const EXPLAIN_TABLES: [&str; 7] = [
    "EXPLAIN_INSTANCE",
    "EXPLAIN_STATEMENT",
    "EXPLAIN_OPERATOR",
    "EXPLAIN_STREAM",
    "EXPLAIN_OBJECT",
    "EXPLAIN_PREDICATE",
    "EXPLAIN_ARGUMENT",
];

/// Where the explain tables of a connection are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Db2Tables {
    /// In this schema (the user's own, or `SYSTOOLS`).
    Found(String),
    /// Nowhere: they would be made in the schema of this user.
    Missing(String),
}

fn names() -> String {
    EXPLAIN_TABLES.iter().map(|name| format!("'{name}'")).collect::<Vec<_>>().join(", ")
}

/// One row: the connected user, how many of the tables it has in its own schema, and how many `SYSTOOLS` has.
pub(super) fn probe_sql() -> String {
    let names = names();
    format!(
        "SELECT SESSION_USER, \
         (SELECT COUNT(*) FROM SYSCAT.TABLES WHERE TABSCHEMA = SESSION_USER AND TABNAME IN ({names})), \
         (SELECT COUNT(*) FROM SYSCAT.TABLES WHERE TABSCHEMA = '{DB2_DEFAULT_TABLES}' AND TABNAME IN ({names})) \
         FROM SYSIBM.SYSDUMMY1"
    )
}

/// The answer of [`probe_sql`]: a complete set in the user's own schema first, the shared one second.
pub(super) fn tables_from_probe(rows: &TextRows) -> Result<Db2Tables, ReadError> {
    let cell = |index: usize| rows.first().and_then(|row| row.get(index)).and_then(|cell| cell.as_deref()).map(str::trim);
    let (Some(user), Some(own), Some(shared)) = (cell(0), cell(1), cell(2)) else {
        return Err(ReadError::Malformed("the explain tables query answered no row".to_owned()));
    };
    let complete = |count: &str| count.parse::<usize>().is_ok_and(|count| count >= EXPLAIN_TABLES.len());
    Ok(if complete(own) {
        Db2Tables::Found(user.to_owned())
    } else if complete(shared) {
        Db2Tables::Found(DB2_DEFAULT_TABLES.to_owned())
    } else {
        Db2Tables::Missing(user.to_owned())
    })
}

/// Makes the explain tables in `user`'s own schema.
pub(super) fn create_sql(user: &str) -> String {
    format!("CALL SYSPROC.SYSINSTALLOBJECTS('EXPLAIN', 'C', CAST(NULL AS VARCHAR(128)), '{}')", user.replace('\'', "''"))
}

impl AppRoot {
    /// The schema of the explain tables of `tab_id`'s connection, once it is known (`None`: not asked yet, or not Db2).
    pub(super) fn db2_explain_tables_of(&self, tab_id: u64) -> Option<&str> {
        let connection = &self.workspace.tab(tab_id)?.connection_id;
        self.db2_explain_tables.get(connection).map(String::as_str)
    }

    /// The connection is going: what was found about its explain tables goes with it.
    pub(super) fn forget_db2_explain_tables(&mut self, connection: &str) {
        self.db2_explain_tables.remove(connection);
    }

    /// Looks for the explain tables of the tab's connection and then explains `sql`. A look that fails says why, in the tab.
    pub(super) fn find_db2_explain_tables(&mut self, tab_id: u64, mode: ExplainMode, sql: String, cx: &mut Context<Self>) {
        let Some(connection) = self.workspace.tab(tab_id).map(|tab| tab.connection_id.clone()) else { return };
        let source = match self.table_stats_source(&connection, None) {
            Ok(source) => source,
            Err(message) => return self.refuse_statement(tab_id, &sql, message, cx),
        };
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || -> Result<Db2Tables, ReadError> {
                let mut session = source.open()?;
                tables_from_probe(&session.rows(&probe_sql())?)
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let found = work.await;
            let _ = this.update(cx, |this, cx| match found {
                Ok(Db2Tables::Found(schema)) => {
                    this.db2_explain_tables.insert(connection, schema);
                    this.explain_bound(tab_id, mode, sql, cx);
                }
                Ok(Db2Tables::Missing(user)) => this.ask_to_create_db2_explain_tables(tab_id, mode, sql, user, cx),
                Err(error) => this.refuse_statement(tab_id, &sql, error.to_string(), cx),
            });
        })
        .detach();
    }

    /// No explain tables: says so and what would be made, and waits for the user's yes.
    fn ask_to_create_db2_explain_tables(&mut self, tab_id: u64, mode: ExplainMode, sql: String, user: String, cx: &mut Context<Self>) {
        let Some(connection) = self.workspace.tab(tab_id).map(|tab| tab.connection_id.clone()) else { return };
        if let Some(message) = self.read_only_connection_message(&connection, tstatic!("explain.creating_the_explain_tables_is")) {
            return self.refuse_statement(tab_id, &sql, message, cx);
        }
        let Some(window) = self.driver_runtime.window else {
            return self.refuse_statement(tab_id, &sql, t!("app_text.could_not_ask_for_confirmation_no").into(), cx);
        };
        let root = cx.entity().downgrade();
        // The window cannot be updated while this entity is: open the dialog once the current update has finished.
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                let _ = root.update(cx, |this, cx| this.open_create_db2_explain_tables(tab_id, mode, sql, user, window, cx));
            });
        });
    }

    fn open_create_db2_explain_tables(&mut self, tab_id: u64, mode: ExplainMode, sql: String, user: String, window: &mut Window, cx: &mut Context<Self>) {
        let root = cx.entity().downgrade();
        let statement = create_sql(&user);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let root = root.clone();
            let (sql, user, statement) = (sql.clone(), user.clone(), statement.clone());
            let shown = statement.clone();
            dialog
                .width(px(520.0))
                .title(t!("explain.create_the_explain_tables"))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(div().debug_selector(|| "db2-explain-tables-why".into()).child(t!("explain.db2_keeps_a_plan_in_explain_tables", user = user).into_owned()))
                        .child(
                            div()
                                .debug_selector(|| "db2-explain-tables-statement".into())
                                .text_size(px(12.0))
                                .text_color(theme::text_muted())
                                .child(shown),
                        ),
                )
                .button_props(gpui_component::dialog::DialogButtonProps::default().ok_text(t!("explain.create")))
                .confirm()
                .footer(
                    gpui_component::dialog::DialogFooter::new()
                        .child(div().debug_selector(|| "db2-explain-tables-cancel".into()).child(
                            gpui_component::dialog::DialogClose::new().trigger(|button| button.label(t!("app_text.cancel"))),
                        ))
                        .child(div().debug_selector(|| "db2-explain-tables-create".into()).child(
                            gpui_component::dialog::DialogAction::new().child(Button::new("db2-explain-tables-create").label(t!("explain.create")).primary()),
                        )),
                )
                .on_ok(move |_, _, cx| {
                    let (sql, user, statement) = (sql.clone(), user.clone(), statement.clone());
                    let _ = root.update(cx, |this, cx| this.create_db2_explain_tables(tab_id, mode, sql, user, statement, cx));
                    true
                })
        });
        cx.notify();
    }

    /// Runs the confirmed statement, then explains `sql`; a refusal of the server is the tab's error.
    fn create_db2_explain_tables(&mut self, tab_id: u64, mode: ExplainMode, sql: String, user: String, statement: String, cx: &mut Context<Self>) {
        let Some(connection) = self.workspace.tab(tab_id).map(|tab| tab.connection_id.clone()) else { return };
        let source = match self.table_stats_source(&connection, None) {
            Ok(source) => source,
            Err(message) => return self.refuse_statement(tab_id, &sql, message, cx),
        };
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || -> Result<(), ReadError> {
                let mut session = source.open()?;
                session.rows(&statement).map(drop)
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let created = work.await;
            let _ = this.update(cx, |this, cx| match created {
                Ok(()) => {
                    this.db2_explain_tables.insert(connection, user);
                    this.explain_bound(tab_id, mode, sql, cx);
                }
                Err(error) => this.refuse_statement(tab_id, &sql, error.to_string(), cx),
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(user: &str, own: &str, shared: &str) -> TextRows {
        vec![vec![Some(user.into()), Some(own.into()), Some(shared.into())]]
    }

    #[test]
    fn the_users_own_tables_come_first_then_the_shared_ones_and_else_they_are_missing() {
        assert_eq!(tables_from_probe(&row("DB2INST1", "7", "7")), Ok(Db2Tables::Found("DB2INST1".into())));
        assert_eq!(tables_from_probe(&row("DB2INST1", "0", "7")), Ok(Db2Tables::Found("SYSTOOLS".into())));
        assert_eq!(tables_from_probe(&row("DB2INST1", "0", "0")), Ok(Db2Tables::Missing("DB2INST1".into())));
        // A set that is not whole cannot explain: it counts as missing.
        assert_eq!(tables_from_probe(&row("APP", "3", "6")), Ok(Db2Tables::Missing("APP".into())));
        assert!(matches!(tables_from_probe(&vec![]), Err(ReadError::Malformed(_))));
    }

    #[test]
    fn the_probe_and_the_creation_name_the_tables_and_quote_the_user() {
        let probe = probe_sql();
        assert!(probe.contains("TABSCHEMA = SESSION_USER") && probe.contains("TABSCHEMA = 'SYSTOOLS'"), "{probe}");
        assert!(probe.contains("'EXPLAIN_OPERATOR'") && probe.contains("'EXPLAIN_PREDICATE'"), "{probe}");
        assert_eq!(create_sql("APP"), "CALL SYSPROC.SYSINSTALLOBJECTS('EXPLAIN', 'C', CAST(NULL AS VARCHAR(128)), 'APP')");
        assert!(create_sql("O'NEIL").ends_with("'O''NEIL')"));
    }
}
