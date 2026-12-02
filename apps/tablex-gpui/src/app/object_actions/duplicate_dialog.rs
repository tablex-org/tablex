//! "Duplicate Table…": the dialog that asks for the copy's name (default `<name>_copy`, unique in the namespace) and whether to copy
//! the rows (off), then the review dialog every other object action ends in. The table is described first (the same `describe_object`
//! the Properties view reads), off the UI thread; the typed changes come from `sql_ddl::duplicate`, which writes the structure with the
//! model Schema Compare uses for a table the target lacks. Nothing runs until the review is applied.

use std::collections::HashSet;
use std::sync::Arc;

use engine_driver_api::sql::TableProperties;
use gpui::{Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;

use super::super::structure_edit::apply::TableOrigin;
use super::super::*;
use super::name_dialog::{check_new_name, NameFlow};
use super::{object_table, ObjectKind};
use crate::properties_model::PropertiesKey;
use crate::sql_ddl::compare::qualifier_of;
use crate::sql_ddl::duplicate::duplicate_table;
use crate::sql_ddl::{dialect_for, DdlDialect};

/// How many of the things a copy leaves out the dialog lists before it says "and n more".
const NOTES_SHOWN: usize = 3;

/// `name_copy`, else `name_copy2`, `name_copy3`, ...: the first that is not in `taken`.
pub(super) fn default_copy_name(name: &str, taken: &HashSet<String>) -> String {
    let first = format!("{name}_copy");
    if !taken.contains(&first) {
        return first;
    }
    (2..).map(|n| format!("{name}_copy{n}")).find(|candidate| !taken.contains(candidate)).unwrap_or(first)
}

struct DuplicateDialog {
    root: WeakEntity<AppRoot>,
    origin: TableOrigin,
    dialect: &'static dyn DdlDialect,
    properties: Arc<TableProperties>,
    taken: HashSet<String>,
    input: gpui::Entity<InputState>,
    copy_rows: bool,
    /// What the copy leaves out, one line each (the same for any name).
    notes: Vec<String>,
    error: Option<String>,
    _subscription: Subscription,
}

impl DuplicateDialog {
    /// Checks the name and, when it is good, replaces this dialog with the review of the copy.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.input.read(cx).value().to_string();
        if let Err(message) = check_new_name(self.dialect, NameFlow::Rename(ObjectKind::Table), "", &self.taken, &name) {
            self.error = Some(message);
            return cx.notify();
        }
        let (origin, properties, copy_rows) = (self.origin.clone(), Arc::clone(&self.properties), self.copy_rows);
        window.close_dialog(cx);
        let _ = self.root.update(cx, |root, cx| {
            let namespace = root
                .saved_connections
                .iter()
                .find(|saved| saved.matches_id(&origin.connection))
                .and_then(|saved| qualifier_of(saved.kind, &origin.database, &origin.schema));
            root.open_object_review(
                origin,
                move |context, origin| {
                    let from = object_table(context, origin);
                    let to = object_table(context, &TableOrigin { object: name, ..origin.clone() });
                    duplicate_table(&*context.dialect(), &properties, namespace.as_deref(), &from, &to, copy_rows).changes
                },
                window,
                cx,
            )
        });
    }
}

impl Render for DuplicateDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hidden = self.notes.len().saturating_sub(NOTES_SHOWN);
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(12.0)).child(t!("menu.duplicate_prompt", name = self.origin.object)))
            .child(div().debug_selector(|| "object-name-input".into()).child(Input::new(&self.input)))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().debug_selector(|| "object-name-error".into()).text_size(px(11.0)).text_color(theme::danger()).child(error))
            })
            .child(
                div().self_start().debug_selector(|| "duplicate-copy-rows".into()).child(
                    Checkbox::new("duplicate-copy-rows-box").label(ts!("menu.duplicate_copy_rows")).checked(self.copy_rows).on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.copy_rows = *checked;
                        cx.notify();
                    })),
                ),
            )
            .when(!self.notes.is_empty(), |this| {
                this.child(
                    div()
                        .debug_selector(|| "duplicate-notes".into())
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .child(t!("menu.duplicate_not_copied"))
                        .children(self.notes.iter().take(NOTES_SHOWN).map(|note| div().child(note.clone())))
                        .when(hidden > 0, |this| this.child(div().child(t!("menu.duplicate_more", count = hidden)))),
                )
            })
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("menu.duplicate_hint")))
    }
}

