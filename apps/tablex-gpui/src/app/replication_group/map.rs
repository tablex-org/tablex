//! The polygon status map of the selected group: a node box per node, one bowed arc per
//! directed pair with an arrowhead at the subscriber, colored from the group's last
//! recorded check — green OK, orange warning, red critical, grey not checked. Clicking a
//! box opens its connection; Check now runs the health reads on every node and records
//! the run, which recolors the map.
//!
//! The layout adapts to the canvas size. While the free circle radius stays above
//! `COMPACT_RADIUS` the nodes sit on a circle (node 0 at the top, then clockwise). Below
//! it the map switches to a compact layout that keeps the arrows short on small
//! viewports: two nodes face each other across the shortest axis that fits, three nodes
//! take two corners of one side with the last centered on the opposite side, four nodes
//! sit on the corners, and five or more fill a grid.
//!
//! The rendering reuses the app's diagram idiom without its layout engine: one canvas
//! paints all arcs and arrowheads and reports its size (asking for a re-render when it
//! changes), and the boxes are absolutely positioned divs over it, computed from the
//! same layout geometry. Paths paint in window coordinates, so the layout is
//! computed in the canvas's own space and moved by the canvas's origin. A link's color is its subscriber's level: the
//! subscription lives on the subscriber, so its apply errors show there. The geometry
//! is pure and unit-tested below; the canvas only turns it into paths.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use gpui::{AnyElement, Rgba, Window};

use super::super::dashboard::replication::Level;
use super::super::dashboard::SessionSource;
use super::super::*;
use super::model::{NodeId, PendingAction};
use super::discover::PendingEndpoint;
use super::groups::{now, GroupsView};
use crate::ui;
use super::monitor;

/// The width and height of a node box.
const BOX_W: f32 = 150.0;
const BOX_H: f32 = 54.0;
/// The arrowhead's length and half-width.
const HEAD: f32 = 10.0;
const HEAD_HALF: f32 = 4.0;
/// The bow of an arc as a fraction of its chord: the same value bows A→B and B→A to
/// opposite sides, so a mutual pair renders as two lanes.
const BOW: f32 = 0.15;
/// The gap between a box's edge and where its arcs start and end.
const GAP: f32 = 6.0;
/// The room the circle leaves around itself for the boxes and the arcs' bows.
const MARGIN: f32 = 100.0;
/// The smallest circle radius, so a tiny map area still separates the boxes.
const MIN_RADIUS: f32 = 40.0;
/// The free circle radius below which the polygon crowds the boxes and the compact
/// layouts take over: under this the circle's chords are barely wider than a box.
const COMPACT_RADIUS: f32 = 150.0;
/// The inset the compact layouts keep from the canvas edges.
const COMPACT_MARGIN: f32 = 16.0;
/// The clear arrow room between the two boxes of the compact two-node layout.
const COMPACT_ARROW: f32 = 48.0;
/// The arc bow in the compact layouts: flatter than the circle's, so long chords
/// (corner to corner) do not bow out of the canvas.
const COMPACT_BOW: f32 = 0.08;
/// The arc's stroke width.
const STROKE: f32 = 1.5;

/// One box of a diagram: the node, its display name, and its stroke color.
pub(super) struct DiagramNode {
    pub(super) id: NodeId,
    pub(super) name: String,
    pub(super) color: Rgba,
    /// Clicking the box opens its connection; unknown nodes have none to open.
    pub(super) openable: bool,
}

/// The data one diagram renders: the size cell its canvas measures into, the boxes,
/// and the directed arcs as (from index, to index, color). The saved-group map builds
/// this from the selected row and its last run; the discovery draft builds it
/// from the detection — known nodes and their edges, unknown nodes and the pending
/// links to them, every stroke muted because no health run has colored them yet.
pub(super) struct DiagramData {
    pub(super) size: Rc<Cell<(f32, f32)>>,
    pub(super) nodes: Vec<DiagramNode>,
    pub(super) arcs: Vec<(usize, usize, Rgba)>,
    /// The debug-selector prefix of the boxes ("replication-map-node-").
    pub(super) selector: &'static str,
}

/// One publication name as the last run recorded it.
#[derive(Debug, Clone)]
pub(in crate::app) struct RecordedPublication {
    pub(in crate::app) name: String,
}

/// One subscription name as the last run recorded it.
#[derive(Debug, Clone)]
pub(in crate::app) struct RecordedSubscription {
    pub(in crate::app) name: String,
}

/// The recorded publication and subscription names used to recognize a named cluster.
#[derive(Debug, Clone)]
pub(in crate::app) struct NodeObjects {
    pub(in crate::app) publications: Vec<RecordedPublication>,
    pub(in crate::app) subscriptions: Vec<RecordedSubscription>,
}

