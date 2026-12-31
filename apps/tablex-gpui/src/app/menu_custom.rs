//! Right-click menus the user can arrange: which entries show, which move under "More", in which order.
//!
//! A menu is built as [`MenuParts`]: named entries and the separators of its own layout. With nothing changed the parts are
//! emitted as they were added, so the menu is what it always was. The choices are kept in [`Settings::menus`]
//! (`crate::settings::MenuLayout`), by entry id: an id is never renamed. An entry a later version adds shows in its own
//! place, whatever was saved before.

use super::*;
use crate::settings::{MenuLayout, Settings};
use gpui_component::menu::PopupMenu;
use gpui_component::scroll::ScrollableElement;
use std::borrow::Cow;

/// The menus that can be arranged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum CustomMenu {
    Cell,
    Tab,
    Connection,
}

/// The entries of a menu in their own order: the id, and the group it belongs to (a line separates two groups).
type Spec = &'static [(&'static str, u8)];

const CELL: Spec = &[
    ("sort-database", 0),
    ("sort-page", 0),
    ("clear-sort", 0),
    ("cell-details", 1),
    ("column-details", 1),
    ("row-details", 1),
    ("pin-column", 2),
    ("copy", 2),
    ("set-null", 2),
    ("bulk-edit", 2),
    ("generate", 2),
    ("clear-selection", 2),
    ("related-rows", 3),
    ("compare", 4),
    ("screenshot", 5),
    ("clone", 6),
    ("delete", 6),
    ("export", 7),
    ("refresh", 8),
];

const TAB: Spec = &[
    ("titles", 0),
    ("rename", 0),
    ("duplicate", 0),
    ("copy-name", 0),
    ("locate", 0),
    ("pin", 1),
    ("group-by", 1),
    ("split-right", 2),
    ("split-down", 2),
    ("move-pane", 2),
    ("close-pane", 2),
    ("close-others", 3),
    ("close-left", 3),
    ("close-right", 3),
    ("close-all", 3),
    ("close-group", 3),
    ("close", 3),
    ("reopen", 4),
];

const CONNECTION: Spec = &[
    ("pin", 0),
    ("connect", 1),
    ("reconnect", 1),
    ("copy-name", 2),
    ("copy-info", 2),
    ("new-query", 3),
    ("history", 3),
    ("create-database", 3),
    ("run-file", 3),
    ("dictionary", 3),
    ("paste", 3),
    ("backup", 3),
    ("restore", 3),
    ("accounts", 3),
    ("process-list", 3),
    ("dashboard", 3),
    ("diagrams", 3),
    ("new-diagram", 3),
    ("redis-slowlog", 3),
    ("redis-pubsub", 3),
    ("nats-server", 3),
    ("nats-subscribe", 3),
    ("move-group", 4),
    ("refresh", 4),
    ("visible-objects", 4),
    ("filter", 4),
    ("edit", 4),
    ("duplicate", 4),
    ("add-to-project", 4),
    ("delete", 5),
];

/// The menu that is open and what it was opened on: with it, the dialog lists what that menu can have.
#[derive(Clone, Debug)]
pub(in crate::app) enum MenuOwner {
    /// A cell of the grid of this tab.
    Cell(u64),
    Tab,
    /// This connection's row in the tree.
    Connection(String),
}

impl MenuOwner {
    fn menu(&self) -> CustomMenu {
        match self {
            Self::Cell(_) => CustomMenu::Cell,
            Self::Tab => CustomMenu::Tab,
            Self::Connection(_) => CustomMenu::Connection,
        }
    }
}

impl CustomMenu {
    #[cfg(test)]
    pub(in crate::app) const ALL: [Self; 3] = [Self::Cell, Self::Tab, Self::Connection];

    pub(in crate::app) fn spec(self) -> Spec {
        match self {
            Self::Cell => CELL,
            Self::Tab => TAB,
            Self::Connection => CONNECTION,
        }
    }

    fn layout(self, settings: &Settings) -> &MenuLayout {
        match self {
            Self::Cell => &settings.menus.cell,
            Self::Tab => &settings.menus.tab,
            Self::Connection => &settings.menus.connection,
        }
    }

