//! The partition actions of the object menu (PostgreSQL, MySQL, MariaDB): Detach, Attach, Create, Drop, Truncate, Add and Detach to
//! Table. Each is a reviewed change of the structure editor, like every object action: the ones that need typed text (a table and a
//! bound, a name and values) go through the small dialog below first, then the review dialog shows the SQL.

use gpui::{Subscription, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;

use super::super::structure_edit::apply::TableOrigin;
use super::super::*;
use super::{object_table, ObjectMenuItem};
use crate::connections::ConnectionKind;
use crate::partitions::PartitionRow;
use crate::sql_ddl::{checked_name, dialect_for, Change, DdlDialect, PartitionChange, TableId};

/// What the dialog asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    /// PostgreSQL: a table, and the bound it takes as a partition.
    Attach,
    /// PostgreSQL: the name of a new partition, and its bound.
    Create,
    /// MySQL, MariaDB: the name of a new partition, and its values.
    Add,
    /// MariaDB: the name of the table the partition becomes.
    Convert,
}

impl Flow {
    fn title(self) -> String {
        let label = match self {
            Self::Attach => t!("ddl.attach_partition"),
            Self::Create => t!("ddl.create_partition"),
            Self::Add => t!("ddl.add_partition"),
            Self::Convert => t!("ddl.convert_partition"),
        };
        label.trim_end_matches('\u{2026}').to_owned()
    }

    fn has_second(self) -> bool {
        self != Self::Convert
    }

    fn first_prompt(self) -> String {
        let prompt = match self {
            Self::Attach => t!("ddl.partition_table_prompt"),
            Self::Create | Self::Add => t!("ddl.partition_name_prompt"),
            Self::Convert => t!("ddl.partition_new_table_prompt"),
        };
        prompt.into_owned()
    }

    fn second_prompt(self, kind: ConnectionKind) -> String {
        if kind == ConnectionKind::Postgres { t!("ddl.partition_bound_prompt") } else { t!("ddl.partition_values_prompt") }.into_owned()
    }

    fn second_placeholder(kind: ConnectionKind) -> &'static str {
        if kind == ConnectionKind::Postgres {
            "FROM ('2024-01-01') TO ('2025-01-01')"
        } else {
            "LESS THAN (2025)"
        }
    }
}

/// The table `name` (`schema.table` or just `table`) of the namespace of `origin`, as a change names it.
fn named_table(context: &super::super::structure_edit::EditContext, origin: &TableOrigin, name: &str) -> TableId {
    let (schema, table) = match name.split_once('.') {
        Some((schema, table)) => (schema, table),
        None => (origin.schema.as_str(), name),
    };
    context.scope.table_id(&origin.database, Some(schema).filter(|schema| !schema.is_empty()), table)
}

/// The own table of a PostgreSQL partition, as a change names it.
fn partition_table(context: &super::super::structure_edit::EditContext, origin: &TableOrigin, row: &PartitionRow) -> TableId {
    let schema = Some(row.schema.as_str()).filter(|schema| !schema.is_empty()).unwrap_or(origin.schema.as_str());
    context.scope.table_id(&origin.database, Some(schema).filter(|schema| !schema.is_empty()), &row.name)
}

struct PartitionDialog {
    root: WeakEntity<AppRoot>,
    flow: Flow,
    kind: ConnectionKind,
    /// The table the partitions belong to (`object`).
    origin: TableOrigin,
    /// The partition a Convert is about.
    partition: String,
    dialect: &'static dyn DdlDialect,
    first: gpui::Entity<InputState>,
    second: Option<gpui::Entity<InputState>>,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl PartitionDialog {
    /// Checks the text and, when it is good, replaces this dialog with the review of the change.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = self.first.read(cx).value().trim().to_owned();
        let second = self.second.as_ref().map(|input| input.read(cx).value().trim().to_owned()).unwrap_or_default();
        let noun = if self.flow == Flow::Add || self.flow == Flow::Create { "partition" } else { "table" };
        let named = if self.flow == Flow::Add { first.as_str() } else { first.rsplit_once('.').map_or(first.as_str(), |(_, table)| table) };
        if let Err(error) = checked_name(self.dialect, noun, named) {
            self.error = Some(error.to_string());
            return cx.notify();
        }
        if self.flow.has_second() && second.is_empty() {
            self.error = Some(t!("ddl.partition_bound_required").into_owned());
            return cx.notify();
        }
        // The bound is one expression: a text the dialect refuses is refused here, where it was typed, not in the review.
        let trial = |name: &str| TableId { schema: None, name: name.to_owned() };
        let (parent, child) = (trial(&self.origin.object), trial(named));
        let change = match self.flow {
            Flow::Attach => PartitionChange::Attach { parent, child, bound: second.clone() },
            Flow::Create => PartitionChange::Create { parent, child, bound: second.clone() },
            Flow::Add => PartitionChange::Add { table: parent, partition: first.clone(), values: second.clone() },
            Flow::Convert => PartitionChange::Convert { table: parent, partition: self.partition.clone(), to: child },
        };
        if let Err(error) = self.dialect.statements(&Change::Partition(change), &[]) {
            self.error = Some(error.to_string());
            return cx.notify();
        }
        let (flow, origin, partition) = (self.flow, self.origin.clone(), self.partition.clone());
        // This dialog goes before the review opens: one dialog at a time.
        window.close_dialog(cx);
        let _ = self.root.update(cx, |root, cx| {
            root.open_object_review(
                origin,
                move |context, origin| {
                    let parent = object_table(context, origin);
                    vec![Change::Partition(match flow {
                        Flow::Attach => PartitionChange::Attach { parent, child: named_table(context, origin, &first), bound: second },
                        Flow::Create => PartitionChange::Create { parent, child: named_table(context, origin, &first), bound: second },
                        Flow::Add => PartitionChange::Add { table: parent, partition: first, values: second },
                        Flow::Convert => PartitionChange::Convert { table: parent, partition, to: named_table(context, origin, &first) },
                    })]
                },
                window,
                cx,
            )
        });
    }
}

