//! The map entity: a drawing area that pans (drag), zooms (wheel, pinch, buttons), fits the data,
//! shows what is under the pointer and, on a click, tells its owner which row that was. The same
//! view serves one cell's value (the value panel) and a whole result (the Map presentation).

use super::draw::{self, Axes, Frame, PaintStats, Scratch};
use super::tiles_layer::TileLayer;
use super::*;
use crate::geo::tiles as osm;
use crate::geo::view::{mercator_x, mercator_y, tick_decimals, View};
use crate::geo::{GeoSet, Kind, TileSource};
use gpui::{canvas, Bounds, EventEmitter, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent, Rgba, ScrollEvent, WeakFocusHandle};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const FIT_PADDING: f64 = 28.0;
const CLICK_SLOP: f32 = 3.0;
/// Wheel sensitivity: factor per scrolled pixel.
const WHEEL_ZOOM_PER_PX: f64 = 0.0025;
const BUTTON_ZOOM: f64 = 1.5;
const PICK_TOLERANCE: f64 = 6.0;
/// Pixels one press of an arrow key moves the map.
const KEY_PAN: f64 = 80.0;

/// How the data is placed in the drawing: as written, or as longitude / latitude on Web Mercator
/// (the OpenStreetMap layer is under it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Space {
    Raw,
    Mercator,
}

struct Drag {
    start: gpui::Point<gpui::Pixels>,
    last: gpui::Point<gpui::Pixels>,
    moved: bool,
}

/// What a map tells its owner.
pub(in crate::app) enum MapEvent {
    /// A shape was clicked: the display row of its value.
    Select(usize),
}

pub(in crate::app) struct MapView {
    pub(super) set: Option<Arc<GeoSet>>,
    pub(super) space: Space,
    osm: bool,
    pub(super) view: View,
    limits: (f64, f64),
    needs_fit: bool,
    area: Rc<Cell<Bounds<gpui::Pixels>>>,
    drag: Option<Drag>,
    pointer: Option<(f64, f64)>,
    pub(super) hover: Option<u32>,
    selected_row: Option<u32>,
    /// A click on a shape is reported (a whole result: the row is selected in the grid).
    selectable: bool,
    scratch: Rc<RefCell<Scratch>>,
    pub(super) stats: Rc<Cell<PaintStats>>,
    pub(super) tiles: TileLayer,
    /// Why the value cannot be drawn (the text shown instead of the map).
    pub(super) notice: Option<String>,
    /// The map takes the keyboard: + / - zoom, 0 or F fit, the arrows pan, Escape lets go.
    focus_handle: FocusHandle,
    /// What had the focus before the map took it (a click, or Tab): Escape hands it back there. Kept up to
    /// date by every frame the map is drawn without the focus, so the way the focus arrived does not matter.
    focus_before: Option<WeakFocusHandle>,
}

impl EventEmitter<MapEvent> for MapView {}

impl MapView {
    pub(in crate::app) fn new(selectable: bool, cx: &mut Context<Self>) -> Self {
        // Whoever lets go of the map, its tiles go from the sprite atlas with it.
        cx.on_release(|this, cx| this.tiles.close(cx)).detach();
        Self {
            set: None,
            space: Space::Raw,
            osm: false,
            view: View::default(),
            limits: (1e-12, 1e12),
            needs_fit: true,
            area: Rc::default(),
            drag: None,
            pointer: None,
            hover: None,
            selected_row: None,
            selectable,
            scratch: Rc::default(),
            stats: Rc::default(),
            tiles: TileLayer::new(),
            notice: None,
            focus_handle: cx.focus_handle().tab_stop(true),
            focus_before: None,
        }
    }

    /// Shows `set` (or nothing yet), fitted to the area. The same set again changes nothing.
    pub(in crate::app) fn set_data(&mut self, set: Option<Arc<GeoSet>>, cx: &mut Context<Self>) {
        let same = match (&self.set, &set) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.set = set;
        self.hover = None;
        self.drag = None;
        self.tiles.release(None, cx);
        self.space = self.space_for(self.osm);
        self.needs_fit = true;
        cx.notify();
    }

