//! Where an editor tab runs: the connection and database at the left of a SQL editor's header (and of a Redis or Kafka console's),
//! and the menus that change them. A tab opened with no connection picks one here.

use gpui::{px, AnyElement, Context, InteractiveElement as _, IntoElement as _, ParentElement as _, Styled as _};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{Icon, IconName, Sizable as _};

use super::AppRoot;
use crate::connections::{ConnectionKind, SavedConnection};
use crate::navigator::NavigatorNodeId;
use crate::theme;

/// Which editor a connection opens. A tab moves between connections of one of these; an empty one may become any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditorFamily {
    Sql,
    Mongo,
    Redis,
}

/// The editor of `kind`; `None`: it has none.
pub(super) fn editor_family(kind: ConnectionKind) -> Option<EditorFamily> {
    match kind {
        ConnectionKind::Mongodb => Some(EditorFamily::Mongo),
        ConnectionKind::Redis => Some(EditorFamily::Redis),
        ConnectionKind::Nats => None,
        ConnectionKind::Postgres
        | ConnectionKind::Sqlite
        | ConnectionKind::Duckdb
        | ConnectionKind::Clickhouse
        | ConnectionKind::Mysql
        | ConnectionKind::Mariadb
        | ConnectionKind::Mssql
        | ConnectionKind::Oracle
        | ConnectionKind::Db2
        | ConnectionKind::Firebird
        | ConnectionKind::Trino
        | ConnectionKind::Cassandra
        | ConnectionKind::Elasticsearch
        | ConnectionKind::Kafka
        | ConnectionKind::Dynamodb
        | ConnectionKind::Spanner
        | ConnectionKind::Bigquery => Some(EditorFamily::Sql),
    }
}

impl AppRoot {
    fn editor_connection(&self, connection: &str) -> Option<&SavedConnection> {
        self.saved_connections.iter().find(|saved| saved.matches_id(connection) && !saved.disabled && editor_family(saved.kind).is_some())
    }

    /// New Query with nothing chosen in the tree: the connection of the tab in front, in its database, else the only open one.
    pub(super) fn new_query_beside_active_tab(&mut self, cx: &mut Context<Self>) -> bool {
        let active = self.workspace.active_tab().filter(|tab| self.editor_connection(&tab.connection_id).is_some());
        let node = if let Some(tab) = active {
            let connection = tab.connection_id.clone();
            let kind = self.editor_connection(&connection).map(|saved| saved.kind);
            if kind == Some(ConnectionKind::Redis) && !tab.database.is_empty() {
                let database = tab.database.clone();
                let id = self.open_redis_console_tab(&connection, &database);
                self.query_editors.focus_when_made = Some(id);
                self.notify_chrome(cx);
                return true;
            }
            match (tab.database.is_empty(), tab.schema.clone().filter(|schema| !schema.is_empty())) {
                (true, _) => NavigatorNodeId::Connection { connection },
                (false, Some(schema)) if kind != Some(ConnectionKind::Mongodb) => NavigatorNodeId::Schema { connection, database: tab.database.clone(), schema },
                (false, _) => NavigatorNodeId::Database { connection, database: tab.database.clone() },
            }
        } else {
            let mut open = self.saved_connections.iter().filter(|saved| self.sessions.is_connected(&saved.id.to_string()) && self.editor_connection(&saved.id.to_string()).is_some());
            let (Some(only), None) = (open.next(), open.next()) else { return false };
            NavigatorNodeId::Connection { connection: only.id.to_string() }
        };
        self.open_new_query_for_node(&node, cx)
    }

    /// The connections the editor of `tab_id` can run on: open ones first, each by name.
    fn editor_connections(&self, tab_id: u64) -> Vec<(String, String, ConnectionKind, bool)> {
        let family = self.tab_connection_kind(tab_id).and_then(editor_family);
        let mut connections: Vec<_> = self
            .saved_connections
            .iter()
            .filter(|saved| !saved.disabled && editor_family(saved.kind).is_some_and(|offered| family.is_none_or(|family| family == offered)))
            .map(|saved| {
                let id = saved.id.to_string();
                let open = self.sessions.is_connected(&id);
                (id, saved.name.clone(), saved.kind, open)
            })
            .collect();
        connections.sort_by_cached_key(|(_, name, _, open)| (!open, name.to_lowercase()));
        connections
    }

