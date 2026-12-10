//! The Diagram presentation of the Explain plan: the boxes and edges of `plan_diagram` drawn by ONE
//! `canvas()` (a plan has far too many nodes for an element each), with pan, zoom and Fit from the ER
//! diagram's `Viewport`. Only the boxes and edges inside the view are visited; below a size a box is a
//! tinted rectangle, and below another the edges go, so a plan of 10 000 nodes stays one cheap frame.
//!
//! The selection and the collapsed nodes are the Tree's (`PlanView`): a click selects the node the tree
//! selects, the arrow keys are the tree's (`plan_key`), a double click collapses, and the detail pane is
//! the same pane. Nothing here keeps a second copy of them. What is kept per tab is the layout (until
//! the plan or its collapsed nodes change) and the viewport.

use super::super::*;
use super::diagram::export::{rasterize, ExportFormat};
use super::diagram::layout::{DiagramPoint, DiagramRect, Viewport};
use super::plan_diagram::{box_text, tint, Edge, Labels, PlanLayout, BOX_H, BOX_W};
use crate::plan_view::{fmt_share, PlanView};
use gpui::{canvas, point, size, Bounds, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, PinchEvent, Pixels, Rgba, ScrollEvent, SharedString, TextAlign, TruncateFrom};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

/// Margin kept round the plan by Fit, in pixels.
const FIT_PADDING: f32 = 24.0;
/// The zoom a plan opens at, when it does not fit whole at it or more: its boxes carry all their text.
const DETAIL_ZOOM: f32 = 0.7;
/// A Fit never enlarges a plan past its natural size.
const FIT_MAX_ZOOM: f32 = 1.0;
/// The toolbar's zoom buttons.
const ZOOM_STEP: f32 = 1.25;
/// One pixel of Ctrl / Cmd wheel zooms by this fraction.
const WHEEL_ZOOM_PER_PX: f32 = 0.0025;
/// From this zoom up a box shows its text.
const TEXT_ZOOM: f32 = 0.5;
/// From this zoom up a box that is too small for its text still names its operation, in a small fixed size.
const TITLE_ZOOM: f32 = 0.28;
const TITLE_FONT: f32 = 9.0;
/// Below this zoom a box is a tinted rectangle without a rounded outline.
const OUTLINE_ZOOM: f32 = 0.12;
/// Below this zoom the edges are not drawn: they would be a smear.
const EDGE_ZOOM: f32 = 0.03;
const TOOLBAR_HEIGHT: f32 = 32.0;
/// Children of the selected box whose edges are highlighted (a fan-out of thousands is not worth the paths).
const MAX_HIGHLIGHTED: usize = 256;

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(in crate::app) struct PaintStats {
    pub(in crate::app) boxes: usize,
    pub(in crate::app) edges: usize,
    /// Boxes that drew their text.
    pub(in crate::app) texts: usize,
    /// Boxes that carry the misestimate marker.
    pub(in crate::app) flagged: usize,
    /// The plan node drawn as selected.
    pub(in crate::app) selected: Option<usize>,
    /// Edges drawn in the accent: those of the selected box to its parent and its children.
    pub(in crate::app) highlighted: usize,
    /// Time the paint closure took, in nanoseconds.
    pub(in crate::app) nanos: u128,
}

#[cfg(test)]
thread_local! {
    /// What the last frame of the diagram drew (tests prove that only the boxes in view are).
    pub(in crate::app) static PLAN_PAINT: Cell<PaintStats> = const { Cell::new(PaintStats { boxes: 0, edges: 0, texts: 0, flagged: 0, selected: None, highlighted: 0, nanos: 0 }) };
}