    fn layout_mut(self, settings: &mut Settings) -> &mut MenuLayout {
        match self {
            Self::Cell => &mut settings.menus.cell,
            Self::Tab => &mut settings.menus.tab,
            Self::Connection => &mut settings.menus.connection,
        }
    }

    fn title(self) -> Cow<'static, str> {
        match self {
            Self::Cell => t!("menu_custom.title_cell"),
            Self::Tab => t!("menu_custom.title_tab"),
            Self::Connection => t!("menu_custom.title_connection"),
        }
    }

    /// The name of an entry in the dialog: the text it has in the menu, without what depends on the row or the tab.
    pub(in crate::app) fn label(self, id: &str) -> Cow<'static, str> {
        match (self, id) {
            (Self::Cell, "sort-database") => t!("menu_custom.sort_database"),
            (Self::Cell, "sort-page") => t!("menu_custom.sort_page"),
            (Self::Cell, "clear-sort") => t!("grid.clear_sort"),
            (Self::Cell, "cell-details") => t!("grid.open_cell_details"),
            (Self::Cell, "column-details") => t!("grid.open_column_details"),
            (Self::Cell, "row-details") => t!("grid.open_row_details"),
            (Self::Cell, "pin-column") => t!("grid.pin_column_2"),
            (Self::Cell, "copy") => t!("grid.copy"),
            (Self::Cell, "set-null") => t!("grid.set_null"),
            (Self::Cell, "bulk-edit") => t!("grid.bulk_edit"),
            (Self::Cell, "generate") => t!("grid.generate_value"),
            (Self::Cell, "clear-selection") => t!("grid.clear_selection"),
            (Self::Cell, "related-rows") => t!("menu_custom.related_rows"),
            (Self::Cell, "compare") => t!("menu_custom.compare"),
            (Self::Cell, "screenshot") => t!("grid.screenshot_selected_cells"),
            (Self::Cell, "clone") => t!("grid.clone_as_new_row"),
            (Self::Cell, "delete") => t!("menu_custom.delete_rows"),
            (Self::Cell, "export") => t!("grid.export"),
            (Self::Cell, "refresh") => t!("grid.refresh"),
            (Self::Tab, "titles") => tab_bar::tab_menu_text("Shorten Tab Titles"),
            (Self::Tab, "rename") => tab_bar::tab_menu_text("Rename Tab"),
            (Self::Tab, "duplicate") => tab_bar::tab_menu_text("Duplicate Tab"),
            (Self::Tab, "copy-name") => tab_bar::tab_menu_text("Copy Name"),
            (Self::Tab, "locate") => tab_bar::tab_menu_text("Locate in Sidebar"),
            (Self::Tab, "pin") => tab_bar::tab_menu_text("Pin Tab"),
            (Self::Tab, "group-by") => tab_bar::tab_menu_text("Group Tabs By"),
            (Self::Tab, "split-right") => tab_bar::tab_menu_text("Split Right"),
            (Self::Tab, "split-down") => tab_bar::tab_menu_text("Split Down"),
            (Self::Tab, "move-pane") => tab_bar::tab_menu_text("Move to Other Pane"),
            (Self::Tab, "close-pane") => tab_bar::tab_menu_text("Close Pane"),
            (Self::Tab, "close-others") => tab_bar::tab_menu_text("Close Other Tabs"),
            (Self::Tab, "close-left") => tab_bar::tab_menu_text("Close Tabs to the Left"),
            (Self::Tab, "close-right") => tab_bar::tab_menu_text("Close Tabs to the Right"),
            (Self::Tab, "close-all") => tab_bar::tab_menu_text("Close All Tabs"),
            (Self::Tab, "close-group") => tab_bar::tab_menu_text("Close Tab Group"),
            (Self::Tab, "close") => tab_bar::tab_menu_text("Close Tab"),
            (Self::Tab, "reopen") => tab_bar::tab_menu_text("Reopen Closed Tab"),
            (Self::Connection, "pin") => t!("sidebar.pin"),
            (Self::Connection, "connect") => t!("menu_custom.connect_or_close"),
            (Self::Connection, "reconnect") => t!("menu.reconnect"),
            (Self::Connection, "copy-name") => t!("menu.copy_name"),
            (Self::Connection, "copy-info") => t!("menu.copy_connection_info"),
            (Self::Connection, "new-query") => t!("titlebar.new_query"),
            (Self::Connection, "history") => t!("menu.query_history"),
            (Self::Connection, "create-database") => t!("menu.create_database"),
            (Self::Connection, "run-file") => t!("menu.run_sql_file"),
            (Self::Connection, "dictionary") => t!("menu.export_data_dictionary"),
            (Self::Connection, "paste") => t!("menu.paste"),
            (Self::Connection, "backup") => t!("menu.backup"),
            (Self::Connection, "restore") => t!("menu.restore"),
            (Self::Connection, "accounts") => t!("menu.users_privileges"),
            (Self::Connection, "process-list") => t!("menu.process_list"),
            (Self::Connection, "dashboard") => t!("menu.dashboard"),
            (Self::Connection, "diagrams") => t!("diagram.menu_diagrams"),
            (Self::Connection, "new-diagram") => t!("diagram.menu_new"),
            (Self::Connection, "redis-slowlog") => t!("menu.redis_slowlog"),
            (Self::Connection, "redis-pubsub") => t!("menu.redis_pubsub"),
            (Self::Connection, "nats-server") => t!("menu.nats_server"),
            (Self::Connection, "nats-subscribe") => t!("menu.nats_subscribe"),
            (Self::Connection, "move-group") => t!("menu.move_to_new_group"),
            (Self::Connection, "refresh") => t!("menu.refresh"),
            (Self::Connection, "visible-objects") => t!("menu.visible_object_filter"),
            (Self::Connection, "filter") => t!("menu_custom.filter"),
            (Self::Connection, "edit") => t!("menu.edit_connection"),
            (Self::Connection, "duplicate") => t!("menu.duplicate_connection"),
            (Self::Connection, "add-to-project") => t!("project.add_to_project"),
            (Self::Connection, "delete") => t!("menu.delete_connection"),
            (_, id) => Cow::Owned(id.to_owned()),
        }
    }
}

