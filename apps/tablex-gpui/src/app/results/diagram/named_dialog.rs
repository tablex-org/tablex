//! The dialogs of named diagrams: the name of a new or renamed one (one official `Input`; Enter and
//! the primary button both submit, Escape, Cancel and a click outside dismiss), and the list of a
//! connection's diagrams with Open, Rename, Duplicate and Delete.

use gpui::{Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;

use super::named::check_name;
use super::store::Home;
use crate::app::*;

/// What the name dialog is for.
#[derive(Debug, Clone)]
pub(in crate::app) enum NameFor {
    /// A new diagram of `connection`; `home`: where its new tables go; `tables`: what it starts with.
    New { connection: String, home: Option<Home>, tables: Vec<super::model::TableRef> },
    /// The diagram `id`.
    Rename { id: String },
}

struct NameDialog {
    root: WeakEntity<AppRoot>,
    target: NameFor,
    input: gpui::Entity<InputState>,
    error: Option<String>,
    _subscription: Subscription,
}

impl NameDialog {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.input.read(cx).value().to_string();
        let Some(root) = self.root.upgrade() else { return };
        let target = self.target.clone();
        let checked = root.update(cx, |root, _| {
            let (connection, except) = match &target {
                NameFor::New { connection, .. } => (connection.clone(), None),
                NameFor::Rename { id } => (root.diagram.named.get(id).map(|diagram| diagram.connection.clone()).unwrap_or_default(), Some(id.clone())),
            };
            check_name(&name, root.diagram.named.of(&connection).map(|diagram| (diagram.id.as_str(), diagram.name.as_str())), except.as_deref())
        });
        if let Err(message) = checked {
            self.error = Some(message);
            return cx.notify();
        }
        window.close_dialog(cx);
        root.update(cx, |root, cx| match target {
            NameFor::New { connection, home, tables } => {
                let id = root.create_named_diagram(&connection, &name, home, cx);
                if !tables.is_empty() {
                    root.add_to_named_diagram(&id, &tables, cx);
                }
            }
            NameFor::Rename { id } => root.rename_named_diagram(&id, &name, cx),
        });
    }
}

impl Render for NameDialog {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(12.0)).child(match self.target {
                NameFor::New { .. } => t!("diagram.name_new_prompt"),
                NameFor::Rename { .. } => t!("diagram.name_rename_prompt"),
            }))
            .child(div().debug_selector(|| "diagram-name-input".into()).child(Input::new(&self.input)))
            .when_some(self.error.clone(), |this, error| {
                this.child(div().debug_selector(|| "diagram-name-error".into()).text_size(px(11.0)).text_color(theme::danger()).child(error))
            })
    }
}

impl AppRoot {
    /// "New Diagram…" and "Rename": asks for the name.
    pub(in crate::app) fn open_diagram_name_dialog(&mut self, target: NameFor, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
        let (initial, title) = match &target {
            NameFor::New { connection, .. } => {
                let taken = self.diagram.named.of(connection).map(|diagram| diagram.name.as_str());
                (super::store::unique_name(&t!("diagram.default_name"), taken), t!("diagram.new_title"))
            }
            NameFor::Rename { id } => (self.diagram.named.get(id).map(|diagram| diagram.name.clone()).unwrap_or_default(), t!("diagram.rename_title")),
        };
        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial).placeholder(t!("diagram.name_placeholder")));
        let focus_input = input.clone();
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| {
            let subscription = cx.subscribe(&input, |this: &mut NameDialog, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    cx.notify();
                }
            });
            NameDialog { root, target, input, error: None, _subscription: subscription }
        });
        window.open_dialog(cx, move |dialog, _, _| {
            let (submit_view, enter_view) = (view.clone(), view.clone());
            dialog
                .title(title.clone())
                .w(px(420.0))
                .child(view.clone())
                .on_ok(move |_, window, cx| {
                    enter_view.update(cx, |this, cx| this.submit(window, cx));
                    false
                })
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("diagram-name-cancel")
                                .label(t!("common.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "diagram-name-cancel".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("diagram-name-submit")
                                .label(t!("diagram.name_ok"))
                                .compact()
                                .primary()
                                .debug_selector(|| "diagram-name-submit".into())
                                .on_click(move |_, window, cx| {
                                    submit_view.update(cx, |this, cx| this.submit(window, cx));
                                }),
                        ),
                )
        });
        focus_input.update(cx, |state, cx| state.focus(window, cx));
    }
}