/// The map's reading of one recorded run: its outcome, per-node levels, and the
/// recorded objects used by named-cluster matching.
#[derive(Debug, Clone)]
pub(in crate::app) struct RunStatus {
    pub(in crate::app) outcome: String,
    /// (connection_id, database) -> level, from the run's result JSON.
    pub(in crate::app) levels: HashMap<(String, String), Level>,
    /// (connection_id, database) -> the objects recorded for that node. Runs recorded
    /// before publication/subscription history have no entry.
    pub(in crate::app) objects: HashMap<(String, String), NodeObjects>,
}

/// Parses the levels and publication/subscription names in a recorded run. A result
/// that does not parse reads as a run with no levels or objects.
pub(in crate::app) fn parse_run(run: &engine_storage::replication::GroupRun) -> RunStatus {
    let mut levels = HashMap::new();
    let mut objects = HashMap::new();
    if let Ok(serde_json::Value::Array(nodes)) = serde_json::from_str(&run.result_json) {
        for node in nodes {
            let connection_id = node.get("connection_id").and_then(|value| value.as_str()).unwrap_or_default().to_string();
            let database = node.get("database").and_then(|value| value.as_str()).unwrap_or_default().to_string();
            let level = match node.get("level").and_then(|value| value.as_str()) {
                Some("Normal") => Some(Level::Normal),
                Some("Warn") => Some(Level::Warn),
                Some("Crit") => Some(Level::Crit),
                _ => None,
            };
            let key = (connection_id, database);
            if let Some(level) = level {
                levels.insert(key.clone(), level);
            }
            // Older runs have no object lists and therefore no entry here.
            if node.get("publications").is_some() || node.get("subscription_list").is_some() {
                let publications = node
                    .get("publications")
                    .and_then(|value| value.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                Some(RecordedPublication {
                                    name: item.get("name")?.as_str()?.to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let subscriptions = node
                    .get("subscription_list")
                    .and_then(|value| value.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| {
                                Some(RecordedSubscription {
                                    name: item.get("name")?.as_str()?.to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                objects.insert(key, NodeObjects { publications, subscriptions });
            }
        }
    }
    RunStatus { outcome: run.outcome.clone(), levels, objects }
}

/// Whether the map area is small enough that the circle crowds the boxes: the compact
/// layouts take over below [`COMPACT_RADIUS`] of free radius.
fn is_compact(width: f32, height: f32, count: usize) -> bool {
    count > 1 && width.min(height) / 2.0 - MARGIN < COMPACT_RADIUS
}

/// The center of each node box. Large areas keep the circle — node 0 at the top, then
/// clockwise; small areas switch to the compact layouts, which spend the long axis
/// instead of insulating a circle inside the short one, keeping the arrows short.
fn node_centers(width: f32, height: f32, count: usize) -> Vec<(f32, f32)> {
    if is_compact(width, height, count) {
        compact_centers(width, height, count)
    } else {
        circle_centers(width, height, count)
    }
}

/// The circle layout: node 0 at the top, then clockwise. The radius leaves room for
/// the boxes and the arcs' bows.
fn circle_centers(width: f32, height: f32, count: usize) -> Vec<(f32, f32)> {
    let center = (width / 2.0, height / 2.0);
    let radius = (width.min(height) / 2.0 - MARGIN).max(MIN_RADIUS);
    (0..count)
        .map(|index| {
            let angle = (-90.0f32).to_radians() + (360.0f32).to_radians() * index as f32 / count.max(1) as f32;
            (center.0 + radius * angle.cos(), center.1 + radius * angle.sin())
        })
        .collect()
}

/// The compact layouts for small map areas. Two nodes sit centered with a fixed arrow
/// room, preferring the short axis and falling back to the long one when the short one
/// cannot fit; three take two corners of one long side with the last centered on the
/// opposite side; four take the corners, clockwise from the top left; five or more fill
/// a grid that follows the box's aspect.
fn compact_centers(width: f32, height: f32, count: usize) -> Vec<(f32, f32)> {
    let cx = width / 2.0;
    let cy = height / 2.0;
    let tall = height > width;
    match count {
        2 => {
            let along_x_fits = width >= 2.0 * BOX_W + COMPACT_ARROW + 2.0 * COMPACT_MARGIN;
            let along_y_fits = height >= 2.0 * BOX_H + COMPACT_ARROW + 2.0 * COMPACT_MARGIN;
            // Prefer the short axis; fall back to the long one (same fixed gap, so the
            // arrow stays short) when the short axis cannot fit the two boxes.
            let along_x = if tall { along_x_fits } else { !along_y_fits && along_x_fits };
            let gap = if along_x { BOX_W + COMPACT_ARROW } else { BOX_H + COMPACT_ARROW };
            if along_x {
                vec![(cx - gap / 2.0, cy), (cx + gap / 2.0, cy)]
            } else {
                vec![(cx, cy - gap / 2.0), (cx, cy + gap / 2.0)]
            }
        }
        3 => {
            // Two nodes take the corners of one long side, the last sits centered on
            // the opposite side: a triangle, so no arc passes behind a third box.
            let ix = COMPACT_MARGIN + BOX_W / 2.0;
            let iy = COMPACT_MARGIN + BOX_H / 2.0;
            if tall {
                vec![(ix, iy), (ix, height - iy), (width - ix, cy)]
            } else {
                vec![(ix, iy), (width - ix, iy), (cx, height - iy)]
            }
        }
        4 => vec![
            (COMPACT_MARGIN + BOX_W / 2.0, COMPACT_MARGIN + BOX_H / 2.0),
            (width - COMPACT_MARGIN - BOX_W / 2.0, COMPACT_MARGIN + BOX_H / 2.0),
            (width - COMPACT_MARGIN - BOX_W / 2.0, height - COMPACT_MARGIN - BOX_H / 2.0),
            (COMPACT_MARGIN + BOX_W / 2.0, height - COMPACT_MARGIN - BOX_H / 2.0),
        ],
        _ => {
            // A grid that follows the box's aspect: more columns when wide, more rows
            // when tall, never more columns than the width fits boxes. Node 0 at the
            // top left, then row by row.
            let fit_cols = ((width - 2.0 * COMPACT_MARGIN) / BOX_W).floor().max(1.0) as usize;
            let cols = ((count as f32 * width / height.max(1.0)).sqrt().ceil() as usize).clamp(1, count).min(fit_cols);
            let rows = (count + cols - 1) / cols;
            let cell_w = (width - 2.0 * COMPACT_MARGIN) / cols as f32;
            let cell_h = (height - 2.0 * COMPACT_MARGIN) / rows as f32;
            (0..count)
                .map(|index| {
                    let row = index / cols;
                    let col = index % cols;
                    (COMPACT_MARGIN + cell_w * (col as f32 + 0.5), COMPACT_MARGIN + cell_h * (row as f32 + 0.5))
                })
                .collect()
        }
    }
}

/// The distance from a box's center to its edge along the unit direction, plus the
/// gap: where an arc leaves or enters the box.
fn rect_trim(direction: (f32, f32)) -> f32 {
    let tx = if direction.0.abs() > 1e-6 { BOX_W / 2.0 / direction.0.abs() } else { f32::INFINITY };
    let ty = if direction.1.abs() > 1e-6 { BOX_H / 2.0 / direction.1.abs() } else { f32::INFINITY };
    tx.min(ty) + GAP
}

/// One directed link: a quadratic arc between two box centers with an arrowhead at the
/// target end.
#[derive(Debug, Clone, Copy)]
struct LinkArc {
    start: (f32, f32),
    ctrl: (f32, f32),
    end: (f32, f32),
    head: [(f32, f32); 3],
}

/// The arc between two box centers. `bow` is a fraction of the chord, applied along the
/// chord's own perpendicular: the same value bows A→B and B→A to opposite sides.
fn arc_between(from: (f32, f32), to: (f32, f32), bow: f32) -> LinkArc {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let chord = (dx * dx + dy * dy).sqrt().max(1.0);
    let unit = (dx / chord, dy / chord);
    let perpendicular = (-unit.1, unit.0);
    let start = (from.0 + unit.0 * rect_trim(unit), from.1 + unit.1 * rect_trim(unit));
    let end = (to.0 - unit.0 * rect_trim((-unit.0, -unit.1)), to.1 - unit.1 * rect_trim((-unit.0, -unit.1)));
    let mid = ((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0);
    // The quadratic's midpoint sits at half the control offset: double it for the bow.
    let bend = bow * chord;
    let ctrl = (mid.0 + perpendicular.0 * bend * 2.0, mid.1 + perpendicular.1 * bend * 2.0);
    // The arrowhead points along the curve's end tangent (control → end).
    let tx = end.0 - ctrl.0;
    let ty = end.1 - ctrl.1;
    let tangent = (tx * tx + ty * ty).sqrt().max(1.0);
    let unit_t = (tx / tangent, ty / tangent);
    let head_perpendicular = (-unit_t.1, unit_t.0);
    let base = (end.0 - unit_t.0 * HEAD, end.1 - unit_t.1 * HEAD);
    let head = [
        end,
        (base.0 + head_perpendicular.0 * HEAD_HALF, base.1 + head_perpendicular.1 * HEAD_HALF),
        (base.0 - head_perpendicular.0 * HEAD_HALF, base.1 - head_perpendicular.1 * HEAD_HALF),
    ];
    LinkArc { start, ctrl, end, head }
}

/// Moves polygon points from the canvas's own space into window coordinates: painting
/// happens in window space, so every point carries the canvas's origin.
fn in_window(points: &[(f32, f32)], origin: (f32, f32)) -> Vec<(f32, f32)> {
    points.iter().map(|(x, y)| (x + origin.0, y + origin.1)).collect()
}

/// The level a node shows from a run: its own when the run read it, critical when the
/// run failed without reading it, none (grey) when there is no run or the run was
/// cancelled before reaching it.
fn node_level(run: Option<&RunStatus>, id: &NodeId) -> Option<Level> {
    let run = run?;
    match run.levels.get(&(id.connection_id.clone(), id.database.clone())) {
        Some(level) => Some(*level),
        None if run.outcome == "failed" => Some(Level::Crit),
        None => None,
    }
}

/// The color of a level: muted when there is nothing to show.
fn level_color(level: Option<Level>) -> Rgba {
    match level {
        None => theme::text_muted(),
        Some(Level::Normal) => theme::success(),
        Some(Level::Warn) => theme::warning(),
        Some(Level::Crit) => theme::danger(),
    }
}

/// The arcs and arrowheads of one paint, built in the canvas's prepaint and painted in
/// its paint pass.
#[derive(Default)]
struct MapScene {
    lines: Vec<(gpui::Path, Rgba)>,
    heads: Vec<(gpui::Path, Rgba)>,
}

impl MapScene {
    fn push(&mut self, arc: &LinkArc, color: Rgba) {
        let mut line = gpui::PathBuilder::stroke(px(STROKE));
        line.move_to(gpui::point(px(arc.start.0), px(arc.start.1)));
        line.curve_to(gpui::point(px(arc.end.0), px(arc.end.1)), gpui::point(px(arc.ctrl.0), px(arc.ctrl.1)));
        if let Ok(path) = line.build() {
            self.lines.push((path, color));
        }
        let mut head = gpui::PathBuilder::fill();
        head.move_to(gpui::point(px(arc.head[0].0), px(arc.head[0].1)));
        head.line_to(gpui::point(px(arc.head[1].0), px(arc.head[1].1)));
        head.line_to(gpui::point(px(arc.head[2].0), px(arc.head[2].1)));
        head.close();
        if let Ok(path) = head.build() {
            self.heads.push((path, color));
        }
    }

    fn paint(&mut self, window: &mut Window) {
        for (path, color) in self.lines.drain(..) {
            window.paint_path(path, color);
        }
        for (path, color) in self.heads.drain(..) {
            window.paint_path(path, color);
        }
    }
}

impl GroupsView {
    /// The saved cluster's central content: only the topology. Management lives in
    /// the sidebar.
    pub(in crate::app) fn topology_content(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.selected_row().is_some_and(|row| !row.body.nodes.is_empty()) {
            return self.map_area(cx);
        }
        div()
            .debug_selector(|| "replication-map-empty".into())
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .text_color(theme::text_muted())
            .child(t!("replication.map_empty"))
            .into_any_element()
    }

    /// The discovery draft's diagram: the detection's known nodes and edges, the
    /// unknown nodes and the pending links to them — known strokes in the accent,
    /// unknown ones muted, because no health run has colored them yet.
    fn live_diagram(&self) -> Option<DiagramData> {
        let live = self.live.as_ref()?;
        let detection = live.detection.as_ref()?;
        let mut nodes: Vec<DiagramNode> = Vec::new();
        for detected in &detection.nodes {
            let id = detected.node.clone();
            let name = self.node_name(&id.connection_id);
            nodes.push(DiagramNode { id, name, color: theme::accent(), openable: true });
        }
        for unknown in &detection.unknown {
            let id = NodeId { connection_id: unknown.id.clone(), database: unknown.database.clone().unwrap_or_else(|| "?".into()) };
            nodes.push(DiagramNode { id, name: unknown.id.clone(), color: theme::text_muted(), openable: false });
        }
        let index = |id: &NodeId| nodes.iter().position(|node| node.id == *id);
        let mut arcs: Vec<(usize, usize, Rgba)> = Vec::new();
        for edge in &detection.edges {
            if let (Some(from), Some(to)) = (index(&edge.publisher), index(&edge.subscriber)) {
                arcs.push((from, to, theme::accent()));
            }
        }
        let endpoint = |endpoint: &PendingEndpoint| match endpoint {
            PendingEndpoint::Known(id) => index(id),
            PendingEndpoint::Unknown(unknown_id) => nodes.iter().position(|node| node.id.connection_id == *unknown_id),
        };
        for pending in &detection.pending {
            if let (Some(from), Some(to)) = (endpoint(&pending.publisher), endpoint(&pending.subscriber)) {
                arcs.push((from, to, theme::text_muted()));
            }
        }
        Some(DiagramData { size: Rc::clone(&self.map_size), nodes, arcs, selector: "replication-map-node-" })
    }

    /// The map area: the discovery draft's diagram when one is seeded, else the
    /// selected group's, colored from its last run.
    pub(in crate::app) fn map_area(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.live_diagram().or_else(|| self.saved_diagram()) {
            Some(data) => {
                let diagram = self.diagram_area(&data, cx);
                div()
                    .id("replication-map-area")
                    .debug_selector(|| "replication-map-area".into())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .items_stretch()
                    .child(diagram)
                    .into_any_element()
            }
            None => div().flex_1().min_h_0().into_any_element(),
        }
    }

    /// The display name of a node's connection: its saved name, else the connection id.
    fn node_name(&self, connection_id: &str) -> String {
        self.targets
            .iter()
            .find(|target| target.connection_id == connection_id)
            .map(|target| target.name.clone())
            .unwrap_or_else(|| connection_id.to_string())
    }

    /// The saved-group diagram's data: the selected row's nodes and directed pairs,
    /// colored from its last recorded run.
    fn saved_diagram(&self) -> Option<DiagramData> {
        let row = self.selected_row()?;
        let run = self.runs.get(&row.id);
        let nodes = row
            .body
            .nodes
            .iter()
            .map(|node| {
                let id = node.id();
                let name = self.node_name(&id.connection_id);
                DiagramNode { color: level_color(node_level(run, &id)), id, name, openable: true }
            })
            .collect();
        let index = |id: &NodeId| row.body.nodes.iter().position(|node| node.id() == *id);
        let arcs = row
            .body
            .pairs()
            .iter()
            .filter_map(|pair| Some((index(&pair.publisher)?, index(&pair.subscriber)?, level_color(node_level(run, &pair.subscriber)))))
            .collect();
        Some(DiagramData { size: Rc::clone(&self.map_size), nodes, arcs, selector: "replication-map-node-" })
    }

    /// One diagram: a canvas that measures itself into `data.size`, asks for a re-render
    /// when its size changes, and paints the arcs; the boxes are positioned over it from
    /// the same layout geometry.
    pub(super) fn diagram_area(&self, data: &DiagramData, cx: &mut Context<Self>) -> AnyElement {
        let size = Rc::clone(&data.size);
        let entity = cx.entity_id();
        let count = data.nodes.len();
        let arcs = data.arcs.clone();
        let boxes = self.diagram_boxes(data, cx);
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                gpui::canvas(
                    move |bounds, _, cx| {
                        let width = f32::from(bounds.size.width);
                        let height = f32::from(bounds.size.height);
                        let old = size.replace((width, height));
                        if (old.0 - width).abs() > 0.5 || (old.1 - height).abs() > 0.5 {
                            cx.notify(entity);
                        }
                        // Painting is in window coordinates: the layout is computed in
                        // the canvas's own space, then moved to the canvas's origin.
                        let origin = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
                        let bow = if is_compact(width, height, count) { COMPACT_BOW } else { BOW };
                        let centers = in_window(&node_centers(width, height, count), origin);
                        let mut scene = MapScene::default();
                        for (from, to, color) in &arcs {
                            let arc = arc_between(centers[*from], centers[*to], bow);
                            scene.push(&arc, *color);
                        }
                        scene
                    },
                    |_, mut scene, window, _| scene.paint(window),
                )
                .absolute()
                .size_full(),
            )
            .children(boxes)
            .into_any_element()
    }

    /// The boxes of one diagram, positioned by the layout of its last measured size.
    /// Empty on the first frame, before the canvas has reported its size.
    fn diagram_boxes(&self, data: &DiagramData, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (width, height) = data.size.get();
        if width < 2.0 * MARGIN || height < 2.0 * MARGIN {
            return Vec::new();
        }
        let centers = node_centers(width, height, data.nodes.len());
        data.nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                let color = node.color;
                let (x, y) = centers[index];
                let selector = format!("{}{index}", data.selector);
                // The box is a positioned container: the click-to-open content fills it.
                let mut box_div = div()
                    .absolute()
                    .left(px(x - BOX_W / 2.0))
                    .top(px(y - BOX_H / 2.0))
                    .w(px(BOX_W))
                    .h(px(BOX_H))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(color)
                    .bg(theme::surface())
                    .debug_selector(move || selector.clone())
                    .id((data.selector, index));
                let mut content = div()
                    .id(("replication-map-node-content", index))
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .max_w_full()
                            .child(ui::status_dot(color).flex_shrink_0())
                            .child(div().truncate().text_size(px(11.5)).child(node.name.clone())),
                    )
                    .child(div().truncate().max_w_full().text_size(px(10.5)).text_color(theme::text_muted()).child(node.id.database.clone()));
                if node.openable {
                    let connection = node.id.connection_id.clone();
                    content = content.on_click(cx.listener(move |this, _, window, cx| this.open_node(&connection, window, cx)));
                }
                box_div = box_div.child(content);
                box_div.into_any_element()
            })
            .collect()
    }

    /// Checks an opened topology now, or queues one follow-up when another cluster's
    /// check is still running. The queue always uses the latest selection.
    pub(in crate::app) fn check_when_idle(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            self.check_queued = true;
            cx.notify();
        } else {
            self.check_now(cx);
        }
    }

    /// Runs the health checks of the selected group now and records the run: the same
    /// read-only work the scheduled monitor does, started by hand. The reload after it
    /// recolors the map from the fresh run. Closed node connections are opened first
    /// (auto-open) and the run is deferred until they answer. Once they are open, the
    /// same action refreshes the sidebar's publications and subscriptions.
    pub(in crate::app) fn check_now(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(row) = self.selected_row().map(|row| (row.id.clone(), row.body.clone())) else {
            return;
        };
        if !self.ensure_open(row.1.nodes.iter().map(|node| node.id().connection_id).collect(), PendingAction::CheckNow, cx) {
            return;
        }
        self.busy = Some("check");
        self.notice = None;
        cx.notify();
        // The sources are built on the UI thread: `AppRoot` is not `Send`.
        let nodes: Vec<(NodeId, Result<SessionSource, String>)> = row
            .1
            .nodes
            .iter()
            .map(|node| {
                let id = node.id();
                let source = self.source_for(&id.connection_id, cx);
                (id, source)
            })
            .collect();
        let group_id = row.0.clone();
        let refresh_cluster = group_id.clone();
        let db = self.db.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.task = Some(cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || monitor::run_health_work(&db, &group_id, "manual", now(), nodes, cancelled)).await
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                match result {
                    Ok(_) => this.reload(cx),
                    Err(message) => {
                        this.notice = Some(message.clone());
                        this.report_failure(message, cx);
                    }
                }
                // Health first, discovery second: the two scans do not compete for
                // sessions, and the sidebar objects follow the fresh recorded run.
                let _ = this.root.update(cx, |root, cx| root.refresh_replication_cluster(&refresh_cluster, cx));
                if std::mem::take(&mut this.check_queued) {
                    this.check_now(cx);
                }
                cx.notify();
            });
        }));
    }

    /// Opens a node box's connection through the app root, like the dashboard does.
    fn open_node(&mut self, connection: &str, window: &mut Window, cx: &mut Context<Self>) {
        let connection = connection.to_string();
        let _ = self.root.update(cx, |root, cx| root.open_dashboard(&connection, window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::replication_group::model::NodeId;

    /// The midpoint of the quadratic arc: a quarter of each end, half the control point.
    fn arc_midpoint(arc: &LinkArc) -> (f32, f32) {
        (0.25 * arc.start.0 + 0.5 * arc.ctrl.0 + 0.25 * arc.end.0, 0.25 * arc.start.1 + 0.5 * arc.ctrl.1 + 0.25 * arc.end.1)
    }

    fn id(connection: &str) -> NodeId {
        NodeId { connection_id: connection.into(), database: "shop".into() }
    }

    fn run(outcome: &str, levels: &[(&str, Level)]) -> RunStatus {
        RunStatus {
            outcome: outcome.to_string(),
            levels: levels.iter().map(|(connection, level)| ((connection.to_string(), "shop".to_string()), *level)).collect(),
            objects: HashMap::new(),
        }
    }

    #[test]
    fn node_zero_sits_at_the_top_and_the_rest_go_clockwise() {
        let centers = node_centers(600.0, 600.0, 3);
        assert_eq!(centers.len(), 3);
        // Node 0 at the top: same x as the center, above it.
        assert!((centers[0].0 - 300.0).abs() < 0.01, "{:?}", centers[0]);
        assert!(centers[0].1 < 300.0, "{:?}", centers[0]);
        // All on the same radius, 120 degrees apart.
        let radius = |point: (f32, f32)| ((point.0 - 300.0).powi(2) + (point.1 - 300.0).powi(2)).sqrt();
        assert!((radius(centers[0]) - radius(centers[1])).abs() < 0.01);
        assert!((radius(centers[1]) - radius(centers[2])).abs() < 0.01);
        // Clockwise: node 1 is to the right of the top, node 2 to the left.
        assert!(centers[1].0 > 300.0 && centers[2].0 < 300.0, "{centers:?}");
    }

    #[test]
    fn a_small_area_switches_to_the_compact_layouts() {
        assert!(is_compact(400.0, 300.0, 2));
        assert!(!is_compact(600.0, 600.0, 2));
        // Two nodes face each other across the short axis, centered, with a fixed
        // arrow room between the box edges.
        let two = node_centers(400.0, 300.0, 2);
        assert!((two[0].0 - 200.0).abs() < 0.01 && (two[1].0 - 200.0).abs() < 0.01, "{two:?}");
        assert!((two[0].1 + two[1].1 - 300.0).abs() < 0.01, "{two:?}");
        let edge = (two[0].1 - two[1].1).abs() - BOX_H;
        assert!((edge - COMPACT_ARROW).abs() < 0.01, "edge-to-edge {edge}");
        let ix = COMPACT_MARGIN + BOX_W / 2.0;
        let iy = COMPACT_MARGIN + BOX_H / 2.0;
        // Three nodes: two take the corners of one side, the last sits centered on the
        // opposite side — a triangle, so no arc passes behind a third box.
        let three = node_centers(400.0, 300.0, 3);
        let triangle = [(ix, iy), (400.0 - ix, iy), (200.0, 300.0 - iy)];
        for (got, want) in three.iter().zip(triangle) {
            assert!((got.0 - want.0).abs() < 0.01 && (got.1 - want.1).abs() < 0.01, "{three:?}");
        }
        // A tall canvas turns the triangle: the corners of the left side, the last
        // centered on the right side.
        let tall_three = node_centers(300.0, 400.0, 3);
        let tall_triangle = [(ix, iy), (ix, 400.0 - iy), (300.0 - ix, 200.0)];
        for (got, want) in tall_three.iter().zip(tall_triangle) {
            assert!((got.0 - want.0).abs() < 0.01 && (got.1 - want.1).abs() < 0.01, "{tall_three:?}");
        }
        // Four nodes take the corners, clockwise from the top left.
        let four = node_centers(400.0, 300.0, 4);
        let corners = [(ix, iy), (400.0 - ix, iy), (400.0 - ix, 300.0 - iy), (ix, 300.0 - iy)];
        for (got, want) in four.iter().zip(corners) {
            assert!((got.0 - want.0).abs() < 0.01 && (got.1 - want.1).abs() < 0.01, "{four:?}");
        }
        // Five or more fill a grid that stays inside the canvas.
        let five = node_centers(400.0, 300.0, 5);
        assert!(
            five.iter().all(|c| {
                c.0 >= COMPACT_MARGIN && c.0 <= 400.0 - COMPACT_MARGIN
                    && c.1 >= COMPACT_MARGIN && c.1 <= 300.0 - COMPACT_MARGIN
            }),
            "{five:?}"
        );
        // A large area keeps the circle.
        let large = node_centers(600.0, 600.0, 2);
        let radius = ((large[0].0 - 300.0).powi(2) + (large[0].1 - 300.0).powi(2)).sqrt();
        assert!((radius - 200.0).abs() < 0.01, "{large:?}");
    }

    #[test]
    fn the_trim_reaches_the_box_edge_along_the_direction() {
        assert!((rect_trim((1.0, 0.0)) - (BOX_W / 2.0 + GAP)).abs() < 0.01, "along x");
        assert!((rect_trim((0.0, 1.0)) - (BOX_H / 2.0 + GAP)).abs() < 0.01, "along y");
        let diagonal = rect_trim((0.5f32.sqrt(), 0.5f32.sqrt()));
        assert!(diagonal > BOX_H / 2.0 + GAP && diagonal < BOX_W / 2.0 + GAP, "diagonal: {diagonal}");
    }

    #[test]
    fn mutual_pairs_bow_to_opposite_sides_of_the_chord() {
        let from = (100.0, 100.0);
        let to = (500.0, 100.0);
        let forward = arc_between(from, to, BOW);
        let backward = arc_between(to, from, BOW);
        let chord_mid = (300.0, 100.0);
        let side = |arc: &LinkArc| {
            let mid = arc_midpoint(arc);
            // The chord is horizontal: the side is the sign of the y offset.
            (mid.1 - chord_mid.1).signum()
        };
        assert_eq!(side(&forward), 1.0, "forward bows down: {:?}", arc_midpoint(&forward));
        assert_eq!(side(&backward), -1.0, "backward bows up: {:?}", arc_midpoint(&backward));
    }

    #[test]
    fn the_arc_starts_and_ends_outside_the_boxes() {
        let from = (100.0, 100.0);
        let to = (500.0, 100.0);
        let arc = arc_between(from, to, BOW);
        let start_distance = ((arc.start.0 - from.0).powi(2) + (arc.start.1 - from.1).powi(2)).sqrt();
        let end_distance = ((arc.end.0 - to.0).powi(2) + (arc.end.1 - to.1).powi(2)).sqrt();
        assert!(start_distance >= BOX_H / 2.0 + GAP, "start clear of the box: {start_distance}");
        assert!(end_distance >= BOX_H / 2.0 + GAP, "end clear of the box: {end_distance}");
        // The arrowhead sits at the end, pointing along the tangent.
        assert_eq!(arc.head[0], arc.end);
    }

    #[test]
    fn a_node_without_a_run_is_grey_and_a_failed_run_marks_the_unread_critical() {
        let node = id("conn-a");
        assert_eq!(node_level(None, &node), None, "never checked");
        let ok = run("ok", &[("conn-a", Level::Warn)]);
        assert_eq!(node_level(Some(&ok), &node), Some(Level::Warn));
        assert_eq!(node_level(Some(&ok), &id("conn-b")), None, "an ok run read every node");
        let failed = run("failed", &[("conn-a", Level::Normal)]);
        assert_eq!(node_level(Some(&failed), &id("conn-b")), Some(Level::Crit), "the failed run could not read conn-b");
        let cancelled = run("cancelled", &[("conn-a", Level::Normal)]);
        assert_eq!(node_level(Some(&cancelled), &id("conn-b")), None, "a cancelled run did not reach conn-b");
    }

    #[test]
    fn polygon_points_move_into_window_space_by_the_canvas_origin() {
        let points = in_window(&[(10.0, 20.0), (30.0, 40.0)], (100.0, 200.0));
        assert_eq!(points, vec![(110.0, 220.0), (130.0, 240.0)]);
    }

    #[test]
    fn a_run_parses_its_result_json_and_survives_a_broken_one() {
        let group_run = |result_json: &str| engine_storage::replication::GroupRun {
            id: 0,
            group_id: "g".into(),
            kind: "health".into(),
            started_at: 1.0,
            duration_ms: 5,
            outcome: "ok".into(),
            started_by: "manual".into(),
            result_json: result_json.into(),
            message: "2 nodes checked, worst: warning".into(),
        };
        let parsed = parse_run(&group_run(
            r#"[{"connection_id":"conn-a","database":"shop","level":"Warn","subscriptions":2,"notes":["subscription sub_a: the subscription is disabled"],"publications":[{"name":"shop_pub","all_tables":true,"tables":null}],"subscription_list":[{"name":"sub_a","enabled":false,"ongoing":false}],"senders":1,"sequences":[{"schema":"public","name":"my_seq","last_value":42,"increment_by":3}],"origins":[{"external_id":"origin_1","remote_lsn":"0/1000","local_lsn":"0/2000"}],"tables":[{"schema":"public","name":"orders","rows":1234}]}]"#,
        ));
        assert_eq!(parsed.levels.get(&("conn-a".to_string(), "shop".to_string())), Some(&Level::Warn));
        let objects = parsed.objects.get(&("conn-a".to_string(), "shop".to_string())).expect("the node's objects parse");
        assert_eq!(objects.publications.len(), 1);
        assert_eq!(objects.publications[0].name, "shop_pub");
        assert_eq!(objects.subscriptions.len(), 1);
        assert_eq!(objects.subscriptions[0].name, "sub_a");
        assert_eq!(parsed.outcome, "ok");
        let broken = parse_run(&group_run("not json"));
        assert!(broken.levels.is_empty(), "a broken result reads as no levels");
        assert!(broken.objects.is_empty(), "a broken result reads as no objects");
        assert_eq!(broken.outcome, "ok", "the run's outcome survives");
        // A run recorded before publication/subscription history has no object lists.
        let old = parse_run(&group_run(r#"[{"connection_id":"conn-a","database":"shop","level":"Normal","subscriptions":0,"notes":[]}]"#));
        assert!(old.objects.is_empty(), "an old run reads as no objects: {:?}", old.objects);
    }
}
