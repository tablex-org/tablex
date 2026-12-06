//! Quick structure preview: a card with the columns of a table, view or materialized view (name, type, null, key, comment) and the
//! estimates the tree already read (rows, size, comment), without opening a tab.
//!
//! * hovering a table row for a moment (the tooltip delay) shows the card, and it goes when the pointer leaves;
//! * Space on the selected row shows it next to the tree, stays while the selection moves (it follows an arrow key to the next table),
//!   and Space again, Esc, or a selection that is not a table closes it.
//!
//! The columns come from metadata that is already loaded when it can be (a table tab whose Properties were read, or a card shown a
//! moment ago: a small cache, dropped when the tree refreshes), else one `describe_object` on the connection's session, off the UI
//! thread. The read belongs to the card: closing the card drops the task, so a pointer that moved on does not keep a read waiting, and its
//! answer is not applied. Every SQL driver that describes tables is covered; a driver that does not gets no card.

use std::sync::Arc;

use engine_driver_api::sql::TableProperties;
use gpui::{Entity, Subscription, Task, WeakEntity};

use super::object_actions::ObjectKind;
use super::*;
use crate::properties_model::PropertiesKey;

/// Columns the card lists; the rest is counted.
const MAX_COLUMNS: usize = 16;
/// Reads kept for the next card.
const CACHE: usize = 16;
const CARD_WIDTH: f32 = 520.0;

/// What the app keeps for the card.
#[derive(Default)]
pub(super) struct QuickPreviewState {
    /// Descriptions read for a card, the last one used last.
    cache: Vec<(PropertiesKey, Arc<TableProperties>)>,
    /// The card Space opened: its row and the card.
    pinned: Option<(NavigatorNodeId, Entity<QuickPreviewCard>)>,
    /// Descriptions asked of the driver (tests count them).
    #[cfg(test)]
    pub(super) reads: usize,
}

impl QuickPreviewState {
    fn cached(&mut self, key: &PropertiesKey) -> Option<Arc<TableProperties>> {
        let at = self.cache.iter().position(|(cached, _)| cached == key)?;
        let entry = self.cache.remove(at);
        let found = Arc::clone(&entry.1);
        self.cache.push(entry);
        Some(found)
    }

    fn remember(&mut self, key: PropertiesKey, properties: Arc<TableProperties>) {
        self.cache.retain(|(cached, _)| *cached != key);
        self.cache.push((key, properties));
        if self.cache.len() > CACHE {
            self.cache.remove(0);
        }
    }

    /// The tree refreshed (a node, a connection, a structure change): what was read may be out of date.
    pub(super) fn forget(&mut self) {
        self.cache.clear();
    }

    /// The row the pinned card is of.
    pub(super) fn pinned_row(&self) -> Option<&NavigatorNodeId> {
        self.pinned.as_ref().map(|(id, _)| id)
    }
}

/// How a card's read starts.
enum Started {
    Ready(Arc<TableProperties>),
    Failed(String),
    Pending(Task<()>),
}

enum Phase {
    Loading,
    Ready(Arc<TableProperties>),
    Failed(String),
}

pub(in crate::app) struct QuickPreviewCard {
    root: WeakEntity<AppRoot>,
    id: NavigatorNodeId,
    phase: Phase,
    /// The read in flight; dropped with the card.
    _load: Option<Task<()>>,
    /// Redraws the card when the app changes (the estimates of the tree arrive after the card is shown).
    _observe: Option<Subscription>,
}

impl QuickPreviewCard {
    /// A card that reads nothing yet: [`Self::start`] begins.
    fn unstarted(root: WeakEntity<AppRoot>, id: NavigatorNodeId) -> Self {
        Self { root, id, phase: Phase::Loading, _load: None, _observe: None }
    }

    fn begin(&mut self, started: Started, root: Option<Entity<AppRoot>>, cx: &mut Context<Self>) {
        match started {
            Started::Ready(properties) => self.phase = Phase::Ready(properties),
            Started::Failed(error) => self.phase = Phase::Failed(error),
            Started::Pending(task) => self._load = Some(task),
        }
        self._observe = root.map(|root| cx.observe(&root, |_, _, cx| cx.notify()));
    }