/// What a tab keeps of its plan diagram.
pub(in crate::app) struct DiagramState {
    layout: Option<Arc<PlanLayout>>,
    pub(in crate::app) viewport: Viewport,
    /// Where the canvas was drawn, measured by the canvas.
    pub(in crate::app) area: Rc<Cell<Bounds<Pixels>>>,
    /// The user has not panned or zoomed: the plan is fitted again when its size or the area changes.
    auto_fit: bool,
    needs_fit: bool,
    /// Fit (the button) was pressed: the whole plan is shown, not the opening view.
    whole: bool,
    /// The area the viewport was last fitted to.
    fitted: gpui::Size<Pixels>,
    /// The plan (`PlanView::id`) the state belongs to.
    plan: u64,
    /// A plan node to bring into view at the next frame (the selection moved by a key).
    reveal: Option<usize>,
    /// The mouse position of the last step of a pan drag.
    pan: Option<gpui::Point<Pixels>>,
    /// What the last export said.
    pub(in crate::app) notice: Option<(String, bool)>,
}

impl Default for DiagramState {
    fn default() -> Self {
        Self {
            layout: None,
            viewport: Viewport { origin: DiagramPoint::default(), zoom: 1.0, min_zoom: Viewport::SCHEMA_MIN_ZOOM },
            area: Rc::default(),
            auto_fit: true,
            needs_fit: true,
            whole: false,
            fitted: gpui::Size::default(),
            plan: 0,
            reveal: None,
            pan: None,
            notice: None,
        }
    }
}

impl DiagramState {
    /// The layout in use (tests).
    #[cfg(test)]
    pub(in crate::app) fn layout(&self) -> Option<Arc<PlanLayout>> {
        self.layout.clone()
    }

    /// The area is measured and the viewport fitted to it (tests wait for this).
    #[cfg(test)]
    pub(in crate::app) fn is_fitted(&self) -> bool {
        self.layout.is_some() && !self.needs_fit && self.size().is_some()
    }

    /// The whole plan is in view since Fit (tests).
    #[cfg(test)]
    pub(in crate::app) fn is_whole(&self) -> bool {
        self.whole && self.is_fitted()
    }

    /// Whether a pan drag is going on (tests).
    #[cfg(test)]
    pub(in crate::app) fn is_panning(&self) -> bool {
        self.pan.is_some()
    }

    /// Takes over the viewport as a user's pan and zoom would (tests).
    #[cfg(test)]
    pub(in crate::app) fn set_viewport(&mut self, viewport: Viewport) {
        self.viewport = viewport;
        self.auto_fit = false;
    }

    /// Starts over for another plan, keeping the canvas the area is measured on.
    fn reset(&mut self, plan: u64) {
        *self = Self { area: self.area.clone(), plan, ..Self::default() };
    }

    fn size(&self) -> Option<(f32, f32)> {
        let size = self.area.get().size;
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        (width > 1.0 && height > 1.0).then_some((width, height))
    }
}

/// The viewport that shows all of `bounds` in a `width` x `height` area. The zoom may go as low as the
/// plan needs; the zoom range of the viewport then reaches down to it.
fn fit(bounds: DiagramRect, width: f32, height: f32) -> Viewport {
    let zoom = if bounds.width > 0.0 && bounds.height > 0.0 {
        ((width - 2.0 * FIT_PADDING).max(1.0) / bounds.width)
            .min((height - 2.0 * FIT_PADDING).max(1.0) / bounds.height)
            .clamp(1e-4, FIT_MAX_ZOOM)
    } else {
        1.0
    };
    Viewport {
        origin: DiagramPoint {
            x: bounds.x + bounds.width / 2.0 - width / 2.0 / zoom,
            y: bounds.y + bounds.height / 2.0 - height / 2.0 / zoom,
        },
        zoom,
        min_zoom: zoom.min(Viewport::SCHEMA_MIN_ZOOM),
    }
}

/// The view a plan opens in: the whole plan when it fits at [`DETAIL_ZOOM`] or more, so that its boxes carry
/// their text; else the plan at [`DETAIL_ZOOM`] with its root at the left and the root's column centred, for
/// the user to pan along. (Fit, the button, is [`fit`]: always the whole plan.)
fn opening(bounds: DiagramRect, root: DiagramRect, width: f32, height: f32) -> Viewport {
    let whole = fit(bounds, width, height);
    if whole.zoom >= DETAIL_ZOOM {
        return whole;
    }
    let zoom = DETAIL_ZOOM;
    // A plan that is not too tall for the area is centred on its height, a taller one on its root.
    let middle = if bounds.height * zoom <= height - 2.0 * FIT_PADDING { bounds.y + bounds.height / 2.0 } else { root.center().y };
    Viewport {
        origin: DiagramPoint { x: bounds.x - FIT_PADDING / zoom, y: middle - height / 2.0 / zoom },
        zoom,
        // Down to the whole plan, so the user can zoom out to it.
        min_zoom: whole.min_zoom,
    }
}