    /// The setting "OpenStreetMap tiles": the layer under the shapes (SRID 4326 / 3857 only).
    pub(in crate::app) fn set_osm(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.osm == on {
            return;
        }
        self.osm = on;
        let space = self.space_for(on);
        if space != self.space {
            self.space = space;
            self.needs_fit = true;
        }
        self.tiles.release(None, cx);
        self.tiles.last_change = Instant::now();
        cx.notify();
    }

    pub(in crate::app) fn set_selected_row(&mut self, row: Option<usize>, cx: &mut Context<Self>) {
        let row = row.and_then(|row| u32::try_from(row).ok());
        if self.selected_row != row {
            self.selected_row = row;
            cx.notify();
        }
    }

    fn space_for(&self, osm: bool) -> Space {
        match self.set.as_ref().and_then(|set| set.tile_projection()) {
            Some(TileSource::Degrees) if osm => Space::Mercator,
            _ => Space::Raw,
        }
    }

    /// The OpenStreetMap layer is drawn: the setting is on and the data is in 4326 or 3857.
    pub(super) fn tile_layer_active(&self) -> bool {
        self.osm && self.set.as_ref().is_some_and(|set| set.tile_projection().is_some())
    }

    /// The data's box in the display space.
    fn display_bounds(&self) -> Option<[f64; 4]> {
        let b = self.set.as_ref()?.bounds()?;
        Some(match self.space {
            Space::Raw => b,
            Space::Mercator => [mercator_x(b[0]), mercator_y(b[1]), mercator_x(b[2]), mercator_y(b[3])],
        })
    }

    fn fit(&mut self) {
        if let Some(bounds) = self.display_bounds() {
            let (width, height) = (self.view.width, self.view.height);
            self.view = View::fit(bounds, width, height, FIT_PADDING);
            self.limits = View::limits(self.view.scale);
            self.needs_fit = false;
            self.moved();
        }
    }

    /// The view changed: the tile layer waits for it to be still before it asks the server.
    fn moved(&mut self) {
        self.tiles.last_change = Instant::now();
    }

    pub(in crate::app) fn fit_to_data(&mut self, cx: &mut Context<Self>) {
        self.needs_fit = true;
        cx.notify();
    }

    pub(in crate::app) fn zoom_by(&mut self, factor: f64, anchor: Option<(f64, f64)>, cx: &mut Context<Self>) {
        let (ax, ay) = anchor.unwrap_or((self.view.width / 2.0, self.view.height / 2.0));
        self.needs_fit = false;
        self.view.zoom_at(factor, ax, ay, self.limits);
        self.moved();
        cx.notify();
    }

    pub(in crate::app) fn pan_by(&mut self, dx: f64, dy: f64, cx: &mut Context<Self>) {
        self.needs_fit = false;
        self.view.pan(dx, dy);
        self.moved();
        cx.notify();
    }

    fn local(&self, position: gpui::Point<gpui::Pixels>) -> (f64, f64) {
        let origin = self.area.get().origin;
        (f64::from(f32::from(position.x - origin.x)), f64::from(f32::from(position.y - origin.y)))
    }

    /// The shape under `(sx, sy)` (pixels in the area).
    pub(in crate::app) fn pick_at(&self, sx: f64, sy: f64) -> Option<u32> {
        super::pick::pick(self.set.as_deref()?, self.space, &self.view, sx, sy, PICK_TOLERANCE)
    }