/// The list of the diagrams of one connection.
struct DiagramsDialog {
    root: WeakEntity<AppRoot>,
    connection: String,
    /// The diagram whose Delete was clicked once (a second click deletes).
    confirm_delete: Option<String>,
    _observe: Subscription,
}

impl DiagramsDialog {
    fn act(&mut self, id: String, action: Row, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.root.upgrade() else { return };
        match action {
            Row::Open => {
                window.close_dialog(cx);
                root.update(cx, |root, cx| {
                    root.open_named_diagram(&id, cx);
                });
            }
            Row::Rename => root.update(cx, |root, cx| root.open_diagram_name_dialog(NameFor::Rename { id }, window, cx)),
            Row::Duplicate => {
                root.update(cx, |root, cx| root.duplicate_named_diagram(&id, cx));
            }
            Row::Delete if self.confirm_delete.as_deref() == Some(id.as_str()) => {
                self.confirm_delete = None;
                root.update(cx, |root, cx| root.delete_named_diagram(&id, cx));
            }
            Row::Delete => self.confirm_delete = Some(id),
        }
        cx.notify();
    }
}

#[derive(Clone, Copy)]
enum Row {
    Open,
    Rename,
    Duplicate,
    Delete,
}

impl Render for DiagramsDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let diagrams = self.root.upgrade().map(|root| root.read(cx).named_diagrams_of(&self.connection)).unwrap_or_default();
        let confirm = self.confirm_delete.clone();
        let rows = diagrams.iter().enumerate().map(|(index, diagram)| {
            let button = |label: String, row: Row, selector: &'static str| {
                let id = diagram.id.clone();
                Button::new((selector, index))
                    .label(label)
                    .compact()
                    .ghost()
                    .debug_selector(move || format!("{selector}-{index}"))
                    .on_click(cx.listener(move |this, _, window, cx| this.act(id.clone(), row, window, cx)))
            };
            let deleting = confirm.as_deref() == Some(diagram.id.as_str());
            div()
                .debug_selector(move || format!("diagrams-row-{index}"))
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(6.0))
                .py(px(3.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.0))
                        .child(diagram.name.clone()),
                )
                .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(if diagram.members.len() == 1 { t!("diagram.table_count_one").into_owned() } else { t!("diagram.table_count_many", count = diagram.members.len()).into_owned() }))
                .child(button(t!("diagram.open").into_owned(), Row::Open, "diagrams-open"))
                .child(button(t!("diagram.rename").into_owned(), Row::Rename, "diagrams-rename"))
                .child(button(t!("diagram.duplicate").into_owned(), Row::Duplicate, "diagrams-duplicate"))
                .child(button(if deleting { t!("diagram.delete_confirm").into_owned() } else { t!("diagram.delete").into_owned() }, Row::Delete, "diagrams-delete"))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .id("diagrams-list")
                    .max_h(px(320.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows)
                    .when(diagrams.is_empty(), |this| {
                        this.child(div().debug_selector(|| "diagrams-empty".into()).p(px(8.0)).text_size(px(12.0)).text_color(theme::text_muted()).child(t!("diagram.none_yet")))
                    }),
            )
    }
}

impl AppRoot {
    /// "Open Diagram…": the diagrams of `connection`.
    pub(in crate::app) fn open_diagrams_dialog(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
        }
        let root_entity = cx.entity();
        let root = root_entity.downgrade();
        let connection = connection.to_owned();
        let new_for = connection.clone();
        let view = cx.new(|cx| DiagramsDialog {
            root,
            connection,
            confirm_delete: None,
            _observe: cx.observe(&root_entity, |_, _, cx| cx.notify()),
        });
        let new_root = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let (new_root, new_for) = (new_root.clone(), new_for.clone());
            dialog
                .title(t!("diagram.list_title"))
                .w(px(560.0))
                .child(view.clone())
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("diagrams-new")
                                .label(t!("diagram.new_diagram"))
                                .compact()
                                .debug_selector(|| "diagrams-new".into())
                                .on_click(move |_, window, cx| {
                                    let (root, connection) = (new_root.clone(), new_for.clone());
                                    let _ = root.update(cx, |root, cx| root.open_diagram_name_dialog(NameFor::New { connection, home: None, tables: Vec::new() }, window, cx));
                                }),
                        )
                        .child(
                            Button::new("diagrams-close")
                                .label(t!("common.close"))
                                .compact()
                                .primary()
                                .debug_selector(|| "diagrams-close".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                )
        });
    }
}