/// Where an entry shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Place {
    Menu,
    More,
    Hidden,
}

impl Place {
    const ALL: [Self; 3] = [Self::Menu, Self::More, Self::Hidden];

    fn of(layout: &MenuLayout, id: &str) -> Self {
        if layout.hidden.contains(id) {
            Self::Hidden
        } else if layout.more.contains(id) {
            Self::More
        } else {
            Self::Menu
        }
    }

    fn selector(self) -> &'static str {
        match self {
            Self::Menu => "menu-custom-place-menu",
            Self::More => "menu-custom-place-more",
            Self::Hidden => "menu-custom-place-hidden",
        }
    }

    fn label(self) -> Cow<'static, str> {
        match self {
            Self::Menu => t!("menu_custom.place_menu"),
            Self::More => t!("menu_custom.place_more"),
            Self::Hidden => t!("menu_custom.place_hidden"),
        }
    }
}

/// The ids of `spec` in the saved order. An id the saved order does not have (a later version added it) follows the entry
/// it follows in the menu's own order; a saved id this version does not have is left out.
pub(in crate::app) fn order_of(saved: &[String], spec: Spec) -> Vec<&'static str> {
    let mut order: Vec<&'static str> = Vec::with_capacity(spec.len());
    for id in saved {
        if let Some((known, _)) = spec.iter().find(|(known, _)| known == id) {
            if !order.contains(known) {
                order.push(known);
            }
        }
    }
    let mut before = None;
    for (id, _) in spec {
        if !order.contains(id) {
            let at = before.and_then(|before| order.iter().position(|known| *known == before)).map_or(0, |at| at + 1);
            order.insert(at, id);
        }
        before = Some(*id);
    }
    order
}

type Build<'a> = Box<dyn FnOnce(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'a>;

enum Part<'a> {
    Separator,
    Entry(&'static str, Build<'a>),
}

/// Entries shown together as one submenu while they are in the menu itself (the sorts of a selection of several rows).
pub(in crate::app) struct Fold {
    pub(in crate::app) ids: &'static [&'static str],
    pub(in crate::app) label: Cow<'static, str>,
    pub(in crate::app) icon: Icon,
}

/// A menu being put together. Only what the menu offers now is added.
pub(in crate::app) struct MenuParts<'a> {
    owner: MenuOwner,
    parts: Vec<Part<'a>>,
}

