//! The name dialog of Rename (table, view, materialized view) and of New schema / New database:
//! one official `Input`, validated against the dialect and the names the navigator has loaded,
//! then the review dialog. Enter and the primary button both go to the review; Escape, Cancel and
//! a click outside dismiss without touching anything.

use std::collections::HashSet;

use gpui::{Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;

use super::super::structure_edit::apply::TableOrigin;
use super::super::*;
use super::{object_table, ObjectKind};
use crate::sql_ddl::{checked_name, dialect_for, Change, DdlDialect, NamespaceKind};

/// What the name is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NameFlow {
    Rename(ObjectKind),
    Namespace(NamespaceKind),
    /// Rename a schema or a database.
    RenameNamespace(NamespaceKind),
    RenameColumn,
}

impl NameFlow {
    fn title(self) -> String {
        match self {
            Self::Rename(kind) => format!("Rename {}", kind.noun()),
            Self::Namespace(kind) => format!("New {}", kind.noun()),
            Self::RenameNamespace(_) | Self::RenameColumn => t!("menu.rename_title", what = self.noun_text()).into_owned(),
        }
    }

    /// What the name is of: "table", "schema".
    fn noun(self) -> &'static str {
        match self {
            Self::Rename(kind) => kind.noun(),
            Self::Namespace(kind) | Self::RenameNamespace(kind) => kind.noun(),
            Self::RenameColumn => "column",
        }
    }

    /// [`Self::noun`] in the language of the app.
    fn noun_text(self) -> &'static str {
        match self {
            Self::Namespace(NamespaceKind::Schema) | Self::RenameNamespace(NamespaceKind::Schema) => tstatic!("ddl.schema"),
            Self::Namespace(NamespaceKind::Database) | Self::RenameNamespace(NamespaceKind::Database) => tstatic!("ddl.database"),
            Self::RenameColumn => tstatic!("ddl.column"),
            other => other.noun(),
        }
    }

    /// The name replaces one the object has: it must differ from it.
    fn is_rename(self) -> bool {
        !matches!(self, Self::Namespace(_))
    }
}

/// Why `name` cannot be the name: the dialect's own checks, then the current name and the names
/// the namespace already holds.
pub(super) fn check_new_name(
    dialect: &dyn DdlDialect,
    flow: NameFlow,
    current: &str,
    taken: &HashSet<String>,
    name: &str,
) -> Result<(), String> {
    checked_name(dialect, flow.noun(), name).map_err(|error| error.to_string())?;
    if flow.is_rename() && name == current {
        return Err(t!("menu.name_is_current").into_owned());
    }
    if taken.contains(name) {
        return Err(match flow {
            NameFlow::Rename(_) => t!("menu.name_exists_table_or_view", name = name).into_owned(),
            NameFlow::Namespace(_) | NameFlow::RenameNamespace(_) | NameFlow::RenameColumn => t!("menu.name_exists", what = flow.noun_text(), name = name).into_owned(),
        });
    }
    Ok(())
}

/// The database the session of a `kind` connection saved with `uri` is in, as the session reads the address: the path, else
/// `dbname=` of the query (PostgreSQL connects to `postgres` when the address names none), the same reading a native tool
/// gets; SQL Server's driver reads the path only. `None`: the address names none (or the kind has no such database).
pub(in crate::app) fn session_database(kind: crate::connections::ConnectionKind, uri: &str) -> Option<String> {
    use crate::connections::ConnectionKind::{Mariadb, Mssql, Mysql, Postgres};
    match kind {
        Postgres | Mysql | Mariadb => {
            let uri = crate::connections::with_default_postgres_database(uri.to_owned());
            engine_connect::tool_endpoint::ToolEndpoint::parse(kind, &uri).ok().map(|endpoint| endpoint.database).filter(|database| !database.is_empty())
        }
        Mssql => {
            let url = url::Url::parse(uri).ok()?;
            let segment = url.path_segments()?.next().filter(|segment| !segment.is_empty())?;
            Some(percent_encoding::percent_decode_str(segment).decode_utf8_lossy().into_owned())
        }
        _ => None,
    }
}