    /// The keys of a focused map. Chords with the command, control or alt key are not the map's.
    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt {
            return;
        }
        match event.keystroke.key.as_str() {
            "+" | "=" => self.zoom_by(BUTTON_ZOOM, None, cx),
            "-" => self.zoom_by(1.0 / BUTTON_ZOOM, None, cx),
            "0" | "f" => self.fit_to_data(cx),
            // The map moves the way a drag would: the arrow names where the view goes.
            "left" => self.pan_by(KEY_PAN, 0.0, cx),
            "right" => self.pan_by(-KEY_PAN, 0.0, cx),
            "up" => self.pan_by(0.0, KEY_PAN, cx),
            "down" => self.pan_by(0.0, -KEY_PAN, cx),
            "escape" => match self.focus_before.take().and_then(|handle| handle.upgrade()) {
                Some(before) => window.focus(&before, cx),
                None => window.blur(cx),
            },
            _ => return,
        }
        cx.stop_propagation();
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) {
            self.focus_before = window.focused(cx).map(|handle| handle.downgrade());
            window.focus(&self.focus_handle, cx);
        }
        self.drag = Some(Drag { start: event.position, last: event.position, moved: false });
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let local = self.local(event.position);
        if let Some(drag) = self.drag.as_mut() {
            if event.pressed_button != Some(MouseButton::Left) {
                self.drag = None;
                cx.notify();
                return;
            }
            let moved_from_start = event.position - drag.start;
            if f32::from(moved_from_start.x).hypot(f32::from(moved_from_start.y)) > CLICK_SLOP {
                drag.moved = true;
            }
            let delta = event.position - drag.last;
            drag.last = event.position;
            if drag.moved {
                let (dx, dy) = (f64::from(f32::from(delta.x)), f64::from(f32::from(delta.y)));
                self.pan_by(dx, dy, cx);
            }
            return;
        }
        self.hover_at(local, cx);
    }

    /// The pointer is at `local` (pixels in the area, no button down): what is under it is hovered.
    fn hover_at(&mut self, local: (f64, f64), cx: &mut Context<Self>) {
        let hover = self.pick_at(local.0, local.1);
        let changed = hover != self.hover;
        self.hover = hover;
        self.pointer = Some(local);
        // Over nothing there is nothing to redraw; over a shape the tooltip follows the pointer.
        if changed || hover.is_some() {
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else { return };
        if !drag.moved && self.selectable {
            let (sx, sy) = self.local(event.position);
            if let Some(shape) = self.pick_at(sx, sy).and_then(|index| self.set.as_ref()?.shapes().get(index as usize)) {
                let row = shape.row as usize;
                self.selected_row = Some(shape.row);
                cx.emit(MapEvent::Select(row));
            }
        }
        cx.notify();
    }

    fn on_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(16.0));
        let factor = (1.0 - f64::from(f32::from(delta.y)) * WHEEL_ZOOM_PER_PX).clamp(0.5, 2.0);
        let anchor = self.local(event.position);
        self.zoom_by(factor, Some(anchor), cx);
    }

    fn on_pinch(&mut self, event: &PinchEvent, cx: &mut Context<Self>) {
        let anchor = self.local(event.position);
        self.zoom_by((1.0 + f64::from(event.delta)).clamp(0.5, 2.0), Some(anchor), cx);
    }

    /// `(title, coordinates)` of the tooltip: the shape under the pointer and where the pointer is.
    pub(in crate::app) fn tooltip(&self) -> Option<(String, String)> {
        let set = self.set.as_ref()?;
        let shape = set.shapes().get(self.hover? as usize)?;
        let (sx, sy) = self.pointer?;
        let kind = shape.kind.label();
        let title = if self.selectable {
            t!("map.tooltip_row", row = shape.row as usize + 1, kind = kind).into_owned()
        } else if set.len() > 1 {
            let part = self.hover? as usize + 1;
            t!("map.tooltip_part", part = part, count = set.len(), kind = kind).into_owned()
        } else {
            kind.to_owned()
        };
        // A point says where it is; anything else, where the pointer is on it.
        let (x, y) = match shape.kind {
            Kind::Point => (shape.bbox[0], shape.bbox[1]),
            _ => super::pick::data_at(self.space, &self.view, sx, sy),
        };
        // Digits that the pixel size can tell apart, and one more.
        let per_pixel = match self.space {
            Space::Raw => 1.0 / self.view.scale,
            Space::Mercator => 1.0 / (self.view.scale * crate::geo::view::EARTH_RADIUS.to_radians()),
        };
        let decimals = tick_decimals(per_pixel).min(10);
        Some((title, format!("{}, {}", crate::geo::view::format_number(x, decimals), crate::geo::view::format_number(y, decimals))))
    }

    fn axes(&self) -> Axes {
        match self.set.as_ref() {
            Some(set) if set.is_geographic() => Axes { x: "lon", y: "lat" },
            _ => Axes { x: "x", y: "y" },
        }
    }

    /// One line under the drawing: how much is shown, in what reference system, what was left out.
    pub(in crate::app) fn status(&self) -> String {
        let Some(set) = self.set.as_ref() else { return String::new() };
        let shapes = if set.len() == 1 { t!("map.status_shapes_one") } else { t!("map.status_shapes_other", count = set.len()) };
        let mut parts = vec![shapes.into_owned()];
        if let Some(srid) = set.srid() {
            parts.push(format!("SRID {srid}"));
        }
        if set.skipped() > 0 {
            parts.push(t!("map.status_skipped", count = set.skipped()).into_owned());
        }
        if self.osm && set.tile_projection().is_none() && !set.is_empty() {
            parts.push(t!("map.status_no_tiles").into_owned());
        }
        parts.join(" · ")
    }

    fn controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let button = |id: &'static str, path: &'static str, tooltip: std::borrow::Cow<'static, str>| {
            Button::new(id)
                .icon(Icon::empty().path(path).size(px(13.0)))
                .with_size(Size::XSmall)
                .compact()
                .ghost()
                .tooltip(tooltip)
                .debug_selector(move || id.into())
        };
        div()
            .absolute()
            .top(px(6.0))
            .right(px(6.0))
            .flex()
            .gap(px(2.0))
            .p(px(2.0))
            .rounded(px(5.0))
            .bg(Rgba { a: 0.88, ..theme::chrome() })
            .border_1()
            .border_color(theme::border())
            // The controls are not part of the map: a press on them never starts a pan.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(button("map-zoom-in", "icons/plus.svg", t!("map.zoom_in")).on_click(cx.listener(|this, _, _, cx| this.zoom_by(BUTTON_ZOOM, None, cx))))
            .child(button("map-zoom-out", "icons/minus.svg", t!("map.zoom_out")).on_click(cx.listener(|this, _, _, cx| this.zoom_by(1.0 / BUTTON_ZOOM, None, cx))))
            .child(button("map-fit", "icons/maximize.svg", t!("map.fit")).on_click(cx.listener(|this, _, _, cx| this.fit_to_data(cx))))
    }
}