    /// A card for the row `id`, made while no `AppRoot` update is running (a tooltip): it asks the app for its read itself.
    pub(in crate::app) fn show(root: WeakEntity<AppRoot>, id: NavigatorNodeId, cx: &mut gpui::App) -> Entity<Self> {
        cx.new(|cx| {
            let mut card = Self::unstarted(root.clone(), id.clone());
            let card_handle = cx.weak_entity();
            let started = root.update(cx, |root, root_cx| root.quick_preview_read(id, card_handle, root_cx)).ok().flatten();
            let entity = root.upgrade();
            if let Some(started) = started {
                card.begin(started, entity, cx);
            }
            card
        })
    }

    fn finish(&mut self, result: Result<Arc<TableProperties>, String>, cx: &mut Context<Self>) {
        self.phase = match result {
            Ok(properties) => Phase::Ready(properties),
            Err(error) => Phase::Failed(error),
        };
        cx.notify();
    }

    #[cfg(test)]
    pub(in crate::app) fn columns_for_test(&self) -> Option<Vec<String>> {
        match &self.phase {
            Phase::Ready(properties) => Some(properties.columns.iter().map(|column| column.name.clone()).collect()),
            _ => None,
        }
    }
}

fn key_flag(text: &'static str, color: gpui::Rgba) -> gpui::AnyElement {
    div().w(px(16.0)).flex_shrink_0().text_size(px(9.0)).font_weight(gpui::FontWeight::SEMIBOLD).text_color(color).child(text).into_any_element()
}

impl Render for QuickPreviewCard {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = match &self.id {
            NavigatorNodeId::Object { schema, object, .. } if !schema.is_empty() => format!("{schema}.{object}"),
            NavigatorNodeId::Object { object, .. } => object.clone(),
            _ => String::new(),
        };
        let stats_lines = self.root.read_with(&*cx, |root, _| root.table_stats_of(&self.id)).ok().flatten().map(|stats| stats.tooltip_lines()).unwrap_or_default();
        let header = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(div().debug_selector({ let name = name.clone(); move || format!("sidebar-tooltip-name {name}") }).font_weight(gpui::FontWeight::SEMIBOLD).child(name))
            .children(stats_lines.into_iter().map(|line| div().text_size(px(11.0)).text_color(theme::text_muted()).child(line)));
        let body: gpui::AnyElement = match &self.phase {
            Phase::Loading => div().debug_selector(|| "quick-preview-loading".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("quick_preview.loading")).into_any_element(),
            Phase::Failed(error) => div().debug_selector(|| "quick-preview-error".into()).text_size(px(11.0)).text_color(theme::danger()).child(error.clone()).into_any_element(),
            Phase::Ready(properties) => {
                let foreign: std::collections::HashSet<&str> = properties.foreign_keys.iter().flatten().flat_map(|key| key.columns.iter().map(String::as_str)).collect();
                let shown = properties.columns.len().min(MAX_COLUMNS);
                let rows = properties.columns[..shown].iter().map(|column| {
                    let key = if column.primary_key {
                        key_flag("PK", theme::accent())
                    } else if foreign.contains(column.name.as_str()) {
                        key_flag("FK", theme::text_muted())
                    } else {
                        key_flag("", theme::text_muted())
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .h(px(18.0))
                        .child(key)
                        .child(div().w(px(130.0)).flex_shrink_0().truncate().child(column.name.clone()))
                        .child(div().w(px(120.0)).flex_shrink_0().truncate().text_color(theme::text_muted()).child(column.data_type.clone()))
                        .child(div().w(px(54.0)).flex_shrink_0().text_size(px(10.0)).text_color(theme::text_faint()).child(if column.nullable { "NULL" } else { "NOT NULL" }))
                        .child(div().flex_1().min_w_0().truncate().text_size(px(11.0)).text_color(theme::text_faint()).child(column.comment.clone().unwrap_or_default()))
                });
                div()
                    .debug_selector(|| "quick-preview-columns".into())
                    .flex()
                    .flex_col()
                    .text_size(px(11.5))
                    .children(rows)
                    .when(properties.columns.len() > shown, |this| {
                        this.child(div().text_size(px(11.0)).text_color(theme::text_faint()).child(t!("quick_preview.more_columns", count = properties.columns.len() - shown)))
                    })
                    .when(properties.columns.is_empty(), |this| this.child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("quick_preview.no_columns"))))
                    .into_any_element()
            }
        };
        div()
            .debug_selector(|| "quick-preview".into())
            .w(px(CARD_WIDTH))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(10.0))
            .bg(theme::background())
            .border_1()
            .border_color(theme::border())
            .rounded(px(6.0))
            .shadow_md()
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(header)
            .child(body)
    }
}