impl<'a> MenuParts<'a> {
    pub(in crate::app) fn new(owner: MenuOwner) -> Self {
        Self { owner, parts: Vec::new() }
    }

    pub(in crate::app) fn separator(&mut self) {
        self.parts.push(Part::Separator);
    }

    pub(in crate::app) fn item(&mut self, id: &'static str, item: PopupMenuItem) {
        self.add(id, move |menu, _, _| menu.item(item));
    }

    pub(in crate::app) fn add(&mut self, id: &'static str, build: impl FnOnce(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'a) {
        debug_assert!(self.owner.menu().spec().iter().any(|(known, _)| *known == id), "{id} is not an entry of {:?}", self.owner);
        self.parts.push(Part::Entry(id, Box::new(build)));
    }

    /// Puts the parts on `menu` as the user arranged them, `note` under them, and "Customize Menu…" last.
    pub(in crate::app) fn show(
        self,
        menu: PopupMenu,
        root: &gpui::WeakEntity<AppRoot>,
        fold: Option<Fold>,
        note: impl FnOnce(PopupMenu, &MenuLayout) -> PopupMenu,
        window: &mut Window,
        cx: &mut Context<PopupMenu>,
    ) -> PopupMenu {
        let (owner, kind) = (self.owner.clone(), self.owner.menu());
        #[cfg(test)]
        LAST_ENTRIES.with(|last| *last.borrow_mut() = self.parts.iter().filter_map(|part| if let Part::Entry(id, _) = part { Some(*id) } else { None }).collect());
        let layout = root.read_with(&*cx, |this, _| kind.layout(&this.settings).clone()).unwrap_or_default();
        let parts = if layout.order.is_empty() { self.parts } else { arranged(self.parts, &layout.order, kind.spec()) };
        let (mut shown, mut more) = (Vec::new(), Vec::new());
        for part in parts {
            match &part {
                Part::Separator => {
                    more.push(Part::Separator);
                    shown.push(part);
                }
                Part::Entry(id, _) => match Place::of(&layout, id) {
                    Place::Menu => shown.push(part),
                    Place::More => more.push(part),
                    Place::Hidden => {}
                },
            }
        }
        let shown = match fold {
            Some(fold) => folded(shown, fold),
            None => shown,
        };
        let menu = emit(menu, shown, window, cx);
        let menu = if more.iter().any(|part| matches!(part, Part::Entry(..))) {
            nested(menu.separator(), t!("menu_custom.more"), results::grid::cell_menu_icon("icons/ellipsis.svg"), more, window, cx)
        } else {
            menu
        };
        let menu = note(menu, &layout);
        let root = root.clone();
        menu.separator().item(
            PopupMenuItem::element(|_, _| div().debug_selector(|| "menu-customize".into()).child(t!("menu_custom.customize")))
                .icon(results::grid::cell_menu_icon("icons/sliders-horizontal.svg"))
                .on_click(move |_, window, app| {
                    let _ = root.update(app, |this, cx| this.open_menu_customizer(owner.clone(), window, cx));
                }),
        )
    }
}

/// The parts of `fold` as one entry, where the first of them was.
fn folded<'a>(parts: Vec<Part<'a>>, fold: Fold) -> Vec<Part<'a>> {
    let (mut kept, mut inside, mut at) = (Vec::with_capacity(parts.len()), Vec::new(), None);
    for part in parts {
        match part {
            Part::Entry(id, _) if fold.ids.contains(&id) => {
                at.get_or_insert(kept.len());
                inside.push(part);
            }
            Part::Separator if at.is_some() => {
                inside.push(Part::Separator);
                kept.push(Part::Separator);
            }
            _ => kept.push(part),
        }
    }
    if let Some(at) = at {
        kept.insert(at, Part::Entry(fold.ids[0], Box::new(move |menu, window, cx| nested(menu, fold.label, fold.icon, inside, window, cx))));
    }
    kept
}