/// Pans `viewport` the least that puts `rect` inside its `width` x `height` area (with a margin).
/// `true` when it moved.
fn reveal(viewport: &mut Viewport, rect: DiagramRect, width: f32, height: f32) -> bool {
    let visible = viewport.visible_rect(width, height);
    let margin = 16.0 / viewport.zoom;
    let step = |start: f32, end: f32, low: f32, high: f32| {
        if start < low + margin {
            start - margin - low
        } else if end > high - margin {
            end + margin - high
        } else {
            0.0
        }
    };
    let dx = step(rect.x, rect.right(), visible.x, visible.right());
    let dy = step(rect.y, rect.bottom(), visible.y, visible.bottom());
    viewport.origin.x += dx;
    viewport.origin.y += dy;
    dx != 0.0 || dy != 0.0
}

fn blend(over: Rgba, under: Rgba, amount: f32) -> Rgba {
    let mix = |over: f32, under: f32| over * amount + under * (1.0 - amount);
    Rgba { r: mix(over.r, under.r), g: mix(over.g, under.g), b: mix(over.b, under.b), a: 1.0 }
}

impl AppRoot {
    /// The layout of the tab's plan: the cached one while the plan and its collapsed nodes are the same.
    /// Lays out on the UI thread: it is a pass over the visible nodes of plain arithmetic (see
    /// `plan_diagram`), about a millisecond for 10 000 nodes.
    fn plan_diagram_layout(&mut self, tab_id: u64) -> Option<Arc<PlanLayout>> {
        let view = self.workspace.runtime(tab_id)?.plan.as_ref()?;
        let key = (view.id, view.revision());
        if let Some(layout) = self.view(tab_id).plan_diagram.layout.clone().filter(|layout| layout.key == key) {
            return Some(layout);
        }
        let layout = Arc::new(PlanLayout::build(view));
        let state = &mut self.view_mut(tab_id).plan_diagram;
        if state.plan != key.0 {
            state.reset(key.0);
        }
        // Fitted until the user takes over; a collapse or an expand re-fits what is still fitted.
        state.needs_fit |= state.auto_fit;
        state.layout = Some(layout.clone());
        Some(layout)
    }

    /// Applies a pending Fit and a pending reveal once the area is known.
    fn settle_plan_diagram(&mut self, tab_id: u64, layout: &PlanLayout) {
        let state = &mut self.view_mut(tab_id).plan_diagram;
        let Some((width, height)) = state.size() else {
            return;
        };
        let area = state.area.get().size;
        if state.auto_fit && area != state.fitted {
            state.needs_fit = true;
        }
        if state.needs_fit {
            state.viewport = if state.whole || layout.len() == 0 {
                fit(layout.bounds(), width, height)
            } else {
                opening(layout.bounds(), layout.rect(0), width, height)
            };
            state.needs_fit = false;
            state.fitted = area;
        }
        if let Some(node) = state.reveal.take() {
            if let Some(position) = layout.position_of(node) {
                if reveal(&mut state.viewport, layout.rect(position), width, height) {
                    state.auto_fit = false;
                }
            }
        }
    }

    /// Brings the node into view at the next frame of the diagram.
    pub(in crate::app) fn reveal_in_plan_diagram(&mut self, tab_id: u64, node: usize) {
        self.view_mut(tab_id).plan_diagram.reveal = Some(node);
    }

    /// The diagram's point under a window position.
    fn plan_diagram_point(&self, tab_id: u64, position: gpui::Point<Pixels>) -> DiagramPoint {
        let state = &self.view(tab_id).plan_diagram;
        let origin = state.area.get().origin;
        state.viewport.to_diagram(DiagramPoint { x: f32::from(position.x - origin.x), y: f32::from(position.y - origin.y) })
    }