struct NameDialog {
    root: WeakEntity<AppRoot>,
    flow: NameFlow,
    origin: TableOrigin,
    /// The name being replaced (a rename); empty for a new namespace.
    current: String,
    /// Why the rename cannot be asked at all (the database the connection is in).
    blocked: Option<String>,
    dialect: &'static dyn DdlDialect,
    taken: HashSet<String>,
    input: gpui::Entity<InputState>,
    error: Option<String>,
    _subscription: Subscription,
}

impl NameDialog {
    /// Checks the name and, when it is good, replaces this dialog with the review of the change.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.input.read(cx).value().to_string();
        let current = self.current.clone();
        if let Some(message) = self.blocked.clone() {
            self.error = Some(message);
            return cx.notify();
        }
        if let Err(message) = check_new_name(self.dialog_dialect(), self.flow, &current, &self.taken, &name) {
            self.error = Some(message);
            return cx.notify();
        }
        let flow = self.flow;
        let origin = self.origin.clone();
        // This dialog goes before the review opens: one dialog at a time.
        window.close_dialog(cx);
        let _ = self.root.update(cx, |root, cx| {
            root.open_object_review(
                origin,
                move |context, origin| {
                    vec![match flow {
                        NameFlow::Rename(ObjectKind::Table) => Change::RenameTable { table: object_table(context, origin), to: name },
                        NameFlow::Rename(kind) => Change::RenameView {
                            table: object_table(context, origin),
                            to: name,
                            materialized: kind == ObjectKind::MaterializedView,
                        },
                        NameFlow::Namespace(kind) => Change::CreateNamespace { kind, name },
                        NameFlow::RenameNamespace(kind) => Change::RenameNamespace { kind, name: current, to: name },
                        NameFlow::RenameColumn => Change::RenameColumn { table: object_table(context, origin), from: current, to: name },
                    }]
                },
                window,
                cx,
            )
        });
    }

    fn dialog_dialect(&self) -> &dyn DdlDialect {
        self.dialect
    }
}

impl Render for NameDialog {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let prompt = match self.flow {
            NameFlow::Rename(kind) => format!("New name for the {} {}", kind.noun(), self.origin.object),
            NameFlow::Namespace(kind) => format!("Name of the new {}", kind.noun()),
            NameFlow::RenameNamespace(_) | NameFlow::RenameColumn => t!("menu.rename_prompt", what = self.flow.noun_text(), name = self.current).into_owned(),
        };
        // What the user should know before typing: a database in use cannot be renamed.
        let blocked = self.blocked.clone();
        let hint = (self.flow == NameFlow::RenameNamespace(NamespaceKind::Database)).then(|| t!("menu.rename_database_note").into_owned());
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(12.0)).child(prompt))
            .child(div().debug_selector(|| "object-name-input".into()).child(Input::new(&self.input)))
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div().debug_selector(|| "object-name-error".into()).text_size(px(11.0)).text_color(theme::danger()).child(error),
                )
            })
            .when_some(blocked, |this, message| {
                this.child(div().debug_selector(|| "object-name-blocked".into()).text_size(px(11.0)).text_color(theme::danger()).child(message))
            })
            .when_some(hint, |this, hint| this.child(div().debug_selector(|| "object-name-hint".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(hint)))
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(match self.flow {
                NameFlow::Rename(_) | NameFlow::RenameNamespace(_) | NameFlow::RenameColumn => {
                    "Queries, views and code that use the old name break. The SQL is shown next, and nothing runs until you apply it."
                }
                NameFlow::Namespace(_) => "The SQL is shown next, and nothing runs until you apply it.",
            }))
    }
}

