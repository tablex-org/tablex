//! Docking the side panels (the Value panel, the Error Log, the Query History's detail pane) by
//! dragging their header.
//!
//! The empty part of a docked panel's header is a gpui drag source (`panel_drag_source`, the way a
//! workspace tab is: the ghost lives exactly as long as gpui's active drag). Over a pane's content
//! the pointer picks a place (`panel_zone_at`): the right edge is Right, the bottom edge Bottom, the
//! rest Popup (at the pointer when dropped); over a tab strip it is Tab. The zone shows as an overlay
//! while the drag is over it. A drop calls `AppRoot::move_panel`, the one function that moves a
//! panel to a place (the panels' place menus call it too). A drag released outside the app's window
//! (gpui still delivers the release there) puts the panel in a window of its own, and Escape cancels
//! the drag. A press that does not move, or a drop on the place the panel already has, changes
//! nothing. A popup and a panel in a window keep their own move: only docked panels and panels in a
//! tab are dragged (a drag cannot cross windows).

use super::*;
use crate::panes::PaneId;
use gpui::SharedString;
use crate::workspace::TabDropTarget;
use results::placement::PanelPlace;

/// Share of a pane's content, from its right and bottom edges, that docks the panel there.
const EDGE_BAND: f32 = 0.3;

/// A panel that can be dragged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum DraggedPanel {
    /// The Value panel of this result tab.
    CellDetail(u64),
    ErrorLog,
    History,
}

impl DraggedPanel {
    /// The places the panel's menu offers: the History pane is in a tab already.
    fn places(self) -> &'static [PanelPlace] {
        const ALL: [PanelPlace; 5] =
            [PanelPlace::Right, PanelPlace::Bottom, PanelPlace::Popup, PanelPlace::Window, PanelPlace::Tab];
        match self {
            Self::History => &ALL[..4],
            _ => &ALL,
        }
    }

    fn ghost(self) -> (SharedString, &'static str) {
        match self {
            Self::CellDetail(_) => (t!("grid.value").into_owned().into(), "icons/frame.svg"),
            Self::ErrorLog => (t!("menu.error_log").into_owned().into(), "icons/triangle-alert.svg"),
            Self::History => (t!("history.pane_title").into_owned().into(), "icons/list-ordered.svg"),
        }
    }
}

/// gpui drag payload of a panel.
#[derive(Clone)]
pub(in crate::app) struct PanelDrag {
    panel: DraggedPanel,
}

impl PanelDrag {
    pub(in crate::app) fn panel(&self) -> DraggedPanel {
        self.panel
    }
}

/// Drag ghost: a small chip with the panel's icon and name.
struct PanelDragGhost {
    title: SharedString,
    icon: &'static str,
    /// Where the header was grabbed, from its top left: gpui draws the ghost at the pointer minus this,
    /// so the chip is pushed back by it to sit at the pointer instead of far left of it on a wide header.
    grab: gpui::Point<gpui::Pixels>,
}

impl Render for PanelDragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let chip = div()
            .h(px(28.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded(px(6.0))
            .bg(theme::surface())
            .border_1()
            .border_color(theme::accent())
            .text_size(px(12.0))
            .text_color(theme::text())
            .shadow_md()
            .child(Icon::empty().path(self.icon).size(px(13.0)).text_color(theme::text_muted()))
            .child(self.title.clone());
        div().pl(self.grab.x + px(10.0)).pt((self.grab.y - px(14.0)).max(px(0.0))).child(chip)
    }
}

/// Where a dragged panel would go: a zone of a pane's content, or (Tab) the strip of the pane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::app) struct PanelHover {
    pub(in crate::app) pane: PaneId,
    pub(in crate::app) place: PanelPlace,
    /// The pane's content (or, for Tab, its strip) the zone is of.
    pub(in crate::app) bounds: gpui::Bounds<gpui::Pixels>,
}