    pub(in crate::app) fn plan_diagram_press(&mut self, tab_id: u64, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.view_mut(tab_id).plan_focus(cx).focus(window, cx);
        let Some(layout) = self.view(tab_id).plan_diagram.layout.clone() else {
            return;
        };
        let at = self.plan_diagram_point(tab_id, event.position);
        match layout.hit(at) {
            Some(position) => {
                let node = layout.node_index(position);
                self.select_plan_node(tab_id, node, cx);
                // The box was clicked where it is: it stays there.
                self.view_mut(tab_id).plan_diagram.reveal = None;
                if event.click_count >= 2 {
                    self.toggle_plan_node(tab_id, node, cx);
                }
            }
            None => {
                self.view_mut(tab_id).plan_diagram.pan = Some(event.position);
                self.notify_tab(tab_id, cx);
            }
        }
    }

    pub(in crate::app) fn plan_diagram_drag(&mut self, tab_id: u64, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let state = &mut self.view_mut(tab_id).plan_diagram;
        let Some(last) = state.pan else {
            return;
        };
        if event.pressed_button == Some(MouseButton::Left) {
            let delta = event.position - last;
            state.viewport.pan(f32::from(delta.x), f32::from(delta.y));
            state.auto_fit = false;
            state.pan = Some(event.position);
        } else {
            state.pan = None;
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn plan_diagram_release(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.view_mut(tab_id).plan_diagram.pan.take().is_some() {
            self.notify_tab(tab_id, cx);
        }
    }

    /// Zooms by `factor` round `anchor` (a point of the area; its middle when `None`).
    pub(in crate::app) fn plan_diagram_zoom(&mut self, tab_id: u64, factor: f32, anchor: Option<DiagramPoint>, cx: &mut Context<Self>) {
        let state = &mut self.view_mut(tab_id).plan_diagram;
        let anchor = anchor.or_else(|| state.size().map(|(width, height)| DiagramPoint { x: width / 2.0, y: height / 2.0 }));
        if let Some(anchor) = anchor {
            state.viewport.zoom_at(factor, anchor);
            state.auto_fit = false;
            self.notify_tab(tab_id, cx);
        }
    }

    pub(in crate::app) fn plan_diagram_fit(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let state = &mut self.view_mut(tab_id).plan_diagram;
        state.needs_fit = true;
        state.auto_fit = true;
        state.whole = true;
        self.notify_tab(tab_id, cx);
    }

    fn plan_diagram_scroll(&mut self, tab_id: u64, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(16.0));
        if event.modifiers.platform || event.modifiers.control {
            let origin = self.view(tab_id).plan_diagram.area.get().origin;
            let anchor = DiagramPoint { x: f32::from(event.position.x - origin.x), y: f32::from(event.position.y - origin.y) };
            let factor = (1.0 - f32::from(delta.y) * WHEEL_ZOOM_PER_PX).clamp(0.5, 2.0);
            self.plan_diagram_zoom(tab_id, factor, Some(anchor), cx);
        } else {
            let state = &mut self.view_mut(tab_id).plan_diagram;
            state.viewport.pan(f32::from(delta.x), f32::from(delta.y));
            state.auto_fit = false;
            self.notify_tab(tab_id, cx);
        }
    }

    fn plan_diagram_pinch(&mut self, tab_id: u64, event: &PinchEvent, cx: &mut Context<Self>) {
        let origin = self.view(tab_id).plan_diagram.area.get().origin;
        let anchor = DiagramPoint { x: f32::from(event.position.x - origin.x), y: f32::from(event.position.y - origin.y) };
        self.plan_diagram_zoom(tab_id, (1.0 + event.delta).clamp(0.5, 2.0), Some(anchor), cx);
    }

    /// Export: asks for a file, then renders the SVG (and the PNG from it) off the UI thread. The ER
    /// diagram's flow, which also logs a failure; the notice shows in the toolbar.
    pub(in crate::app) fn export_plan_diagram(&mut self, tab_id: u64, format: ExportFormat, cx: &mut Context<Self>) {
        let Some(layout) = self.view(tab_id).plan_diagram.layout.clone() else {
            return;
        };
        let stem = self
            .workspace
            .runtime(tab_id)
            .and_then(|runtime| runtime.plan.as_ref())
            .map_or("plan".to_owned(), |view| format!("{}-plan", view.dialect.name()));
        let labels = Labels::current();
        let write = move |path: &std::path::Path| {
            let svg = layout.svg(&labels);
            let bytes = match format {
                ExportFormat::Png => rasterize(&svg).map_err(|error| error.to_string())?,
                _ => svg.into_bytes(),
            };
            super::chart::write_beside(path, &bytes).map_err(|error| error.to_string())
        };
        self.export_diagram_file(tab_id, format.file_name(&stem), format.label().to_owned(), write, cx);
    }

    /// The notice of an export, shown in the diagram's toolbar.
    pub(in crate::app) fn show_plan_notice(&mut self, tab_id: u64, text: String, error: bool, cx: &mut Context<Self>) {
        self.view_mut(tab_id).plan_diagram.notice = Some((text, error));
        self.notify_tab(tab_id, cx);
    }

    /// The diagram with its toolbar, and the detail pane of the selected node beside it.
    pub(in crate::app) fn render_plan_diagram(&mut self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let focus = self.view_mut(tab_id).plan_focus(cx);
        let Some(layout) = self.plan_diagram_layout(tab_id) else {
            return div().into_any_element();
        };
        self.settle_plan_diagram(tab_id, &layout);
        // What a resize of the area re-renders: the tab's results, else the whole window.
        let surface = self.view(tab_id).surface.as_ref().map_or_else(|| cx.entity_id(), gpui::Entity::entity_id);
        let state = &self.view(tab_id).plan_diagram;
        let (viewport, area, panning) = (state.viewport, state.area.clone(), state.pan.is_some());
        let Some(view) = self.workspace.runtime(tab_id).and_then(|runtime| runtime.plan.as_ref()) else {
            return div().into_any_element();
        };
        let selected = view.selected.and_then(|node| layout.position_of(node));
        let drawing = plan_canvas(layout.clone(), viewport, selected, area, surface);
        let empty = layout.len() == 0;
        let body = div()
            .id(("plan-diagram", tab_id))
            .debug_selector(|| "plan-diagram".into())
            .key_context("PlanView")
            .track_focus(&focus)
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(theme::background())
            .when(panning, |this| this.cursor_grabbing())
            .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                if this.plan_key(tab_id, event.keystroke.key.as_str(), cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, window, cx| this.plan_diagram_press(tab_id, event, window, cx)))
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| this.plan_diagram_drag(tab_id, event, cx)))
            .on_mouse_up(MouseButton::Left, cx.listener(move |this, _, _, cx| this.plan_diagram_release(tab_id, cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(move |this, _, _, cx| this.plan_diagram_release(tab_id, cx)))
            .on_scroll(cx.listener(move |this, event: &ScrollEvent, _, cx| this.plan_diagram_scroll(tab_id, event, cx)))
            .on_pinch(cx.listener(move |this, event: &PinchEvent, _, cx| this.plan_diagram_pinch(tab_id, event, cx)))
            .child(drawing)
            .when(empty, |this| {
                this.child(
                    div()
                        .absolute()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme::text_muted())
                        .child(t!("explain.diagram_empty")),
                )
            });
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .child(div().flex_1().min_w_0().flex().flex_col().child(self.render_plan_diagram_toolbar(tab_id, viewport.zoom, cx)).child(body))
            .child(self.render_plan_detail(view))
            .into_any_element()
    }

    fn render_plan_diagram_toolbar(&self, tab_id: u64, zoom: f32, cx: &mut Context<Self>) -> AnyElement {
        let icon_button = |id: &'static str, path: &'static str, tooltip: SharedString| {
            Button::new((id, tab_id))
                .icon(Icon::empty().path(path).size(px(14.0)))
                .with_size(Size::Small)
                .compact()
                .ghost()
                .tooltip(tooltip)
                .debug_selector(move || id.into())
        };
        let percent = zoom * 100.0;
        let label = if percent < 10.0 { format!("{percent:.1}%") } else { format!("{percent:.0}%") };
        let notice = self.view(tab_id).plan_diagram.notice.clone();
        let root = cx.entity().downgrade();
        div()
            .debug_selector(|| "plan-diagram-toolbar".into())
            .h(px(TOOLBAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .bg(theme::grid_header())
            .border_b_1()
            .border_color(theme::border())
            .text_size(px(12.0))
            .child(icon_button("plan-diagram-zoom-out", "icons/minus.svg", ts!("explain.zoom_out")).on_click(cx.listener(move |this, _, _, cx| {
                this.plan_diagram_zoom(tab_id, 1.0 / ZOOM_STEP, None, cx)
            })))
            .child(
                div()
                    .debug_selector(|| "plan-diagram-zoom-label".into())
                    .w(px(48.0))
                    .flex()
                    .justify_center()
                    .text_color(theme::text_muted())
                    .child(label),
            )
            .child(icon_button("plan-diagram-zoom-in", "icons/plus.svg", ts!("explain.zoom_in")).on_click(cx.listener(move |this, _, _, cx| {
                this.plan_diagram_zoom(tab_id, ZOOM_STEP, None, cx)
            })))
            .child(
                icon_button("plan-diagram-fit", "icons/maximize.svg", ts!("explain.fit"))
                    .on_click(cx.listener(move |this, _, _, cx| this.plan_diagram_fit(tab_id, cx))),
            )
            .child(
                Button::new(("plan-diagram-export", tab_id))
                    .icon(Icon::empty().path("icons/download.svg").size(px(14.0)))
                    .label(t!("diagram.export"))
                    .dropdown_caret(true)
                    .with_size(Size::Small)
                    .compact()
                    .ghost()
                    .tooltip(t!("diagram.export_tip"))
                    .debug_selector(|| "plan-diagram-export".into())
                    .dropdown_menu(move |menu, _, _| {
                        [ExportFormat::Svg, ExportFormat::Png].into_iter().fold(menu, |menu, format| {
                            let root = root.clone();
                            menu.item(PopupMenuItem::new(format.label()).icon(menu_icon(format.icon())).on_click(move |_, _, app| {
                                let _ = root.update(app, |this, cx| this.export_plan_diagram(tab_id, format, cx));
                            }))
                        })
                    }),
            )
            .children(notice.map(|(text, error)| {
                div()
                    .debug_selector(|| "plan-diagram-notice".into())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(if error { theme::danger() } else { theme::text_muted() })
                    .child(text)
            }))
            .into_any_element()
    }
}

/// The one canvas of the diagram: measures the area (a resized area re-renders the tab, which re-fits)
/// and paints the boxes and edges inside the viewport.
fn plan_canvas(
    layout: Arc<PlanLayout>,
    viewport: Viewport,
    selected: Option<usize>,
    area: Rc<Cell<Bounds<Pixels>>>,
    surface: gpui::EntityId,
) -> impl IntoElement {
    let labels = Labels::current();
    canvas(
        move |bounds, _, cx| {
            if area.replace(bounds).size != bounds.size {
                cx.notify(surface);
            }
        },
        move |bounds, _, window, cx| paint_plan(&layout, viewport, selected, &labels, bounds, window, cx),
    )
    .absolute()
    .size_full()
}

/// A piece of an edge: a filled rectangle `thickness` wide between two window points that share a row or a
/// column.
fn segment(window: &mut Window, from: (f32, f32), to: (f32, f32), thickness: f32, color: Rgba) {
    let (left, top) = (from.0.min(to.0), from.1.min(to.1));
    let (width, height) = ((from.0 - to.0).abs(), (from.1 - to.1).abs());
    let bounds = if height > width {
        Bounds::new(point(px(left - thickness / 2.0), px(top)), size(px(thickness), px(height)))
    } else {
        Bounds::new(point(px(left), px(top - thickness / 2.0)), size(px(width), px(thickness)))
    };
    window.paint_quad(gpui::fill(bounds, color));
}

/// An elbow edge: out of the parent, along the channel, into the child.
fn paint_edge(window: &mut Window, edge: &Edge, to_pixels: &impl Fn(f32, f32) -> (f32, f32), thickness: f32, color: Rgba) {
    let (from, to) = (to_pixels(edge.from.x, edge.from.y), to_pixels(edge.to.x, edge.to.y));
    let channel = to_pixels(edge.channel, 0.0).0;
    segment(window, from, (channel, from.1), thickness, color);
    segment(window, (channel, from.1), (channel, to.1), thickness, color);
    segment(window, (channel, to.1), to, thickness, color);
}

/// A line of text of a box, cut with an ellipsis at `max_width`.
struct Text<'a> {
    text: &'a str,
    at: gpui::Point<Pixels>,
    max_width: Pixels,
    color: Rgba,
    weight: FontWeight,
    /// `at` is where the text ends, not where it starts.
    right: bool,
}

