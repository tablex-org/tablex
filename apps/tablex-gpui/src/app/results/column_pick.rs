//! The field / column picker of the filter builders (SQL and MongoDB).
//!
//! The official `Combobox` with its search box, over a delegate that also offers what was typed: a
//! MongoDB path (`a.b`) or a column the result does not show (the sample of a collection lacks fields,
//! and a SQL result may be a different table's) is picked from the same list as the known ones, with a
//! row `Use "a.b"` under the matches. The rules keep what they were given, so a typed name is an
//! ordinary item the next time the list is built.

use gpui::{App, SharedString, Task, Window};
use gpui_component::combobox::ComboboxState;
use gpui_component::searchable_list::{SearchableListDelegate, SearchableListItem};
use gpui_component::IndexPath;

use super::super::*;

/// A column in a builder's field list: its name, and under it the comment the column has (searched too).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct ColumnChoice {
    name: String,
    comment: Option<String>,
    /// Every row has the height of a name with the comment's line under it when any column has a comment: the list
    /// measures one row and gives all the same height.
    two_lines: bool,
    /// The name was typed into the search box: its row says so, and the trigger shows the name alone.
    typed: bool,
}

impl ColumnChoice {
    pub(in crate::app) fn new(name: &str, comment: Option<&str>, two_lines: bool) -> Self {
        Self { name: name.to_owned(), comment: comment.map(str::to_owned), two_lines, typed: false }
    }
}

impl SearchableListItem for ColumnChoice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.name.clone().into()
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        if self.typed {
            return div()
                .debug_selector(|| "column-pick-typed".into())
                .child(t!("grid.use_typed_column", name = self.name.as_str()))
                .into_any_element();
        }
        let mut row = div().flex().flex_col();
        // A column with no comment takes the height of the comment's line as space above and under its name,
        // so the name sits in the middle of its row, not against the comment of the row above.
        if self.two_lines && self.comment.is_none() {
            row = row.py(px(7.0));
        }
        row.child(self.name.clone())
            .children(self.comment.clone().filter(|_| self.two_lines).map(|comment| {
                div()
                    .debug_selector(|| "sql-filter-column-comment".into())
                    .h(px(14.0))
                    .text_size(px(11.0))
                    .text_color(theme::text_muted())
                    .truncate()
                    .child(comment)
            }))
            .into_any_element()
    }

    fn value(&self) -> &String {
        &self.name
    }

    fn matches(&self, query: &str) -> bool {
        let query = query.to_lowercase();
        self.name.to_lowercase().contains(&query)
            || self.comment.as_ref().is_some_and(|comment| comment.to_lowercase().contains(&query))
    }
}

/// An item that can be made from what was typed.
pub(in crate::app) trait TypedItem: SearchableListItem {
    fn typed(name: &str) -> Self;
    /// Whether the item is the one called `name`.
    fn named(&self, name: &str) -> bool;
}

impl TypedItem for ColumnChoice {
    fn typed(name: &str) -> Self {
        Self { name: name.to_owned(), comment: None, two_lines: false, typed: true }
    }

    fn named(&self, name: &str) -> bool {
        self.name == name
    }
}

/// The items, the ones that match the query, and last the query itself unless it is one of the items.
pub(in crate::app) struct TypedPick<I> {
    items: Vec<I>,
    matched: Vec<usize>,
    typed: Option<I>,
}

impl<I: TypedItem> TypedPick<I> {
    pub(in crate::app) fn new(items: Vec<I>) -> Self {
        Self { matched: (0..items.len()).collect(), items, typed: None }
    }

    /// The `row`-th item shown.
    fn shown(&self, row: usize) -> Option<&I> {
        match self.matched.get(row) {
            Some(at) => self.items.get(*at),
            None => self.typed.as_ref().filter(|_| row == self.matched.len()),
        }
    }
}

impl<I: TypedItem + 'static> SearchableListDelegate for TypedPick<I> {
    type Item = I;

    fn items_count(&self, _: usize) -> usize {
        self.matched.len() + usize::from(self.typed.is_some())
    }

    fn item(&self, ix: IndexPath) -> Option<&Self::Item> {
        self.shown(ix.row)
    }

    fn position<V>(&self, value: &V) -> Option<IndexPath>
    where
        Self::Item: SearchableListItem<Value = V>,
        V: PartialEq,
    {
        (0..self.items_count(0))
            .find(|row| self.shown(*row).is_some_and(|item| item.value() == value))
            .map(|row| IndexPath::default().row(row))
    }

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut App) -> Task<()> {
        let query = query.trim();
        self.matched = (0..self.items.len()).filter(|at| self.items[*at].matches(query)).collect();
        // Offered as typed, so the case the user wrote is the name the rule gets.
        let known = self.items.iter().any(|item| item.named(query));
        self.typed = (!query.is_empty() && !known).then(|| I::typed(query));
        Task::ready(())
    }
}

pub(in crate::app) type ColumnPickDelegate = TypedPick<ColumnChoice>;
pub(in crate::app) type ColumnPick = gpui::Entity<ComboboxState<ColumnPickDelegate>>;
pub(in crate::app) type ColumnPickEvent = gpui_component::combobox::ComboboxEvent<ColumnPickDelegate>;

/// A picker over `columns`, showing `selected` (a name that is in them).
pub(in crate::app) fn new_column_pick(
    columns: Vec<ColumnChoice>,
    selected: &str,
    window: &mut Window,
    cx: &mut Context<AppRoot>,
) -> ColumnPick {
    let delegate = TypedPick::new(columns);
    let at: Vec<IndexPath> = delegate.position(&selected.to_owned()).into_iter().collect();
    let pick = cx.new(|cx| ComboboxState::new(delegate, at, window, cx).searchable(true));
    // The search box starts empty each time the list opens, not on what was typed the last time.
    cx.subscribe_in(&pick, window, |_, pick: &ColumnPick, event: &ColumnPickEvent, window, cx| {
        if matches!(event, ColumnPickEvent::Confirm(_)) {
            pick.update(cx, |state, cx| {
                if !state.query(cx).is_empty() {
                    state.set_query("", window, cx);
                }
            });
        }
    })
    .detach();
    pick
}

/// Makes `pick` list `columns` and show `selected`, which is one of them.
pub(in crate::app) fn set_column_pick(
    pick: &ColumnPick,
    columns: Vec<ColumnChoice>,
    selected: &str,
    window: &mut Window,
    cx: &mut Context<AppRoot>,
) {
    pick.update(cx, |state, cx| {
        state.set_items(TypedPick::new(columns), window, cx);
        state.set_selected_values(&[selected.to_owned()], window, cx);
    });
}