#[cfg(test)]
impl AppRoot {
    pub(in crate::app) fn quick_preview_pinned(&self) -> Option<Entity<QuickPreviewCard>> {
        self.quick_preview.pinned.as_ref().map(|(_, card)| card.clone())
    }

    pub(in crate::app) fn quick_preview_pinned_row(&self) -> Option<NavigatorNodeId> {
        self.quick_preview.pinned_row().cloned()
    }

    pub(in crate::app) fn quick_preview_reads(&self) -> usize {
        self.quick_preview.reads
    }
}

impl AppRoot {
    /// Whether the row `id` is one that shows a card: a table, view or materialized view of a SQL connection. What the tree draws
    /// reads only this (the tree and the connections: what it asks is watched); a driver that cannot describe a table says so in the card.
    pub(in crate::app) fn quick_preview_row(&self, id: &NavigatorNodeId) -> bool {
        let NavigatorNodeId::Object { connection, .. } = id else { return false };
        ObjectKind::of(self.navigator.object_kind(id)).is_some() && self.saved_connections.iter().find(|saved| saved.matches_id(connection)).is_some_and(|saved| crate::sql_ddl::dialect_for(saved.kind).is_some())
    }

    /// [`Self::quick_preview_row`] on a connection whose driver describes tables: what Space (and a test) asks.
    pub(in crate::app) fn quick_preview_supported(&self, id: &NavigatorNodeId) -> bool {
        let NavigatorNodeId::Object { connection, .. } = id else { return false };
        self.quick_preview_row(id) && self.schema_compare_supported(connection)
    }

    /// Starts the read of the columns of the row `id` for `card`: from what is loaded when there is any, else on the driver's session.
    /// `None`: the row has nothing to describe.
    fn quick_preview_read(&mut self, id: NavigatorNodeId, card: WeakEntity<QuickPreviewCard>, cx: &mut Context<Self>) -> Option<Started> {
        let NavigatorNodeId::Object { connection, database, schema, object } = &id else { return None };
        let key = PropertiesKey {
            connection: connection.clone(),
            database: database.clone(),
            schema: schema.clone(),
            object: object.clone(),
            session: self.driver_runtime.connection_ids.get(connection).copied().unwrap_or(0),
        };
        // The estimates of the table's namespace (read once for all its tables) are asked for with the card.
        self.ensure_table_stats(&id, cx);
        if let Some(properties) = self.loaded_properties(&key).or_else(|| self.quick_preview.cached(&key)) {
            return Some(Started::Ready(properties));
        }
        if let Some(service) = self.scenario_ui.service.as_ref() {
            return Some(match crate::ui_fixture_properties::table_properties(service.scenario().fixture, &key.connection, &key.schema, &key.object) {
                Ok(properties) => Started::Ready(Arc::new(properties)),
                Err(error) => Started::Failed(error),
            });
        }
        let work = match self.spawn_describe(&key, cx) {
            Ok(work) => work,
            Err(error) => return Some(Started::Failed(error.to_string())),
        };
        #[cfg(test)]
        {
            self.quick_preview.reads += 1;
        }
        Some(Started::Pending(cx.spawn(async move |this, cx| {
            let result = work.await.map(Arc::new).map_err(|error| crate::sessions::redact_secrets(&error.to_string()));
            let _ = this.update(cx, |this, cx| {
                if let Ok(properties) = &result {
                    this.quick_preview.remember(key, Arc::clone(properties));
                }
                let _ = card.update(cx, |card, cx| card.finish(result, cx));
            });
        })))
    }