/// The drag in progress.
#[derive(Default)]
pub(in crate::app) struct PanelDragUi {
    /// The panel dragged, from the drag start until a drop, Escape or the release of gpui's ghost.
    panel: Option<DraggedPanel>,
    pub(in crate::app) hover: Option<PanelHover>,
    /// Where the pointer last was (also outside the window), and the window's size: a release outside
    /// the window opens the panel's window.
    last: Option<gpui::Point<gpui::Pixels>>,
    viewport: gpui::Size<gpui::Pixels>,
}

impl PanelDragUi {
    pub(in crate::app) fn dragging(&self) -> bool {
        self.panel.is_some()
    }
}

/// Where the pointer over a pane's content (`bounds`) would put the panel: the nearer of the right
/// and bottom edges when it is within `EDGE_BAND` of one, else Popup.
pub(in crate::app) fn panel_zone_at(bounds: gpui::Bounds<gpui::Pixels>, position: gpui::Point<gpui::Pixels>) -> PanelPlace {
    let (width, height) = (f32::from(bounds.size.width).max(1.0), f32::from(bounds.size.height).max(1.0));
    let right_gap = (width - f32::from(position.x - bounds.left())) / width;
    let bottom_gap = (height - f32::from(position.y - bounds.top())) / height;
    if right_gap.min(bottom_gap) >= EDGE_BAND {
        PanelPlace::Popup
    } else if right_gap <= bottom_gap {
        PanelPlace::Right
    } else {
        PanelPlace::Bottom
    }
}

/// The overlay of a zone, as a child of the pane's (relative) content.
pub(in crate::app) fn panel_drop_overlay(hover: PanelHover, cx: &gpui::App) -> impl IntoElement {
    let (width, height) = (f32::from(hover.bounds.size.width), f32::from(hover.bounds.size.height));
    let keep = 1.0 - EDGE_BAND;
    let (left, top, w, h) = match hover.place {
        PanelPlace::Right => (width * keep, 0.0, width * EDGE_BAND, height),
        PanelPlace::Bottom => (0.0, height * keep, width, height * EDGE_BAND),
        _ => (0.0, 0.0, width * keep, height * keep),
    };
    let slug = hover.place.slug();
    div()
        .debug_selector(move || format!("panel-drop-overlay-{slug}"))
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(w))
        .h(px(h))
        .rounded(px(4.0))
        .bg(gpui_component::ActiveTheme::theme(cx).drop_target)
        .border_1()
        .border_color(theme::accent())
}

/// Makes `element` (the empty part of a panel's header) the drag source of `panel`.
pub(in crate::app) fn panel_drag_source<E: gpui::StatefulInteractiveElement>(
    element: E,
    root: gpui::WeakEntity<AppRoot>,
    panel: DraggedPanel,
) -> E {
    element.on_drag(PanelDrag { panel }, move |drag, grab, window, cx| {
        let panel = drag.panel;
        let viewport = window.viewport_size();
        let release_root = root.clone();
        let _ = root.update(cx, |this, _| {
            this.shell.panel_drag = PanelDragUi { panel: Some(panel), viewport, ..Default::default() };
        });
        let (title, icon) = panel.ghost();
        cx.new(|cx| {
            // The ghost lives exactly as long as gpui's active drag: its release ends ours, on drop,
            // Escape and release outside the window alike.
            cx.on_release(move |_, app| {
                let _ = release_root.update(app, |this, cx| this.panel_drag_ended(cx));
            })
            .detach();
            PanelDragGhost { title, icon, grab }
        })
    })
}

impl AppRoot {
    /// Where `panel` is now.
    pub(in crate::app) fn panel_place(&self, panel: DraggedPanel, cx: &gpui::App) -> PanelPlace {
        match panel {
            DraggedPanel::CellDetail(tab_id) => self
                .tab_cell_detail(tab_id)
                .map_or(PanelPlace::Right, |state| results::detail_view::panel_place_of(state.placement)),
            DraggedPanel::ErrorLog => self.error_log_place().panel_place(),
            DraggedPanel::History => self
                .history
                .view
                .as_ref()
                .map_or(PanelPlace::Right, |view| crate::app::history::panel_place(view.read(cx).place())),
        }
    }