impl Render for PartitionDialog {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().text_size(px(12.0)).child(self.flow.first_prompt()))
            .child(div().debug_selector(|| "partition-first-input".into()).child(Input::new(&self.first)))
            .when_some(self.second.as_ref(), |this, second| {
                this.child(div().text_size(px(12.0)).child(self.flow.second_prompt(self.kind)))
                    .child(div().debug_selector(|| "partition-second-input".into()).child(Input::new(second)))
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(div().debug_selector(|| "partition-error".into()).text_size(px(11.0)).text_color(theme::danger()).child(error))
            })
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("ddl.partition_dialog_note")))
    }
}

impl AppRoot {
    /// A partition entry of the object menu was chosen on the row `id`; `origin` is the table the partitions belong to.
    pub(in crate::app) fn run_partition_item(&mut self, item: ObjectMenuItem, id: &NavigatorNodeId, origin: TableOrigin, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = self.saved_connections.iter().find(|saved| saved.matches_id(&origin.connection)).map(|saved| saved.kind) else { return };
        let row = self.partition_row(id);
        match item {
            ObjectMenuItem::DetachPartition => {
                let Some(row) = row else { return };
                self.open_object_review(
                    origin,
                    move |context, origin| {
                        vec![Change::Partition(PartitionChange::Detach {
                            parent: object_table(context, origin),
                            child: partition_table(context, origin, &row),
                            concurrently: false,
                        })]
                    },
                    window,
                    cx,
                );
            }
            // A PostgreSQL partition is a table: dropping it is dropping a table.
            ObjectMenuItem::DropPartition if kind == ConnectionKind::Postgres => {
                let Some(row) = row else { return };
                let schema = if row.schema.is_empty() { origin.schema.clone() } else { row.schema.clone() };
                let child = TableOrigin { schema, object: row.name.clone(), ..origin };
                self.open_object_review(child, |context, origin| vec![Change::DropTable { table: object_table(context, origin), cascade: false }], window, cx);
            }
            ObjectMenuItem::DropPartition | ObjectMenuItem::TruncatePartition => {
                let Some(row) = row else { return };
                let truncate = item == ObjectMenuItem::TruncatePartition;
                self.open_object_review(
                    origin,
                    move |context, origin| {
                        let (table, partition) = (object_table(context, origin), row.name.clone());
                        vec![Change::Partition(if truncate { PartitionChange::Truncate { table, partition } } else { PartitionChange::Drop { table, partition } })]
                    },
                    window,
                    cx,
                );
            }
            ObjectMenuItem::AttachPartition => self.open_partition_dialog(Flow::Attach, String::new(), origin, kind, window, cx),
            ObjectMenuItem::CreatePartition => self.open_partition_dialog(Flow::Create, String::new(), origin, kind, window, cx),
            ObjectMenuItem::AddPartition => self.open_partition_dialog(Flow::Add, String::new(), origin, kind, window, cx),
            ObjectMenuItem::ConvertPartition => {
                let Some(row) = row else { return };
                self.open_partition_dialog(Flow::Convert, row.name.clone(), origin, kind, window, cx);
            }
            _ => {}
        }
    }

    fn open_partition_dialog(&mut self, flow: Flow, partition: String, origin: TableOrigin, kind: ConnectionKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialect) = dialect_for(kind) else { return };
        let first = cx.new(|cx| InputState::new(window, cx));
        let second = flow.has_second().then(|| cx.new(|cx| InputState::new(window, cx).placeholder(Flow::second_placeholder(kind))));
        let focus_first = first.clone();
        let root = cx.entity().downgrade();
        let view = cx.new(|cx| {
            // Enter reaches the dialog's own `on_ok` below; only edits are observed here.
            let clear = |this: &mut PartitionDialog, _: gpui::Entity<InputState>, event: &InputEvent, cx: &mut Context<PartitionDialog>| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    cx.notify();
                }
            };
            let mut subscriptions = vec![cx.subscribe(&first, clear)];
            subscriptions.extend(second.iter().map(|input| cx.subscribe(input, clear)));
            PartitionDialog { root, flow, kind, origin, partition, dialect, first, second, error: None, _subscriptions: subscriptions }
        });
        let title = flow.title();
        window.open_dialog(cx, move |dialog, _, _| {
            let (submit_view, enter_view) = (view.clone(), view.clone());
            dialog
                .title(title.clone())
                .w(px(480.0))
                .child(view.clone())
                .on_ok(move |_, window, cx| {
                    enter_view.update(cx, |this, cx| this.submit(window, cx));
                    false
                })
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("partition-cancel")
                                .label(t!("common.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "partition-cancel".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("partition-submit")
                                .label(t!("menu.review_sql"))
                                .compact()
                                .primary()
                                .debug_selector(|| "partition-submit".into())
                                .on_click(move |_, window, cx| {
                                    submit_view.update(cx, |this, cx| this.submit(window, cx));
                                }),
                        ),
                )
        });
        focus_first.update(cx, |state, cx| state.focus(window, cx));
    }
}