/// The parts in the user's order, a line between two groups. The separators of the menu's own layout go.
fn arranged<'a>(parts: Vec<Part<'a>>, saved: &[String], spec: Spec) -> Vec<Part<'a>> {
    let order = order_of(saved, spec);
    let group = |id: &str| spec.iter().find(|(known, _)| *known == id).map(|(_, group)| *group);
    let mut entries: Vec<(&'static str, Build<'a>)> = parts
        .into_iter()
        .filter_map(|part| match part {
            Part::Entry(id, build) => Some((id, build)),
            Part::Separator => None,
        })
        .collect();
    entries.sort_by_key(|(id, _)| order.iter().position(|known| known == id));
    let mut arranged = Vec::with_capacity(entries.len() * 2);
    let mut last = None;
    for (id, build) in entries {
        if last.is_some_and(|last| last != group(id)) {
            arranged.push(Part::Separator);
        }
        last = Some(group(id));
        arranged.push(Part::Entry(id, build));
    }
    arranged
}

/// Adds the parts; a separator is drawn only between two entries.
fn emit(mut menu: PopupMenu, parts: Vec<Part<'_>>, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
    let mut line = false;
    for part in parts {
        match part {
            Part::Separator => line = true,
            Part::Entry(_, build) => {
                if std::mem::take(&mut line) {
                    menu = menu.separator();
                }
                menu = build(menu, window, cx);
            }
        }
    }
    menu
}

/// A submenu holding `parts`.
fn nested(menu: PopupMenu, label: Cow<'static, str>, icon: Icon, parts: Vec<Part<'_>>, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
    // The kit builds a submenu from a closure that must own what it uses; the parts borrow the open menu's state, so the
    // submenu is made empty and filled right after.
    let made = std::rc::Rc::new(std::cell::RefCell::new(None));
    let keep = std::rc::Rc::clone(&made);
    let menu = menu.submenu_with_icon(Some(icon), label, window, cx, move |submenu, window, cx| {
        *keep.borrow_mut() = Some(cx.entity());
        crate::ui::fit_menu_to_window(submenu, window)
    });
    if let Some(submenu) = made.take() {
        submenu.update(cx, |submenu, cx| submenu.rebuild(window, cx, |submenu, window, cx| emit(submenu, parts, window, cx)));
    }
    menu
}

/// The dialog's rows: every entry of the menu in its order, with its place.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::app) struct Rows(pub(in crate::app) Vec<(&'static str, Place)>);

impl Rows {
    pub(in crate::app) fn of(layout: &MenuLayout, spec: Spec) -> Self {
        Self(order_of(&layout.order, spec).into_iter().map(|id| (id, Place::of(layout, id))).collect())
    }

    /// The row at `from` goes to where the row at `to` is.
    pub(in crate::app) fn shift(&mut self, from: usize, to: usize) {
        if from != to && from < self.0.len() && to < self.0.len() {
            let row = self.0.remove(from);
            self.0.insert(to, row);
        }
    }

    /// What is saved: nothing for the menu's own order, so a later version may still improve it. Ids of `old` this version
    /// does not have stay.
    pub(in crate::app) fn layout(&self, old: &MenuLayout, spec: Spec) -> MenuLayout {
        let unknown = |id: &&String| !spec.iter().any(|(known, _)| *known == id.as_str());
        let placed = |place: Place, old: &std::collections::BTreeSet<String>| {
            self.0.iter().filter(|(_, at)| *at == place).map(|(id, _)| (*id).to_owned()).chain(old.iter().filter(unknown).cloned()).collect()
        };
        let own_order = self.0.iter().map(|(id, _)| *id).eq(spec.iter().map(|(id, _)| *id));
        MenuLayout {
            order: if own_order { Vec::new() } else { self.0.iter().map(|(id, _)| (*id).to_owned()).chain(old.order.iter().filter(unknown).cloned()).collect() },
            more: placed(Place::More, &old.more),
            hidden: placed(Place::Hidden, &old.hidden),
        }
    }
}

/// The row under the pointer while it is dragged.
#[derive(Clone)]
struct RowDrag {
    id: &'static str,
    label: gpui::SharedString,
}

impl Render for RowDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.0))
            .h(px(24.0))
            .flex()
            .items_center()
            .rounded(px(4.0))
            .border_1()
            .border_color(theme::accent())
            .bg(theme::surface())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(self.label.clone())
    }
}

/// "Customize … Menu": the order and the place of each entry. Nothing is kept before Save.
pub(in crate::app) struct MenuCustomizer {
    root: gpui::WeakEntity<AppRoot>,
    menu: CustomMenu,
    /// Every entry; the list shows the `offered` ones.
    pub(in crate::app) rows: Rows,
    /// What the menu the dialog was opened from can have.
    offered: HashSet<&'static str>,
    /// The database those entries are of, when others have more.
    database: Option<gpui::SharedString>,
}