    /// Moves `panel` to `place`: the one function the place menus and a drag-and-drop go through. A
    /// place the panel does not offer, or the one it has, does nothing.
    pub(in crate::app) fn move_panel(&mut self, panel: DraggedPanel, place: PanelPlace, cx: &mut Context<Self>) {
        if !panel.places().contains(&place) {
            return;
        }
        match panel {
            DraggedPanel::CellDetail(tab_id) => {
                self.set_cell_detail_placement(tab_id, results::detail_view::cell_detail_placement_of(place), cx)
            }
            DraggedPanel::ErrorLog => self.set_error_log_place(crate::settings::ErrorLogPlace::from_panel_place(place), cx),
            DraggedPanel::History => self.set_history_place(crate::app::history::history_place(place), cx),
        }
    }

    /// The tab `panel` is shown in, when its place is Tab.
    fn panel_tab(&self, panel: DraggedPanel) -> Option<u64> {
        match panel {
            DraggedPanel::CellDetail(tab_id) => self.cell_detail_host(tab_id),
            DraggedPanel::ErrorLog => self.error_log.tab,
            DraggedPanel::History => None,
        }
    }

    /// Puts the popup of `panel` at the pointer (its top centre under it).
    fn place_panel_popup_at(&mut self, panel: DraggedPanel, at: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let top_left = |size: (f32, f32)| (f32::from(at.x) - size.0 / 2.0, f32::from(at.y) - 16.0);
        match panel {
            DraggedPanel::CellDetail(tab_id) => {
                if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                    let geometry = &mut runtime.cell_detail.popup.geometry;
                    geometry.position = Some(top_left(geometry.size));
                }
                self.notify_tab(tab_id, cx);
            }
            DraggedPanel::ErrorLog => {
                let geometry = &mut self.error_log.popup.geometry;
                geometry.position = Some(top_left(geometry.size));
                self.notify_chrome(cx);
            }
            DraggedPanel::History => {
                if let Some(view) = self.history.view.clone() {
                    view.update(cx, |view, cx| view.set_popup_position(top_left(view.popup_size()), cx));
                }
            }
        }
    }

    /// The panel can be dropped on `pane`: the Value panel's own tab (or its Value tab) docks beside
    /// the grid it follows, the History pane in the History tab, the Error Log anywhere.
    fn panel_fits_pane(&self, panel: DraggedPanel, pane: PaneId) -> bool {
        let Some(active) = self.workspace.pane_active_tab(pane).map(|tab| (tab.id, tab.kind)) else {
            return false;
        };
        match panel {
            DraggedPanel::CellDetail(tab_id) => active.0 == tab_id || self.cell_detail_host(tab_id) == Some(active.0),
            DraggedPanel::ErrorLog => true,
            DraggedPanel::History => active.1 == TabKind::History,
        }
    }

    /// The pointer of a drag moved (runs for every pane and strip, with the pane's bounds, also while
    /// the pointer is elsewhere): tracks it and the zone it is over.
    pub(in crate::app) fn panel_drag_moved(
        &mut self,
        panel: DraggedPanel,
        pane: PaneId,
        bounds: gpui::Bounds<gpui::Pixels>,
        strip: bool,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let ui = &mut self.shell.panel_drag;
        if ui.panel != Some(panel) {
            return;
        }
        ui.last = Some(position);
        let place = if !bounds.contains(&position) {
            None
        } else if strip {
            Some(PanelPlace::Tab)
        } else if self.panel_fits_pane(panel, pane) {
            Some(panel_zone_at(bounds, position))
        } else {
            None
        };
        let current = self.panel_place(panel, cx);
        let next = place
            .filter(|place| *place != current && panel.places().contains(place))
            .map(|place| PanelHover { pane, place, bounds });
        let ui = &mut self.shell.panel_drag;
        // Only a change of zone re-renders (moving inside one zone is free); another pane or strip
        // that the pointer is not over does not take the hover away.
        let ours = ui.hover.is_some_and(|hover| hover.pane == pane && (hover.place == PanelPlace::Tab) == strip);
        if (next.is_some() || ours) && ui.hover != next {
            ui.hover = next;
            self.notify_pane_views(cx);
        }
    }

    /// A drop on a pane's content: into the zone the pointer was over.
    pub(in crate::app) fn drop_panel_on_pane(&mut self, panel: DraggedPanel, cx: &mut Context<Self>) {
        let at = self.shell.panel_drag.last;
        let hover = self.finish_panel_drag(panel);
        if let Some(hover) = hover.filter(|hover| hover.place != PanelPlace::Tab) {
            self.move_panel(panel, hover.place, cx);
            if let (PanelPlace::Popup, Some(at)) = (hover.place, at) {
                self.place_panel_popup_at(panel, at, cx);
            }
        }
        self.notify_pane_views(cx);
    }

    /// A drop on a pane's tab strip: the panel opens in a tab of that pane.
    pub(in crate::app) fn drop_panel_on_strip(&mut self, panel: DraggedPanel, pane: PaneId, cx: &mut Context<Self>) {
        let hover = self.finish_panel_drag(panel);
        if hover.is_some_and(|hover| hover.place == PanelPlace::Tab && hover.pane == pane) {
            self.move_panel(panel, PanelPlace::Tab, cx);
            if let Some(tab) = self.panel_tab(panel) {
                self.finish_tab_drop(tab, TabDropTarget::End(pane), cx);
            }
        }
        self.notify_pane_views(cx);
    }

    /// The drag is over: forgets it and gives the zone it was over.
    fn finish_panel_drag(&mut self, panel: DraggedPanel) -> Option<PanelHover> {
        let ui = &mut self.shell.panel_drag;
        if ui.panel != Some(panel) {
            return None;
        }
        ui.panel = None;
        ui.hover.take()
    }

    /// gpui released the ghost: the drop, Escape or the release outside the pane areas has happened
    /// (a drop or Escape ended our drag first). A release outside the app's window opens the panel's
    /// window.
    fn panel_drag_ended(&mut self, cx: &mut Context<Self>) {
        let ui = &mut self.shell.panel_drag;
        let outside = ui.last.is_some_and(|at| !gpui::Bounds::new(gpui::Point::default(), ui.viewport).contains(&at));
        let panel = ui.panel.take();
        let had_hover = ui.hover.take().is_some();
        if let Some(panel) = panel.filter(|_| outside) {
            self.move_panel(panel, PanelPlace::Window, cx);
        }
        if had_hover || panel.is_some() {
            self.notify_pane_views(cx);
        }
    }

    /// Escape: cancels a panel drag. Returns whether there was one.
    pub(in crate::app) fn cancel_panel_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let ui = &mut self.shell.panel_drag;
        if ui.panel.take().is_none() {
            return false;
        }
        ui.hover = None;
        cx.stop_active_drag(window);
        self.notify_pane_views(cx);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_near_the_right_or_bottom_edge_docks_there_and_elsewhere_floats() {
        let bounds = gpui::Bounds::new(gpui::point(px(100.0), px(50.0)), gpui::size(px(1000.0), px(800.0)));
        let at = |x: f32, y: f32| panel_zone_at(bounds, gpui::point(px(x), px(y)));
        assert_eq!(at(500.0, 300.0), PanelPlace::Popup);
        assert_eq!(at(1090.0, 300.0), PanelPlace::Right);
        assert_eq!(at(500.0, 840.0), PanelPlace::Bottom);
        // A corner goes to the nearer edge (the bottom here: it is 10 of 800 away, the right 200 of 1000).
        assert_eq!(at(900.0, 840.0), PanelPlace::Bottom);
        assert_eq!(at(1090.0, 700.0), PanelPlace::Right);
        // The band is a share of the size, so a wide pane keeps a wide right zone.
        assert_eq!(at(850.0, 300.0), PanelPlace::Right);
        assert_eq!(at(750.0, 300.0), PanelPlace::Popup);
    }

    #[test]
    fn the_history_pane_has_no_tab_place_the_others_have_five() {
        assert_eq!(DraggedPanel::History.places().len(), 4);
        assert!(!DraggedPanel::History.places().contains(&PanelPlace::Tab));
        assert_eq!(DraggedPanel::ErrorLog.places().len(), 5);
        assert_eq!(DraggedPanel::CellDetail(1).places().len(), 5);
    }
}