impl Render for MapView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let area = self.area.get();
        let (width, height) = (f64::from(f32::from(area.size.width)), f64::from(f32::from(area.size.height)));
        if width > 1.0 && height > 1.0 {
            self.view.width = width;
            self.view.height = height;
            if self.needs_fit && self.set.as_ref().is_some_and(|set| !set.is_empty()) {
                self.fit();
            }
        }
        let id = cx.entity_id().as_u64();
        let measured = width > 1.0 && height > 1.0;
        let tiles = if measured { self.tile_elements(window, cx) } else { Vec::new() };
        let tooltip = self.tooltip().map(|(title, coordinates)| {
            let (px_x, px_y) = self.pointer.unwrap_or((0.0, 0.0));
            // Stay inside the area: flip to the left of / above the pointer near the right / bottom edge.
            let left = if px_x + 190.0 > width { px_x - 180.0 } else { px_x + 12.0 };
            let top = if px_y + 60.0 > height { px_y - 46.0 } else { px_y + 14.0 };
            div()
                .debug_selector(|| "map-tooltip".into())
                .absolute()
                .left(px(left as f32))
                .top(px(top as f32))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(4.0))
                .bg(theme::chrome())
                .border_1()
                .border_color(theme::border_strong())
                .text_size(px(11.0))
                .text_color(theme::text())
                .child(div().child(title))
                .child(div().text_color(theme::text_muted()).child(coordinates))
        });
        let frame = self.set.as_ref().map(|set| Frame {
            set: set.clone(),
            view: self.view,
            space: self.space,
            hover: self.hover,
            selected_row: self.selected_row,
            axes: self.axes(),
            scratch: self.scratch.clone(),
            stats: self.stats.clone(),
        });
        let entity = cx.entity_id();
        let measure = self.area.clone();
        let drawing = canvas(
            move |bounds, _, cx| {
                // A resized area draws again (and fits, until the user has taken over).
                if measure.replace(bounds).size != bounds.size {
                    cx.notify(entity);
                }
            },
            move |bounds, _, window, cx| {
                if let Some(frame) = &frame {
                    draw::paint(frame, bounds, window, cx);
                }
            },
        )
        .absolute()
        .size_full();
        let dragging = self.drag.as_ref().is_some_and(|drag| drag.moved);
        let over_shape = self.hover.is_some() && self.selectable;
        let loading = self.set.is_none() && self.notice.is_none();
        let empty = self.set.as_ref().is_some_and(|set| set.is_empty());
        let message = self
            .notice
            .clone()
            .or_else(|| loading.then(|| t!("map.loading").into_owned()))
            .or_else(|| {
                empty.then(|| {
                    self.set
                        .as_ref()
                        .and_then(|set| set.first_issue())
                        .map(|(_, issue)| t!("map.cannot_draw", why = super::issue_text(issue)).into_owned())
                        .unwrap_or_else(|| t!("map.nothing_to_draw").into_owned())
                })
            });
        let status = self.status();
        let attribution = self.tile_layer_active();
        let focused = self.focus_handle.is_focused(window);
        if !focused {
            // A weak clone of a handle: no allocation.
            self.focus_before = window.focused(cx).map(|handle| handle.downgrade());
        }
        div()
            .id(("map-view", id))
            .debug_selector(|| "map-view".into())
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(theme::background())
            .when(dragging, |this| this.cursor_grabbing())
            .when(!dragging && over_shape, |this| this.cursor_pointer())
            .when(!dragging && !over_shape, |this| this.cursor_grab())
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event, window, cx| this.on_key_down(event, window, cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, event, window, cx| this.on_mouse_down(event, window, cx)))
            .on_mouse_move(cx.listener(|this, event, _, cx| this.on_mouse_move(event, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, event, _, cx| this.on_mouse_up(event, cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, event, _, cx| this.on_mouse_up(event, cx)))
            .on_scroll(cx.listener(|this, event, _, cx| this.on_scroll(event, cx)))
            .on_pinch(cx.listener(|this, event, _, cx| this.on_pinch(event, cx)))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !hovered && (this.hover.is_some() || this.pointer.is_some()) {
                    this.hover = None;
                    this.pointer = None;
                    cx.notify();
                }
            }))
            .children(tiles)
            .child(drawing)
            .children(message.map(|text| {
                div()
                    .debug_selector(|| "map-message".into())
                    .absolute()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(12.0))
                    .text_size(px(12.0))
                    .text_color(theme::text_muted())
                    .child(text)
            }))
            .child(self.controls(cx))
            // The focus ring: drawn over the map, it takes no mouse events.
            .when(focused, |this| {
                this.child(div().debug_selector(|| "map-focus".into()).absolute().size_full().border_1().border_color(theme::accent()))
            })
            .child(
                div()
                    .debug_selector(|| "map-status".into())
                    .absolute()
                    .left(px(6.0))
                    .bottom(px(20.0))
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(3.0))
                    .bg(Rgba { a: 0.8, ..theme::chrome() })
                    .text_size(px(10.0))
                    .text_color(theme::text_muted())
                    .child(status),
            )
            .when(attribution, |this| {
                this.child(
                    div()
                        .debug_selector(|| "map-attribution".into())
                        .absolute()
                        .right(px(6.0))
                        .bottom(px(20.0))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(Rgba { a: 0.85, ..theme::chrome() })
                        .text_size(px(10.0))
                        .text_color(theme::text_muted())
                        .child(osm::ATTRIBUTION),
                )
            })
            .children(tooltip)
    }
}