    /// The columns of `key` as a table tab of this connection already read them (its Properties).
    fn loaded_properties(&self, key: &PropertiesKey) -> Option<Arc<TableProperties>> {
        self.workspace.tabs().iter().find_map(|tab| {
            let props = &self.workspace.runtime(tab.id)?.columns_panel.props;
            (props.key.as_ref() == Some(key) && props.status == crate::properties_model::LoadStatus::Loaded).then(|| props.data.clone()).flatten()
        })
    }

    /// Space on the selected row: shows the card next to the tree, or hides it when it is shown for that row. `false`: the row has none.
    pub(in crate::app) fn toggle_quick_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.navigator.selected().cloned().filter(|id| self.quick_preview_supported(id)) else { return false };
        if self.quick_preview.pinned_row() == Some(&id) {
            self.quick_preview.pinned = None;
        } else {
            self.pin_quick_preview(id, cx);
        }
        cx.notify();
        true
    }

    fn pin_quick_preview(&mut self, id: NavigatorNodeId, cx: &mut Context<Self>) {
        let root = cx.weak_entity();
        let card = cx.new(|_| QuickPreviewCard::unstarted(root, id.clone()));
        let started = self.quick_preview_read(id.clone(), card.downgrade(), cx);
        let entity = cx.entity();
        if let Some(started) = started {
            card.update(cx, |card, cx| card.begin(started, Some(entity), cx));
        }
        self.quick_preview.pinned = Some((id, card));
    }

    /// Esc: closes the card Space opened. `false`: there was none.
    pub(in crate::app) fn close_quick_preview(&mut self, cx: &mut Context<Self>) -> bool {
        let closed = self.quick_preview.pinned.take().is_some();
        if closed {
            cx.notify();
        }
        closed
    }

    /// The selection moved (an arrow key): the card follows it to the next table, or goes when the row has none.
    pub(in crate::app) fn follow_quick_preview(&mut self, cx: &mut Context<Self>) {
        if self.quick_preview.pinned.is_none() {
            return;
        }
        match self.navigator.selected().cloned().filter(|id| self.quick_preview_supported(id)) {
            Some(id) if self.quick_preview.pinned_row() != Some(&id) => self.pin_quick_preview(id, cx),
            Some(_) => {}
            None => self.quick_preview.pinned = None,
        }
        cx.notify();
    }

    /// The card Space opened, placed right of the tree at the height of its row; part of the window's last layer.
    pub(in crate::app) fn render_quick_preview(&mut self, window: &Window) -> Option<gpui::AnyElement> {
        let (id, card) = self.quick_preview.pinned.as_ref()?;
        // Clicking another row (or anything that changes the selection) closes it.
        if self.navigator.selected() != Some(id) {
            self.quick_preview.pinned = None;
            return None;
        }
        let index = self.navigator.visible_index(id)?;
        let (list, offset) = {
            let handle = self.sidebar.scroll.0.borrow();
            (handle.base_handle.bounds(), handle.base_handle.offset())
        };
        if list.size.width <= px(0.0) {
            return None;
        }
        let top = (list.top() + offset.y + px(index as f32 * theme::SIDEBAR_ROW_HEIGHT)).max(list.top()).min(list.bottom());
        let margin = px(8.0);
        let _ = window;
        Some(
            gpui::deferred(gpui::anchored().position(gpui::point(list.right() + px(6.0), top)).snap_to_window_with_margin(margin).child(card.clone())).with_priority(3).into_any_element(),
        )
    }
}