impl MenuCustomizer {
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (menu, rows) = (self.menu, self.rows.clone());
        let _ = self.root.update(cx, |this, cx| {
            let mut next = (**this.settings).clone();
            let layout = menu.layout_mut(&mut next);
            *layout = rows.layout(layout, menu.spec());
            this.apply_settings(next, None, cx);
        });
        window.close_dialog(cx);
    }

    /// The rows the list shows, as indices of `rows`.
    pub(in crate::app) fn listed(&self) -> Vec<usize> {
        (0..self.rows.0.len()).filter(|at| self.offered.contains(self.rows.0[*at].0)).collect()
    }

    /// The row `at`, between the listed rows `above` and `below`.
    fn row(&self, at: usize, above: Option<usize>, below: Option<usize>, cx: &mut Context<Self>) -> AnyElement {
        let (id, place) = self.rows.0[at];
        let label = gpui::SharedString::from(self.menu.label(id));
        let step = |suffix: &'static str, icon: &'static str, tooltip: Cow<'static, str>, to: Option<usize>, cx: &mut Context<Self>| {
            Button::new(gpui::SharedString::from(format!("menu-custom-{id}-{suffix}")))
                .debug_selector(move || format!("menu-custom-{id}-{suffix}"))
                .icon(Icon::empty().path(icon).size(px(12.0)))
                .tooltip(tooltip)
                .xsmall()
                .compact()
                .ghost()
                .disabled(to.is_none())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(to) = to {
                        this.rows.shift(at, to);
                        cx.notify();
                    }
                }))
        };
        let up = step("up", "icons/arrow-up.svg", t!("menu_custom.move_up"), above, cx);
        let down = step("down", "icons/arrow-down.svg", t!("menu_custom.move_down"), below, cx);
        let this = cx.weak_entity();
        let place_button = Button::new(gpui::SharedString::from(format!("menu-custom-{id}-place")))
            .debug_selector(move || format!("menu-custom-{id}-place"))
            .label(place.label())
            .small()
            .outline()
            .dropdown_caret(true)
            .w_full()
            .dropdown_menu(move |menu, _, _| {
                Place::ALL.into_iter().fold(menu, |menu, choice| {
                    let this = this.clone();
                    let name = gpui::SharedString::from(choice.label());
                    let selector = choice.selector();
                    menu.item(PopupMenuItem::element(move |_, _| div().debug_selector(move || selector.into()).child(name.clone())).checked(choice == place).on_click(move |_, _, app| {
                        let _ = this.update(app, |this, cx| {
                            if let Some(row) = this.rows.0.iter_mut().find(|(known, _)| *known == id) {
                                row.1 = choice;
                                cx.notify();
                            }
                        });
                    }))
                })
            });
        div()
            .id(gpui::SharedString::from(format!("menu-custom-{id}")))
            .debug_selector(move || format!("menu-custom-{id}"))
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(32.0))
            .pl(px(4.0))
            // The scrollbar stays clear of the place buttons.
            .pr(crate::ui::SCROLLBAR_GUTTER)
            .rounded(px(4.0))
            .hover(|style| style.bg(theme::hover()))
            .drag_over::<RowDrag>(|style, _, _, _| style.bg(theme::accent_surface()))
            .on_drop(cx.listener(move |this, drag: &RowDrag, _, cx| {
                if let Some(from) = this.rows.0.iter().position(|(known, _)| *known == drag.id) {
                    this.rows.shift(from, at);
                    cx.notify();
                }
            }))
            .child(
                div()
                    .id(gpui::SharedString::from(format!("menu-custom-{id}-handle")))
                    .debug_selector(move || format!("menu-custom-{id}-handle"))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .w(px(20.0))
                    .h_full()
                    .cursor_grab()
                    .text_color(theme::text_faint())
                    .hover(|style| style.text_color(theme::text()))
                    .on_drag(RowDrag { id, label: label.clone() }, |drag, _, _, cx| cx.new(|_| drag.clone()))
                    .child(Icon::empty().path("icons/grip-vertical.svg").size(px(14.0))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .text_color(if place == Place::Hidden { theme::text_faint() } else { theme::text() })
                    .child(label),
            )
            .child(up)
            .child(down)
            .child(div().w(px(120.0)).flex_shrink_0().child(place_button))
            .into_any_element()
    }
}