    /// Runs the editor of `tab_id` on `connection` from now on. Its text stays; its result belonged to the old connection and goes.
    pub(super) fn choose_editor_connection(&mut self, tab_id: u64, connection: &str, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id) else { return };
        if tab.connection_id.eq_ignore_ascii_case(connection) {
            return;
        }
        let Some(kind) = self.editor_connection(connection).map(|saved| saved.kind) else { return };
        if editor_family(kind) != Some(EditorFamily::Sql) && self.tab_connection_kind(tab_id).is_none() {
            // Another editor (a MongoDB script, a Redis console): it is opened with the text, in the place of this one.
            let text = tab.sql.clone();
            if !self.open_new_query_for_node(&NavigatorNodeId::Connection { connection: connection.to_owned() }, cx) {
                return;
            }
            if let Some(made) = self.workspace.active_tab_mut().filter(|made| made.id != tab_id && !text.trim().is_empty()) {
                made.sql = text;
            }
            self.close_tab(tab_id, cx);
            return;
        }
        let database = if kind == ConnectionKind::Redis {
            self.editor_connection(connection).map(|saved| super::redis::default_db(&saved.uri)).unwrap_or_default()
        } else {
            String::new()
        };
        self.move_editor(tab_id, connection.to_owned(), database, cx);
    }

    /// Runs the editor of `tab_id` in `database` of its connection from now on.
    pub(super) fn choose_editor_database(&mut self, tab_id: u64, database: String, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id).filter(|tab| tab.database != database) else { return };
        let connection = tab.connection_id.clone();
        self.move_editor(tab_id, connection, database, cx);
    }

    fn move_editor(&mut self, tab_id: u64, connection: String, database: String, cx: &mut Context<Self>) {
        if self.refuse_run_over_staged_changes(tab_id, cx) {
            return;
        }
        // An open transaction lives in the tab's session on the old place: asked about first.
        let again = (connection.clone(), database.clone());
        if self.guard_tabs_deferred(vec![tab_id], t!("editor.consequence_move_editor"), cx, move |this, _, cx| this.move_editor(tab_id, again.0, again.1, cx)) {
            return;
        }
        self.cancel_tab_query(tab_id, cx);
        self.release_driver_page(tab_id);
        self.tab_transaction_closed(tab_id);
        if let Some(tab) = self.workspace.tab_mut(tab_id) {
            tab.connection_id = connection;
            tab.database = database;
            tab.schema = None;
            tab.collection = String::new();
        }
        self.reset_script_result(tab_id);
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.set_structure_columns(Vec::new());
            runtime.structure_error = None;
            runtime.structure_loading = false;
            runtime.plan = None;
            runtime.script = None;
            runtime.context_sql_sort = None;
            runtime.page_tokens.clear();
            runtime.read_note = None;
        }
        self.reset_tab_view(tab_id);
        // The dialect may be another one: the marks and the estimate of the text are made again.
        self.schedule_sql_highlight(tab_id, cx);
        self.schedule_sql_diagnostics(tab_id, cx);
        self.schedule_sql_estimate(tab_id, cx);
        self.notify_chrome(cx);
        cx.notify();
    }

    /// The connection and the database of the editor of `tab_id`, each a menu that changes it.
    pub(super) fn render_editor_target(&self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let Some(tab) = self.workspace.tab(tab_id) else { return gpui::Empty.into_any_element() };
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(&tab.connection_id));
        let caret = || Icon::new(IconName::ChevronDown).size(px(10.0)).text_color(theme::text_faint());
        let text = |text: String| gpui::div().max_w(px(180.0)).overflow_hidden().whitespace_nowrap().text_ellipsis().text_size(px(11.0)).child(text);
        let root = cx.entity().downgrade();
        let connection = Button::new(("editor-connection", tab_id))
            .debug_selector(|| "editor-connection".into())
            .xsmall()
            .compact()
            .tooltip(match saved {
                // The header may have no room for the whole name.
                Some(saved) => format!("{}: {}", t!("editor.choose_connection_tip"), saved.name),
                None => t!("editor.choose_connection_tip").into_owned(),
            });
        let connection = match saved {
            Some(saved) => connection.ghost().child(crate::connection_dialog::database_logo(saved.kind, 12.0)).child(text(saved.name.clone())),
            // A tab that cannot run yet says what it needs.
            None => connection.child(Icon::empty().path("icons/plug.svg").size(px(12.0)).text_color(theme::accent())).child(text(t!("editor.choose_connection").into_owned())),
        }
        .child(caret())
        .dropdown_menu({
            let root = root.clone();
            move |menu, window, cx| {
                let (connections, current) = root
                    .read_with(&*cx, |this, _| (this.editor_connections(tab_id), this.workspace.tab(tab_id).map(|tab| tab.connection_id.clone()).unwrap_or_default()))
                    .unwrap_or_default();
                let mut menu = crate::ui::fit_menu_to_window(menu, window);
                let mut open_before = None;
                for (id, name, kind, open) in connections {
                    // The open connections stand apart from the ones Run would connect first.
                    if open_before == Some(true) && !open {
                        menu = menu.separator();
                    }
                    open_before = Some(open);
                    let root = root.clone();
                    let selector = format!("editor-connection-{name}");
                    menu = menu.item(
                        PopupMenuItem::element(move |_, _| {
                            gpui::div()
                                .debug_selector(|| selector.clone())
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(crate::connection_dialog::database_logo(kind, 14.0))
                                .child(name.clone())
                        })
                        .checked(id.eq_ignore_ascii_case(&current))
                        .on_click(move |_, _, app| {
                            let _ = root.update(app, |this, cx| this.choose_editor_connection(tab_id, &id, cx));
                        }),
                    );
                }
                menu
            }
        });
        let databases = self.navigator.openable_databases(&tab.connection_id).take(2).count();
        let database = saved.filter(|_| databases > 1 || !tab.database.is_empty()).map(|saved| {
            let label = match (tab.database.as_str(), tab.schema.as_deref().filter(|schema| !schema.is_empty() && *schema != tab.database)) {
                ("", _) => t!("editor.default_database").into_owned(),
                (database, _) if saved.kind == ConnectionKind::Redis => format!("db{database}"),
                (database, Some(schema)) => format!("{database} / {schema}"),
                (database, None) => database.to_owned(),
            };
            if databases == 0 {
                return gpui::div().debug_selector(|| "editor-database-name".into()).px(px(4.0)).child(text(label)).into_any_element();
            }
            let current = tab.database.clone();
            Button::new(("editor-database", tab_id))
                .debug_selector(|| "editor-database".into())
                .xsmall()
                .compact()
                .ghost()
                .tooltip(t!("editor.choose_database_tip"))
                .child(Icon::empty().path("icons/database.svg").size(px(12.0)).text_color(theme::text_muted()))
                .child(text(label))
                .child(caret())
                .dropdown_menu(move |menu, window, cx| {
                    let names: Vec<String> = root
                        .read_with(&*cx, |this, _| {
                            this.workspace.tab(tab_id).map(|tab| this.navigator.openable_databases(&tab.connection_id).map(str::to_owned).collect()).unwrap_or_default()
                        })
                        .unwrap_or_default();
                    names.into_iter().fold(crate::ui::fit_menu_to_window(menu, window), |menu, name| {
                        let (root, chosen, selector) = (root.clone(), name.clone(), format!("editor-database-{name}"));
                        menu.item(
                            PopupMenuItem::element({
                                let name = name.clone();
                                move |_, _| gpui::div().debug_selector(|| selector.clone()).child(name.clone())
                            })
                            .checked(name == current)
                            .on_click(move |_, _, app| {
                                let _ = root.update(app, |this, cx| this.choose_editor_database(tab_id, chosen.clone(), cx));
                            }),
                        )
                    })
                })
                .into_any_element()
        });
        gpui::div().flex().min_w_0().overflow_hidden().items_center().gap(px(2.0)).child(connection).children(database).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_with_a_query_editor_in_the_tree_has_a_family() {
        for kind in ConnectionKind::ALL {
            assert_eq!(editor_family(kind).is_some(), kind != ConnectionKind::Nats, "{kind:?}");
        }
    }
}