#[cfg(test)]
impl MapView {
    pub(in crate::app) fn view_for_test(&self) -> View {
        self.view
    }

    /// Where the data point `(x, y)` is in the window (display space), for the captures.
    #[cfg_attr(not(feature = "bench"), allow(dead_code))]
    pub(in crate::app) fn window_point_for_test(&self, x: f64, y: f64) -> gpui::Point<gpui::Pixels> {
        let (sx, sy) = self.view.to_screen(x, y);
        self.area.get().origin + gpui::point(px(sx as f32), px(sy as f32))
    }

    pub(in crate::app) fn stats_for_test(&self) -> PaintStats {
        self.stats.get()
    }

    pub(in crate::app) fn tile_counts_for_test(&self) -> (usize, usize, usize) {
        (self.tiles.requests, self.tiles.probes, self.tiles.loaded_count())
    }

    pub(in crate::app) fn focus_handle_for_test(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub(in crate::app) fn tiles_for_test(&self) -> &TileLayer {
        &self.tiles
    }

    pub(in crate::app) fn tile_layer_for_test(&mut self) -> &mut TileLayer {
        &mut self.tiles
    }

    pub(in crate::app) fn space_for_test(&self) -> Space {
        self.space
    }

    pub(in crate::app) fn set_for_test(&self) -> Option<Arc<GeoSet>> {
        self.set.clone()
    }

}