impl<'a> Text<'a> {
    fn new(text: &'a str, at: gpui::Point<Pixels>, max_width: Pixels, color: Rgba) -> Self {
        Self { text, at, max_width, color, weight: FontWeight::NORMAL, right: false }
    }

    fn medium(self) -> Self {
        Self { weight: FontWeight::MEDIUM, ..self }
    }

    fn right(self) -> Self {
        Self { right: true, ..self }
    }

    fn paint(self, font_size: Pixels, window: &mut Window, cx: &mut gpui::App) {
        if self.text.is_empty() {
            return;
        }
        let mut run = window.text_style().to_run(self.text.len());
        run.color = self.color.into();
        run.font.weight = self.weight;
        let runs = [run];
        let system = window.text_system().clone();
        let (text, runs) = {
            let mut wrapper = system.line_wrapper(runs[0].font.clone(), font_size);
            wrapper.truncate_line(SharedString::from(self.text.to_owned()), self.max_width, "…", &runs, TruncateFrom::End)
        };
        let line = system.shape_line(text, font_size, &runs, None);
        let origin = if self.right { point(self.at.x - line.width, self.at.y) } else { self.at };
        let _ = line.paint(origin, font_size * 1.3, TextAlign::Left, None, window, cx);
    }
}

/// Paints the edges and boxes of `layout` inside `viewport`.
fn paint_plan(layout: &PlanLayout, viewport: Viewport, selected: Option<usize>, labels: &Labels, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    #[cfg(test)]
    let started = std::time::Instant::now();
    #[cfg(test)]
    let mut stats = PaintStats::default();
    let zoom = viewport.zoom;
    let in_view = viewport.visible_rect(f32::from(bounds.size.width), f32::from(bounds.size.height));
    let to_window = |x: f32, y: f32| point(bounds.origin.x + px((x - viewport.origin.x) * zoom), bounds.origin.y + px((y - viewport.origin.y) * zoom));
    let to_pixels = |x: f32, y: f32| {
        (f32::from(bounds.origin.x) + (x - viewport.origin.x) * zoom, f32::from(bounds.origin.y) + (y - viewport.origin.y) * zoom)
    };

    let dark = theme::mode() == gpui_component::theme::ThemeMode::Dark;
    if zoom >= EDGE_ZOOM {
        let thickness = (1.2 * zoom).clamp(1.25, 2.0);
        // The faint text color is a quiet line on white and too quiet on the dark background.
        let color = if dark { theme::text_muted() } else { theme::text_faint() };
        for position in layout.edges_in(in_view) {
            if let Some(edge) = layout.edge(position) {
                paint_edge(window, &edge, &to_pixels, thickness, color);
                #[cfg(test)]
                {
                    stats.edges += 1;
                }
            }
        }
        // The edges of the selected box, over the rest, in the accent: to its parent and to its children.
        if let Some(chosen) = selected {
            for position in std::iter::once(chosen).chain(layout.children(chosen).take(MAX_HIGHLIGHTED)) {
                if let Some(edge) = layout.edge(position) {
                    paint_edge(window, &edge, &to_pixels, thickness + 1.0, theme::accent());
                    #[cfg(test)]
                    {
                        stats.highlighted += 1;
                    }
                }
            }
        }
    }

    let (surface, accent, warning) = (theme::surface(), theme::accent(), theme::warning());
    let outlined = zoom >= OUTLINE_ZOOM;
    let font_size = px(11.0 * zoom);
    let pad = 10.0 * zoom;
    for position in layout.boxes_in(in_view) {
        let rect = layout.rect(position);
        let node = layout.node(position);
        let origin = to_window(rect.x, rect.y);
        let extent = size(px((BOX_W * zoom).max(1.0)), px((BOX_H * zoom).max(1.0)));
        let box_bounds = Bounds::new(origin, extent);
        let chosen = selected == Some(position);
        let fill = blend(accent, surface, tint(layout.share(position), dark));
        let (radius, border, border_color) = if chosen {
            (px(4.0 * zoom), px(2.0), accent)
        } else if outlined {
            (px(4.0 * zoom), px(1.0), theme::border())
        } else {
            (px(0.0), px(0.0), theme::border())
        };
        window.paint_quad(gpui::quad(box_bounds, radius, fill, border, border_color, gpui::BorderStyle::default()));
        let flagged = PlanView::is_misestimated(node);
        if flagged {
            window.paint_quad(gpui::fill(Bounds::new(origin, size(px((3.0 * zoom).max(1.0)), extent.height)), warning));
        }
        #[cfg(test)]
        {
            stats.boxes += 1;
            stats.flagged += usize::from(flagged);
            if chosen {
                stats.selected = Some(layout.node_index(position));
            }
        }
        if zoom < TEXT_ZOOM {
            if zoom >= TITLE_ZOOM {
                let at = point(origin.x + px(4.0), origin.y + (extent.height - px(TITLE_FONT * 1.3)) / 2.0);
                let hidden = layout.hidden(position).map(|under| format!("+{under}")).unwrap_or_default();
                let room = extent.width - px(8.0) - if hidden.is_empty() { px(0.0) } else { px(24.0) };
                Text::new(&node.operation, at, room, theme::text()).paint(px(TITLE_FONT), window, cx);
                let end = point(origin.x + extent.width - px(4.0), at.y);
                Text::new(&hidden, end, px(24.0), theme::text_muted()).right().paint(px(TITLE_FONT), window, cx);
            }
            continue;
        }
        let text = box_text(node, labels);
        let inner = px(BOX_W * zoom - 2.0 * pad);
        let left = origin.x + px(pad);
        let line = |index: f32| point(left, origin.y + px((6.0 + 14.0 * index) * zoom));
        // Right of the operation: the node's share, as the tree's cost bar says it.
        let share = if layout.plan_has_shares() { fmt_share(layout.share(position)) } else { String::new() };
        let share_width = px(34.0 * zoom);
        let right = origin.x + px((BOX_W - 8.0) * zoom);
        let title = inner - if share.is_empty() { px(0.0) } else { share_width };
        Text::new(text.operation, line(0.0), title, theme::text()).medium().paint(font_size, window, cx);
        Text::new(&share, point(right, line(0.0).y), share_width, theme::text_muted()).right().paint(font_size, window, cx);
        if let Some(object) = text.object {
            Text::new(object, line(1.0), inner, theme::text_muted()).paint(font_size, window, cx);
        }
        if let Some(estimated) = &text.estimated {
            Text::new(estimated, line(2.0), inner, theme::text_muted()).paint(font_size, window, cx);
        }
        if let Some(actual) = &text.actual {
            let color = if flagged { warning } else { theme::text() };
            Text::new(actual, line(3.0), inner, color).paint(font_size, window, cx);
        }
        if let Some(under) = layout.hidden(position) {
            let badge = format!("+{under}");
            let at = point(right, origin.y + px((BOX_H - 18.0) * zoom));
            Text::new(&badge, at, px(40.0 * zoom), theme::text_muted()).right().paint(font_size, window, cx);
        }
        #[cfg(test)]
        {
            stats.texts += 1;
        }
    }
    #[cfg(test)]
    {
        stats.nanos = started.elapsed().as_nanos();
        PLAN_PAINT.with(|paint| paint.set(stats));
    }
}