impl Render for MenuCustomizer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let own = Rows::of(&MenuLayout::default(), self.menu.spec());
        let rows: Vec<AnyElement> = {
            let listed = self.listed();
            (0..listed.len()).map(|n| self.row(listed[n], n.checked_sub(1).map(|n| listed[n]), listed.get(n + 1).copied(), cx)).collect()
        };
        let scope = match &self.database {
            Some(database) => t!("menu_custom.shared_some_missing", database = database),
            None => t!("menu_custom.shared"),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .w_full()
            .child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("menu_custom.explain")))
            .when(self.menu != CustomMenu::Tab, |this| this.child(div().debug_selector(|| "menu-custom-scope".into()).text_size(px(12.0)).text_color(theme::text_muted()).child(scope)))
            .child(
                div()
                    .debug_selector(|| "menu-custom-list".into())
                    .h(px(400.0))
                    .w_full()
                    .p(px(4.0))
                    .border_1()
                    .border_color(theme::border())
                    .rounded(px(4.0))
                    .child(div().size_full().flex().flex_col().children(rows).overflow_y_scrollbar()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Button::new("menu-custom-reset")
                            .debug_selector(|| "menu-custom-reset".into())
                            .label(t!("settings.reset_to_default"))
                            .compact()
                            .ghost()
                            .disabled(self.rows == own)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.rows = own.clone();
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(Button::new("menu-custom-cancel").debug_selector(|| "menu-custom-cancel".into()).label(t!("common.cancel")).compact().ghost().on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("menu-custom-save").debug_selector(|| "menu-custom-save".into()).label(t!("menu_custom.save")).primary().compact().on_click(cx.listener(|this, _, window, cx| this.save(window, cx)))),
            )
    }
}

impl AppRoot {
    /// Whether the menu of `owner` can have the entry `id`: the connection's type decides, not what is selected or connected now.
    /// An entry this says no to is never in that menu.
    pub(in crate::app) fn menu_can_have(&self, owner: &MenuOwner, id: &str) -> bool {
        match owner {
            MenuOwner::Tab => true,
            MenuOwner::Cell(tab_id) => {
                match id {
                    "set-null" | "bulk-edit" | "generate" | "clone" | "delete" => self.kind_changes_rows(*tab_id),
                    "sort-database" => self.database_sort_offered(*tab_id),
                    // Keys the server reports, and those the user declares (see `virtual_keys`).
                    "related-rows" => self.tab_connection_kind(*tab_id).is_none_or(|kind| {
                        results::diagram::named::kind_has_diagrams(kind) || self.workspace.tab(*tab_id).is_some_and(|tab| self.find_data_supported(&tab.connection_id))
                    }),
                    _ => true,
                }
            }
            MenuOwner::Connection(connection) => match id {
                "create-database" => !matches!(self.create_database_entry(connection), super::connection_menu::CreateDatabaseEntry::Hidden),
                "dictionary" => self.sql_describe_supported(connection),
                "paste" => self.paste_target(&NavigatorNodeId::Connection { connection: connection.clone() }).is_some(),
                "backup" | "restore" => self.backup_supported(connection),
                "accounts" => self.accounts_supported(connection),
                "process-list" => self.process_list_supported(connection),
                "dashboard" => self.dashboard_supported(connection),
                "diagrams" | "new-diagram" => self.diagram_connection_supported(connection),
                "redis-slowlog" | "redis-pubsub" => self.redis_panels_supported(connection),
                "nats-server" | "nats-subscribe" => self.nats_supported(connection),
                "filter" => self.folder_filter_offered(&NavigatorNodeId::Connection { connection: connection.clone() }),
                "duplicate" | "add-to-project" => !self.is_project_connection(connection),
                _ => true,
            },
        }
    }