impl AppRoot {
    /// "Duplicate Table…" on the table `origin` names: describes it, then asks for the copy's name.
    pub(in crate::app) fn open_duplicate_table(&mut self, origin: TableOrigin, cx: &mut Context<Self>) {
        let key = PropertiesKey {
            connection: origin.connection.clone(),
            database: origin.database.clone(),
            schema: origin.schema.clone(),
            object: origin.object.clone(),
            session: self.driver_runtime.connection_ids.get(&origin.connection).copied().unwrap_or(0),
        };
        self.describe_table(key, cx, move |this, described, cx| match described {
            Ok(properties) => {
                let root = cx.entity().downgrade();
                if !this.with_ui_window(cx, move |window, cx| {
                    let _ = root.update(cx, |root, cx| root.show_duplicate_dialog(origin, properties, window, cx));
                }) {
                    this.sidebar.notice = Some(t!("menu.duplicate_no_window").into_owned());
                    cx.notify();
                }
            }
            Err(error) => {
                let message = t!("menu.duplicate_describe_failed", error = error).into_owned();
                this.report_error(Area::Navigator, Some(&origin.connection), message.clone());
                this.sidebar.notice = Some(message);
                cx.notify();
            }
        });
    }

    fn show_duplicate_dialog(&mut self, origin: TableOrigin, properties: TableProperties, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialect) = self.saved_connections.iter().find(|saved| saved.matches_id(&origin.connection)).and_then(|saved| dialect_for(saved.kind)) else {
            self.sidebar.notice = Some("This connection has no SQL structure to change.".to_owned());
            return cx.notify();
        };
        let taken = self.loaded_object_names(&origin);
        let notes = {
            // What a copy leaves out does not depend on its name: ask once, and say it of the table that is copied.
            let namespace = self.saved_connections.iter().find(|saved| saved.matches_id(&origin.connection)).and_then(|saved| qualifier_of(saved.kind, &origin.database, &origin.schema));
            let table = crate::sql_ddl::TableId { schema: namespace.clone(), name: origin.object.clone() };
            crate::sql_ddl::compare::copy_table_changes(dialect, &properties, namespace.as_deref(), &table).1
        };
        let initial = default_copy_name(&origin.object, &taken);
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial).placeholder(t!("menu.duplicate_placeholder")));
        let focus_input = input.clone();
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| {
            let subscription = cx.subscribe(&input, |this: &mut DuplicateDialog, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    cx.notify();
                }
            });
            DuplicateDialog { root, origin, dialect, properties: Arc::new(properties), taken, input, copy_rows: false, notes, error: None, _subscription: subscription }
        });
        window.open_dialog(cx, move |dialog, _, _| {
            let (submit_view, enter_view) = (view.clone(), view.clone());
            dialog
                .title(t!("menu.duplicate_title"))
                .w(px(460.0))
                .child(view.clone())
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
        focus_input.update(cx, |state, cx| state.focus(window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn the_default_name_is_the_first_free_copy_name() {
        assert_eq!(default_copy_name("orders", &taken(&["orders"])), "orders_copy");
        assert_eq!(default_copy_name("orders", &taken(&["orders", "orders_copy"])), "orders_copy2");
        assert_eq!(default_copy_name("orders", &taken(&["orders", "orders_copy", "orders_copy2"])), "orders_copy3");
    }
}