impl AppRoot {
    /// `current` is the name a rename replaces (the object's, the namespace's, the column's).
    pub(super) fn open_name_dialog(&mut self, flow: NameFlow, current: String, origin: TableOrigin, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialect) = self
            .saved_connections
            .iter()
            .find(|saved| saved.matches_id(&origin.connection))
            .and_then(|saved| dialect_for(saved.kind))
        else {
            self.sidebar.notice = Some("This connection has no SQL structure to change.".to_owned());
            return cx.notify();
        };
        let taken = match flow {
            NameFlow::Rename(_) => self.loaded_object_names(&origin),
            NameFlow::Namespace(kind) | NameFlow::RenameNamespace(kind) => self.loaded_namespace_names(&origin, kind),
            NameFlow::RenameColumn => self.loaded_column_names(&origin),
        };
        let blocked = (flow == NameFlow::RenameNamespace(NamespaceKind::Database) && self.session_is_in_database(&origin.connection, &current))
            .then(|| t!("menu.rename_database_connected", name = current).into_owned());
        let initial = if flow.is_rename() { current.clone() } else { String::new() };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial).placeholder(match flow {
            NameFlow::Rename(_) | NameFlow::RenameColumn => "New name",
            NameFlow::Namespace(kind) | NameFlow::RenameNamespace(kind) => if kind == NamespaceKind::Schema { "Schema name" } else { "Database name" },
        }));
        let focus_input = input.clone();
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| {
            // Enter reaches the dialog's own `on_ok` below; only edits are observed here.
            let subscription = cx.subscribe(&input, |this: &mut NameDialog, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    cx.notify();
                }
            });
            NameDialog { root, flow, origin, current, blocked, dialect, taken, input, error: None, _subscription: subscription }
        });
        let title = flow.title();
        window.open_dialog(cx, move |dialog, _, _| {
            let (submit_view, enter_view) = (view.clone(), view.clone());
            dialog
                .title(title.clone())
                .w(px(440.0))
                .child(view.clone())
                // Enter goes to the review; the dialog closes itself only once the name is good.
                .on_ok(move |_, window, cx| {
                    enter_view.update(cx, |this, cx| this.submit(window, cx));
                    false
                })
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("object-name-cancel")
                                .label(t!("common.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "object-name-cancel".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("object-name-submit")
                                .label(t!("menu.review_sql"))
                                .compact()
                                .primary()
                                .debug_selector(|| "object-name-submit".into())
                                .on_click(move |_, window, cx| {
                                    submit_view.update(cx, |this, cx| this.submit(window, cx));
                                }),
                        ),
                )
        });
        // Opening a dialog moves focus to the dialog itself; the field takes it back so typing and
        // Enter work at once.
        focus_input.update(cx, |state, cx| state.focus(window, cx));
    }

    /// The columns the navigator lists for the table of `origin` (empty when its Columns folder was never opened).
    fn loaded_column_names(&self, origin: &TableOrigin) -> HashSet<String> {
        let folder = NavigatorNodeId::TableFolder {
            connection: origin.connection.clone(),
            database: origin.database.clone(),
            schema: origin.schema.clone(),
            object: origin.object.clone(),
            folder: crate::navigator::TableFolder::Columns,
        };
        self.navigator
            .loaded_children(&folder)
            .into_iter()
            .flatten()
            .filter_map(|child| match child {
                NavigatorNodeId::Column { column, .. } => Some(column.clone()),
                _ => None,
            })
            .collect()
    }

    /// The database the session of `connection` is in (see [`session_database`]); `None` when it names none.
    pub(in crate::app) fn connection_database(&self, connection: &str) -> Option<String> {
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection))?;
        session_database(saved.kind, &saved.uri)
    }

    /// PostgreSQL and SQL Server refuse to rename or drop a database a session is connected to, and the connection's own
    /// session is one: whether `name` is the database it is in.
    pub(in crate::app) fn session_is_in_database(&self, connection: &str, name: &str) -> bool {
        let refuses = self
            .saved_connections
            .iter()
            .find(|saved| saved.matches_id(connection))
            .is_some_and(|saved| matches!(saved.kind, crate::connections::ConnectionKind::Postgres | crate::connections::ConnectionKind::Mssql));
        refuses && self.connection_database(connection).as_deref() == Some(name)
    }

    /// The schemas (PostgreSQL) or databases the navigator has loaded where a new one would go.
    fn loaded_namespace_names(&self, origin: &TableOrigin, kind: NamespaceKind) -> HashSet<String> {
        let parent = match kind {
            NamespaceKind::Schema => NavigatorNodeId::Database { connection: origin.connection.clone(), database: origin.database.clone() },
            NamespaceKind::Database => NavigatorNodeId::Connection { connection: origin.connection.clone() },
        };
        self.navigator
            .loaded_children(&parent)
            .into_iter()
            .flatten()
            .filter_map(|child| match child {
                NavigatorNodeId::Schema { schema, .. } => Some(schema.clone()),
                NavigatorNodeId::Database { database, .. } => Some(database.clone()),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::ConnectionKind;

    fn check(kind: ConnectionKind, flow: NameFlow, current: &str, taken: &[&str], name: &str) -> Result<(), String> {
        let taken: HashSet<String> = taken.iter().map(|name| (*name).to_owned()).collect();
        check_new_name(dialect_for(kind).unwrap(), flow, current, &taken, name)
    }

    #[test]
    fn a_rename_is_refused_for_the_current_name_a_taken_one_and_a_name_that_is_not_one() {
        let rename = NameFlow::Rename(ObjectKind::Table);
        let pg = ConnectionKind::Postgres;
        assert_eq!(check(pg, rename, "items", &["items", "other"], "things"), Ok(()));
        assert_eq!(check(pg, rename, "items", &[], "items").unwrap_err(), "That is the current name.");
        assert_eq!(check(pg, rename, "items", &["other"], "other").unwrap_err(), "A table or view named \"other\" exists already.");
        for name in ["", "   ", " x", "x ", "a\nb", "a\0b"] {
            assert!(check(pg, rename, "items", &[], name).is_err(), "{name:?}");
        }
        assert!(check(pg, rename, "items", &[], &"x".repeat(64)).unwrap_err().contains("longer than the 63 bytes"));
        // Quotes, backticks and semicolons are names: they are quoted, not refused.
        assert_eq!(check(pg, rename, "items", &[], "we\"ird`;name"), Ok(()));
    }

    #[test]
    fn renaming_a_namespace_or_a_column_is_checked_against_its_own_current_name_and_siblings() {
        let pg = ConnectionKind::Postgres;
        let schema = NameFlow::RenameNamespace(NamespaceKind::Schema);
        assert_eq!(check(pg, schema, "public", &["public", "audit"], "reports"), Ok(()));
        assert_eq!(check(pg, schema, "public", &["public"], "public").unwrap_err(), "That is the current name.");
        assert_eq!(check(pg, schema, "public", &["public", "audit"], "audit").unwrap_err(), "A schema named \"audit\" exists already.");
        let database = NameFlow::RenameNamespace(NamespaceKind::Database);
        assert_eq!(check(pg, database, "shop", &["shop", "crm"], "crm").unwrap_err(), "A database named \"crm\" exists already.");
        assert!(check(pg, database, "shop", &[], &"d".repeat(64)).is_err(), "the 63-byte limit of a PostgreSQL name");
        let column = NameFlow::RenameColumn;
        assert_eq!(check(ConnectionKind::Mysql, column, "qty", &["id", "qty"], "amount"), Ok(()));
        assert_eq!(check(ConnectionKind::Mysql, column, "qty", &["id", "qty"], "qty").unwrap_err(), "That is the current name.");
        assert_eq!(check(ConnectionKind::Mysql, column, "qty", &["id", "qty"], "id").unwrap_err(), "A column named \"id\" exists already.");
        assert!(check(ConnectionKind::Mysql, column, "qty", &[], "a\nb").is_err());
        assert_eq!(column.noun(), "column");
    }

    #[test]
    fn a_new_namespace_name_is_checked_against_the_namespaces_the_navigator_holds() {
        let schema = NameFlow::Namespace(NamespaceKind::Schema);
        assert_eq!(check(ConnectionKind::Postgres, schema, "", &["public"], "reports"), Ok(()));
        assert_eq!(
            check(ConnectionKind::Postgres, schema, "", &["public"], "public").unwrap_err(),
            "A schema named \"public\" exists already."
        );
        let database = NameFlow::Namespace(NamespaceKind::Database);
        assert!(check(ConnectionKind::Mysql, database, "", &[], &"d".repeat(65)).is_err());
        // A namespace may be named like the (empty) current name: only a rename compares with it.
        assert_eq!(check(ConnectionKind::Mysql, database, "", &[], "shop"), Ok(()));
    }
}