    pub(in crate::app) fn open_menu_customizer(&mut self, owner: MenuOwner, window: &mut Window, cx: &mut Context<Self>) {
        let menu = owner.menu();
        let rows = Rows::of(menu.layout(&self.settings), menu.spec());
        let offered: HashSet<&'static str> = menu.spec().iter().map(|(id, _)| *id).filter(|id| self.menu_can_have(&owner, id)).collect();
        let connection = match &owner {
            MenuOwner::Cell(tab_id) => self.workspace.tab(*tab_id).map(|tab| tab.connection_id.clone()),
            MenuOwner::Tab => None,
            MenuOwner::Connection(id) => Some(id.clone()),
        };
        let database = connection
            .filter(|_| offered.len() < menu.spec().len())
            .and_then(|id| self.saved_connections.iter().find(|saved| saved.matches_id(&id)))
            .map(|saved| saved.preset.map_or_else(|| command_palette::kind_label(saved.kind), |preset| preset.label).into());
        let root = cx.weak_entity();
        let dialog = cx.new(|_| MenuCustomizer { root, menu, rows, offered, database });
        #[cfg(test)]
        LAST_DIALOG.with(|last| *last.borrow_mut() = Some(dialog.downgrade()));
        window.open_dialog(cx, move |shell, _, _| shell.title(menu.title()).w(px(520.0)).child(dialog.clone()));
    }
}

#[cfg(test)]
thread_local! {
    /// The entries the last menu was built with, in their order, whatever the user arranged.
    pub(in crate::app) static LAST_ENTRIES: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
    pub(in crate::app) static LAST_DIALOG: std::cell::RefCell<Option<gpui::WeakEntity<MenuCustomizer>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: Spec = &[("a", 0), ("b", 0), ("c", 1), ("d", 2)];

    fn owned(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn a_saved_order_keeps_its_place_and_takes_in_entries_of_a_later_version() {
        assert_eq!(order_of(&[], SPEC), ["a", "b", "c", "d"]);
        assert_eq!(order_of(&owned(&["d", "c", "b", "a"]), SPEC), ["d", "c", "b", "a"]);
        // "b" and "a" came later: each follows what it follows in the menu itself.
        assert_eq!(order_of(&owned(&["d", "a", "c"]), SPEC), ["d", "a", "b", "c"]);
        assert_eq!(order_of(&owned(&["d", "c"]), SPEC), ["a", "b", "d", "c"]);
        // Unknown and repeated ids are nothing.
        assert_eq!(order_of(&owned(&["x", "d", "d", "a", "b", "c"]), SPEC), ["d", "a", "b", "c"]);
    }

    #[test]
    fn what_is_saved_is_only_what_was_changed() {
        let none = MenuLayout::default();
        let mut rows = Rows::of(&none, SPEC);
        assert_eq!(rows.layout(&none, SPEC), none);
        rows.0[1].1 = Place::More;
        rows.0[3].1 = Place::Hidden;
        let layout = rows.layout(&none, SPEC);
        assert_eq!(layout, MenuLayout { order: Vec::new(), more: ["b".to_owned()].into(), hidden: ["d".to_owned()].into() });
        assert_eq!(Rows::of(&layout, SPEC), rows);
        rows.shift(3, 0);
        let moved = rows.layout(&layout, SPEC);
        assert_eq!(moved.order, ["d", "a", "b", "c"]);
        assert_eq!(Rows::of(&moved, SPEC), rows);
        // Out of range moves nothing.
        rows.shift(0, 9);
        assert_eq!(rows.layout(&layout, SPEC), moved);
    }

    #[test]
    fn ids_of_another_version_are_kept() {
        let old = MenuLayout { order: owned(&["new", "b", "a", "c", "d"]), more: ["later".to_owned()].into(), hidden: ["gone".to_owned(), "c".to_owned()].into() };
        let layout = Rows::of(&old, SPEC).layout(&old, SPEC);
        assert_eq!(layout.order, ["b", "a", "c", "d", "new"]);
        assert_eq!((layout.more, layout.hidden), (old.more, old.hidden));
    }

    #[test]
    fn every_entry_has_a_name_and_one_place() {
        for menu in CustomMenu::ALL {
            let mut seen = HashSet::new();
            let mut group = 0;
            for (id, at) in menu.spec() {
                assert!(seen.insert(*id), "{menu:?} {id}");
                assert!(*at >= group, "{menu:?} {id}");
                group = *at;
                assert_ne!(menu.label(id), *id, "{menu:?} {id} has no name");
            }
        }
    }
}
