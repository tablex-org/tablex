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
//! computed in the canvas's own space and moved by the canvas's origin. A saved
//! link's color comes from its recorded subscription levels (worst when several
//! names share an arc), with the subscriber aggregate as a legacy-run fallback.
//! A dashed line marks a proven partial data scope (a publication other than `FOR ALL
//! TABLES`, including table-specific row/column filters); missing scope metadata keeps
//! the line solid rather than guessing. Arrowheads stay solid and health colors are
//! unchanged. The geometry is pure and unit-tested below; the canvas only turns it into paths.

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use gpui::{AnyElement, Rgba, Window};
use gpui_component::select::Select;

use super::super::dashboard::replication::Level;
use super::super::dashboard::SessionSource;
use super::super::*;
use super::discover::{host_addr, SenderSnapshot, SEED_KEY};
use super::model::{LinkName, NodeId, Pair, PendingAction};
use super::groups::{now, GroupsView};
use crate::navigator::{ClusterMember, ReplicationLinkTarget};
use crate::ui;
use super::monitor;

/// The width and height of a node box without a publication row.
const BOX_W: f32 = 150.0;
const BOX_H: f32 = 54.0;
/// Horizontal breathing room inside every node, so the status bullet never touches
/// the border and long names truncate before reaching it.
const BOX_PADDING_X: f32 = 6.0;
/// The extra height only diagrams with reported publication names reserve.
const PUBLICATION_ROW_H: f32 = 18.0;
/// The extra height each preserved sender row reserves on a discovery node box.
const SENDER_ROW_H: f32 = 15.0;
/// A reported remote box carries a real searchable connection Select. Confirming it
/// reads only the explicitly assigned box and completes the display topology.
const REMOTE_SELECT_H: f32 = 28.0;
const REMOTE_SELECT_ROW_H: f32 = REMOTE_SELECT_H + 10.0;
#[cfg(test)]
const BOX_WITH_PUBLICATION_H: f32 = BOX_H + PUBLICATION_ROW_H;
/// The arrowhead's length and half-width.
const HEAD: f32 = 10.0;
const HEAD_HALF: f32 = 5.0;
/// The bow of an arc as a fraction of its chord: the same value bows A→B and B→A to
/// opposite sides, so a mutual pair renders as two lanes.
const BOW: f32 = 0.12;
/// The clearance between a box's edge and its arc endpoints; larger values shorten
/// the visible arrow.
const GAP: f32 = 12.0;
/// The gap between an incoming arrowhead and the opposing arc's tail at each end of
/// a reciprocal pair. Each arc shifts by half this distance along its bow.
const DUO_ENDPOINT_GAP: f32 = 12.0;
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
const COMPACT_BOW: f32 = 0.04;
/// The arc's stroke width.
const STROKE: f32 = 2.0;
/// The pointer's distance from a named arc at which its tooltip appears.
const LINK_HOVER_TOLERANCE: f32 = 6.0;

/// One box of a diagram: the node, its display name, and its stroke color.
pub(super) struct DiagramNode {
    pub(super) id: NodeId,
    pub(super) name: String,
    /// The reported publication names, or None for an engine without named publications.
    pub(super) publication: Option<String>,
    /// Preserved sender rows as display lines (slot · application · client), so a
    /// merged sender report stays visible next to the box that absorbed it.
    pub(super) senders: Vec<String>,
    pub(super) color: Rgba,
    /// Saved boxes open their connection; transient scan boxes never do.
    pub(super) openable: bool,
    /// The temporary scan key when this box carries a binding Select.
    pub(super) remote_key: Option<String>,
}

/// One directed link and the subscription names its engine reported.
#[derive(Debug, Clone)]
pub(super) struct DiagramArc {
    pub(super) from: usize,
    pub(super) to: usize,
    pub(super) color: Rgba,
    pub(super) subscriptions: Vec<String>,
    /// True only when reported metadata proves a non-`FOR ALL TABLES` data scope.
    /// Missing or legacy metadata keeps the arc solid.
    pub(super) partial: bool,
}

/// The data one diagram renders: the size cell its canvas measures into, the boxes,
/// and the directed arcs. The map builds this from the selected row's explicit body
/// and its last run, or from the transient discovery graph.
pub(super) struct DiagramData {
    pub(super) size: Rc<Cell<(f32, f32)>>,
    pub(super) nodes: Vec<DiagramNode>,
    pub(super) arcs: Vec<DiagramArc>,
    /// Named diagrams reserve one extra row; unnamed engines keep the smaller box.
    pub(super) box_height: f32,
    /// The debug-selector prefix of the boxes ("replication-map-node-").
    pub(super) selector: &'static str,
}

impl DiagramData {
    fn new(size: Rc<Cell<(f32, f32)>>, nodes: Vec<DiagramNode>, arcs: Vec<DiagramArc>, selector: &'static str) -> Self {
        let publication_h = if nodes.iter().any(|node| node.publication.is_some()) { PUBLICATION_ROW_H } else { 0.0 };
        let remote_h = if nodes.iter().any(|node| node.remote_key.is_some()) { REMOTE_SELECT_ROW_H } else { 0.0 };
        let sender_rows = nodes.iter().map(|node| node.senders.len()).max().unwrap_or(0) as f32;
        let box_height = BOX_H + publication_h + remote_h + sender_rows * SENDER_ROW_H;
        Self { size, nodes, arcs, box_height, selector }
    }
}

/// A sorted, deduplicated label of reported names. No names means no label and no
/// reserved row, rather than a blank placeholder for an unnamed engine.
fn name_label(names: impl IntoIterator<Item = String>) -> Option<String> {
    let names: BTreeSet<String> = names.into_iter().filter(|name| !name.trim().is_empty()).collect();
    (!names.is_empty()).then(|| names.into_iter().collect::<Vec<_>>().join(", "))
}

/// One preserved sender row as a node-box display line: slot · application · client.
/// The client port is ephemeral and deliberately not part of the line.
fn sender_line(sender: &SenderSnapshot) -> String {
    let slot = sender.slot_name.as_deref().unwrap_or("?");
    let application = sender.application_name.as_deref().unwrap_or("?");
    let client = sender.client_addr.as_deref().map(host_addr).unwrap_or("?");
    format!("slot {slot} · {application} · {client}")
}

/// One publication name as the last run recorded it.
#[derive(Debug, Clone)]
pub(in crate::app) struct RecordedPublication {
    pub(in crate::app) name: String,
    /// Missing in older runs: scope is unknown, never assumed to be full.
    pub(in crate::app) all_tables: Option<bool>,
}

/// One subscription name, health, and publication relation as the last run recorded
/// them. Older runs have no level or publications and retain the solid-arrow and
/// subscriber-aggregate fallbacks.
#[derive(Debug, Clone)]
pub(in crate::app) struct RecordedSubscription {
    pub(in crate::app) name: String,
    pub(in crate::app) level: Option<Level>,
    pub(in crate::app) publications: Vec<String>,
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

fn recorded_level(value: &serde_json::Value) -> Option<Level> {
    match value.as_str()? {
        "Normal" => Some(Level::Normal),
        "Unknown" => Some(Level::Unknown),
        "Warn" => Some(Level::Warn),
        "Crit" => Some(Level::Crit),
        _ => None,
    }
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
            let level = node.get("level").and_then(recorded_level);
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
                                    all_tables: item.get("all_tables").and_then(serde_json::Value::as_bool),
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
                                    level: item.get("level").and_then(recorded_level),
                                    publications: item
                                        .get("publications")
                                        .and_then(serde_json::Value::as_array)
                                        .map(|publications| {
                                            publications
                                                .iter()
                                                .filter_map(serde_json::Value::as_str)
                                                .map(str::to_owned)
                                                .collect()
                                        })
                                        .unwrap_or_default(),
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
#[cfg(test)]
fn node_centers(width: f32, height: f32, count: usize) -> Vec<(f32, f32)> {
    node_centers_with_box_height(width, height, count, BOX_H)
}

fn node_centers_with_box_height(width: f32, height: f32, count: usize, box_height: f32) -> Vec<(f32, f32)> {
    if is_compact(width, height, count) {
        compact_centers_with_box_height(width, height, count, box_height)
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
#[cfg(test)]
fn compact_centers(width: f32, height: f32, count: usize) -> Vec<(f32, f32)> {
    compact_centers_with_box_height(width, height, count, BOX_H)
}

fn compact_centers_with_box_height(width: f32, height: f32, count: usize, box_height: f32) -> Vec<(f32, f32)> {
    let cx = width / 2.0;
    let cy = height / 2.0;
    let tall = height > width;
    match count {
        2 => {
            let along_x_fits = width >= 2.0 * BOX_W + COMPACT_ARROW + 2.0 * COMPACT_MARGIN;
            let along_y_fits = height >= 2.0 * box_height + COMPACT_ARROW + 2.0 * COMPACT_MARGIN;
            // Prefer the short axis; fall back to the long one (same fixed gap, so the
            // arrow stays short) when the short axis cannot fit the two boxes.
            let along_x = if tall { along_x_fits } else { !along_y_fits && along_x_fits };
            let gap = if along_x { BOX_W + COMPACT_ARROW } else { box_height + COMPACT_ARROW };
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
            let iy = COMPACT_MARGIN + box_height / 2.0;
            if tall {
                vec![(ix, iy), (ix, height - iy), (width - ix, cy)]
            } else {
                vec![(ix, iy), (width - ix, iy), (cx, height - iy)]
            }
        }
        4 => vec![
            (COMPACT_MARGIN + BOX_W / 2.0, COMPACT_MARGIN + box_height / 2.0),
            (width - COMPACT_MARGIN - BOX_W / 2.0, COMPACT_MARGIN + box_height / 2.0),
            (width - COMPACT_MARGIN - BOX_W / 2.0, height - COMPACT_MARGIN - box_height / 2.0),
            (COMPACT_MARGIN + BOX_W / 2.0, height - COMPACT_MARGIN - box_height / 2.0),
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
#[cfg(test)]
fn rect_trim(direction: (f32, f32)) -> f32 {
    rect_trim_with_box_height(direction, BOX_H)
}

fn rect_trim_with_box_height(direction: (f32, f32), box_height: f32) -> f32 {
    let tx = if direction.0.abs() > 1e-6 { BOX_W / 2.0 / direction.0.abs() } else { f32::INFINITY };
    let ty = if direction.1.abs() > 1e-6 { box_height / 2.0 / direction.1.abs() } else { f32::INFINITY };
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
/// `lane_offset` shifts the whole arc along that perpendicular without changing its
/// tangent, so reciprocal arcs can separate their shared endpoints.
#[cfg(test)]
fn arc_between(from: (f32, f32), to: (f32, f32), bow: f32, lane_offset: f32) -> LinkArc {
    arc_between_with_box_height(from, to, bow, lane_offset, BOX_H)
}

fn arc_between_with_box_height(
    from: (f32, f32),
    to: (f32, f32),
    bow: f32,
    lane_offset: f32,
    box_height: f32,
) -> LinkArc {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let chord = (dx * dx + dy * dy).sqrt().max(1.0);
    let unit = (dx / chord, dy / chord);
    let perpendicular = (-unit.1, unit.0);
    let start_trim = rect_trim_with_box_height(unit, box_height);
    let end_trim = rect_trim_with_box_height((-unit.0, -unit.1), box_height);
    let start = (
        from.0 + unit.0 * start_trim + perpendicular.0 * lane_offset,
        from.1 + unit.1 * start_trim + perpendicular.1 * lane_offset,
    );
    let end = (
        to.0 - unit.0 * end_trim + perpendicular.0 * lane_offset,
        to.1 - unit.1 * end_trim + perpendicular.1 * lane_offset,
    );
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

/// Reciprocal arcs shift in opposite directions because their perpendiculars are
/// reversed. One-way arcs stay on the chord's original lane.
fn reciprocal_lane_offset(arcs: &[DiagramArc], from: usize, to: usize) -> f32 {
    let reciprocal = from != to && arcs.iter().any(|arc| arc.from == to && arc.to == from);
    if reciprocal { DUO_ENDPOINT_GAP / 2.0 } else { 0.0 }
}

/// The same geometry for painting and pointer hit-testing, so a tooltip cannot drift
/// away from the arc the user sees.
fn diagram_arcs(links: &[DiagramArc], centers: &[(f32, f32)], bow: f32, box_height: f32) -> Vec<LinkArc> {
    links
        .iter()
        .map(|link| {
            let lane_offset = reciprocal_lane_offset(links, link.from, link.to);
            arc_between_with_box_height(centers[link.from], centers[link.to], bow, lane_offset, box_height)
        })
        .collect()
}

fn quadratic_point(arc: &LinkArc, t: f32) -> (f32, f32) {
    let inverse = 1.0 - t;
    (
        inverse * inverse * arc.start.0 + 2.0 * inverse * t * arc.ctrl.0 + t * t * arc.end.0,
        inverse * inverse * arc.start.1 + 2.0 * inverse * t * arc.ctrl.1 + t * t * arc.end.1,
    )
}

fn segment_distance(point: (f32, f32), start: (f32, f32), end: (f32, f32)) -> f32 {
    let dx = end.0 - start.0;
    let dy = end.1 - start.1;
    let length_squared = dx * dx + dy * dy;
    let t = if length_squared <= f32::EPSILON {
        0.0
    } else {
        (((point.0 - start.0) * dx + (point.1 - start.1) * dy) / length_squared).clamp(0.0, 1.0)
    };
    let x = start.0 + t * dx;
    let y = start.1 + t * dy;
    ((point.0 - x).powi(2) + (point.1 - y).powi(2)).sqrt()
}

/// Distance to a sampled quadratic. Thirty-two segments are ample at this map's scale
/// and keep mouse move inexpensive even for a full mesh.
fn arc_distance(arc: &LinkArc, point: (f32, f32)) -> f32 {
    let mut best = f32::INFINITY;
    let mut previous = arc.start;
    for step in 1..=32 {
        let current = quadratic_point(arc, step as f32 / 32.0);
        best = best.min(segment_distance(point, previous, current));
        previous = current;
    }
    best
}

/// The closest link within the pointer tolerance, optionally restricted to named links.
fn arc_at(
    links: &[DiagramArc],
    centers: &[(f32, f32)],
    bow: f32,
    box_height: f32,
    point: (f32, f32),
    named_only: bool,
) -> Option<usize> {
    let geometries = diagram_arcs(links, centers, bow, box_height);
    let mut best: Option<(usize, f32)> = None;
    for (index, (link, arc)) in links.iter().zip(&geometries).enumerate() {
        if named_only && link.subscriptions.is_empty() {
            continue;
        }
        let distance = arc_distance(arc, point);
        if distance <= LINK_HOVER_TOLERANCE && best.is_none_or(|(_, best_distance)| distance < best_distance) {
            best = Some((index, distance));
        }
    }
    best.map(|(index, _)| index)
}

/// The closest named link within the pointer tolerance, if any.
fn hovered_arc(links: &[DiagramArc], centers: &[(f32, f32)], bow: f32, box_height: f32, point: (f32, f32)) -> Option<usize> {
    arc_at(links, centers, bow, box_height, point, true)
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
        None | Some(Level::Unknown) => theme::text_muted(),
        Some(Level::Normal) => theme::success(),
        Some(Level::Warn) => theme::warning(),
        Some(Level::Crit) => theme::danger(),
    }
}

/// The publication names a recorded run reported for one node.
fn recorded_publication(run: Option<&RunStatus>, id: &NodeId) -> Option<String> {
    let objects = run?.objects.get(&(id.connection_id.clone(), id.database.clone()))?;
    name_label(objects.publications.iter().map(|publication| publication.name.clone()))
}

/// Every reported subscription name for one directed pair. Multiple names share the
/// arc and appear together in its tooltip rather than being arbitrarily hidden.
fn link_subscriptions(names: &[LinkName], publisher: &NodeId, subscriber: &NodeId) -> Vec<String> {
    names
        .iter()
        .filter(|name| name.publisher == *publisher && name.subscriber == *subscriber)
        .map(|name| name.subscription.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The health of the subscriptions attached to one directed pair. If several
/// names share an arc, the worst wins. Legacy runs without names or levels keep
/// the subscriber aggregate rather than guessing a new health value.
fn link_level(run: Option<&RunStatus>, subscriber: &NodeId, names: &[String]) -> Option<Level> {
    let fallback = node_level(run, subscriber);
    if names.is_empty() {
        return fallback;
    }
    let objects = match run.and_then(|run| run.objects.get(&(subscriber.connection_id.clone(), subscriber.database.clone()))) {
        Some(objects) => objects,
        None => return fallback,
    };
    let mut level = None;
    for name in names {
        let subscription = match objects.subscriptions.iter().find(|subscription| subscription.name == *name) {
            Some(subscription) => subscription,
            None => return fallback,
        };
        let current = match subscription.level {
            Some(current) => current,
            None => return fallback,
        };
        level = Some(level.map_or(current, |best: Level| best.max(current)));
    }
    level.or(fallback)
}

/// The data scope of one subscription from its publication names and the publisher's
/// reported publications. `Some(true)` is proven partial (not `FOR ALL TABLES`, which
/// also covers table-specific row/column filters), `Some(false)` is proven full, and
/// `None` means the metadata is missing or incomplete. A known partial publication
/// wins over incomplete evidence for another name on the same subscription.
fn scope_for_names(names: &[String], publications: &[(String, Option<bool>)]) -> Option<bool> {
    if names.is_empty() {
        return None;
    }
    let mut full = false;
    let mut incomplete = false;
    for name in names {
        match publications
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, all_tables)| *all_tables)
        {
            Some(Some(false)) => return Some(true),
            Some(Some(true)) => full = true,
            _ => incomplete = true,
        }
    }
    (full && !incomplete).then_some(false)
}

/// Whether a saved arc has proof of partial data scope in its recorded run. Older
/// runs without subscription publications or publication flags retain solid arcs.
fn recorded_arc_is_partial(run: Option<&RunStatus>, pair: &Pair, subscriptions: &[String]) -> bool {
    let Some(run) = run else {
        return false;
    };
    let subscriber = run.objects.get(&(pair.subscriber.connection_id.clone(), pair.subscriber.database.clone()));
    let publisher = run.objects.get(&(pair.publisher.connection_id.clone(), pair.publisher.database.clone()));
    let (Some(subscriber), Some(publisher)) = (subscriber, publisher) else {
        return false;
    };
    let publications: Vec<(String, Option<bool>)> = publisher
        .publications
        .iter()
        .map(|publication| (publication.name.clone(), publication.all_tables))
        .collect();
    subscriptions.iter().any(|name| {
        subscriber
            .subscriptions
            .iter()
            .find(|subscription| subscription.name == *name)
            .is_some_and(|subscription| scope_for_names(&subscription.publications, &publications) == Some(true))
    })
}

/// The arcs and arrowheads of one paint, built in the canvas's prepaint and painted in
/// its paint pass.
#[derive(Default)]
struct MapScene {
    lines: Vec<(gpui::Path, Rgba)>,
    heads: Vec<(gpui::Path, Rgba)>,
}

impl MapScene {
    fn push(&mut self, arc: &LinkArc, color: Rgba, partial: bool) {
        let mut line = gpui::PathBuilder::stroke(px(STROKE));
        if partial {
            line = line.dash_array(&[px(7.0), px(4.0)]);
        }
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
    pub(in crate::app) fn topology_content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let has_nodes = if self.discovery_selected() {
            self.live.as_ref().is_some_and(|live| !live.scan.nodes.is_empty())
        } else {
            self.selected_row().is_some_and(|row| !row.body.nodes.is_empty())
        };
        if has_nodes {
            return self.map_area(window, cx);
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

    /// The map area for the selected saved cluster or transient discovery.
    pub(in crate::app) fn map_area(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.selected_diagram() {
            Some(data) => self.diagram_area(&data, window, cx),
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

    /// The transient scan diagram. Accent means readable assigned boxes and resolved
    /// arcs, never health; unbound, unread, and failed reports stay muted.
    fn live_diagram(&self) -> Option<DiagramData> {
        let live = self.live.as_ref()?;
        let scan = &live.scan;
        let nodes = scan
            .nodes
            .iter()
            .map(|node| {
                let publication = node.snapshot.as_ref().and_then(|snapshot| {
                    name_label(snapshot.publications.iter().map(|publication| publication.name.clone()))
                });
                let color = if node.binding.is_some() && node.readable() { theme::accent() } else { level_color(None) };
                let senders = node.senders.iter().map(sender_line).collect();
                DiagramNode {
                    id: node.diagram_id(),
                    name: node.name.clone(),
                    publication,
                    senders,
                    color,
                    openable: false,
                    remote_key: (node.key != SEED_KEY).then(|| node.key.clone()),
                }
            })
            .collect();
        let arcs = scan
            .links
            .iter()
            .filter_map(|link| {
                let from = scan.nodes.iter().position(|node| node.key == link.publisher)?;
                let to = scan.nodes.iter().position(|node| node.key == link.subscriber)?;
                let subscriptions = if link.subscription.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![link.subscription.clone()]
                };
                Some(DiagramArc {
                    from,
                    to,
                    color: if link.resolved { theme::accent() } else { level_color(None) },
                    subscriptions,
                    partial: false,
                })
            })
            .collect();
        Some(DiagramData::new(Rc::clone(&self.map_size), nodes, arcs, "replication-discovery-node-"))
    }

    /// The selected saved row's explicit nodes and directed pairs, colored from its
    /// latest health run.
    fn selected_diagram(&self) -> Option<DiagramData> {
        if self.discovery_selected() {
            return self.live_diagram();
        }
        let row = self.selected_row()?;
        let run = self.runs.get(&row.id);
        let nodes = row
            .body
            .nodes
            .iter()
            .map(|node| {
                let id = node.id();
                let name = self.node_name(&id.connection_id);
                let publication = recorded_publication(run, &id);
                DiagramNode {
                    color: level_color(node_level(run, &id)),
                    id,
                    name,
                    publication,
                    senders: Vec::new(),
                    openable: true,
                    remote_key: None,
                }
            })
            .collect();
        let index = |id: &NodeId| row.body.nodes.iter().position(|node| node.id() == *id);
        let pairs = row.body.pairs();
        let arcs = pairs
            .iter()
            .filter_map(|pair| {
                let from = index(&pair.publisher)?;
                let to = index(&pair.subscriber)?;
                let subscriptions = link_subscriptions(&row.link_names, &pair.publisher, &pair.subscriber);
                Some(DiagramArc {
                    from,
                    to,
                    color: level_color(link_level(run, &pair.subscriber, &subscriptions)),
                    partial: recorded_arc_is_partial(run, pair, &subscriptions),
                    subscriptions,
                })
            })
            .collect();
        Some(DiagramData::new(Rc::clone(&self.map_size), nodes, arcs, "replication-map-node-"))
    }

    #[cfg(test)]
    pub(in crate::app) fn diagram_counts_for_test(&self) -> Option<(usize, usize, usize)> {
        let data = self.selected_diagram()?;
        let grey = data.arcs.iter().filter(|arc| arc.color == level_color(None)).count();
        Some((data.nodes.len(), data.arcs.len(), grey))
    }

    /// The selected saved diagram's health colors, for scheduled-refresh regressions.
    #[cfg(test)]
    pub(in crate::app) fn selected_health_colors_for_test(
        &self,
    ) -> Option<(Vec<(NodeId, Rgba)>, Vec<(NodeId, NodeId, Rgba)>)> {
        let data = self.selected_diagram()?;
        let nodes = data.nodes.iter().map(|node| (node.id.clone(), node.color)).collect();
        let arcs = data
            .arcs
            .iter()
            .filter_map(|arc| {
                Some((
                    data.nodes.get(arc.from)?.id.clone(),
                    data.nodes.get(arc.to)?.id.clone(),
                    arc.color,
                ))
            })
            .collect();
        Some((nodes, arcs))
    }

    /// One diagram: a canvas that measures itself into `data.size`, asks for a re-render
    /// when its size changes, and paints the arcs; the boxes are positioned over it from
    /// the same layout geometry.
    pub(super) fn diagram_area(&mut self, data: &DiagramData, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let size = Rc::clone(&data.size);
        let origin_cell = Rc::clone(&self.map_origin);
        let entity = cx.entity_id();
        let count = data.nodes.len();
        let box_height = data.box_height;
        let arcs = data.arcs.clone();
        let canvas_arcs = arcs.clone();
        let hover_arcs = arcs.clone();
        let click_arcs = arcs.clone();
        let click_nodes: Vec<NodeId> = data.nodes.iter().map(|node| node.id.clone()).collect();
        let cluster = self.selected_row().map(|row| row.id.clone());
        let tooltip = self
            .map_hover
            .get()
            .and_then(|index| arcs.get(index))
            .and_then(|arc| {
                let subscription = name_label(arc.subscriptions.clone())?;
                Some(if arc.partial {
                    format!("{subscription} · {}", t!("replication.map_partial_data"))
                } else {
                    subscription
                })
            });
        let boxes = self.diagram_boxes(data, window, cx);
        let mut area = div()
            .id("replication-map-diagram")
            .debug_selector(|| "replication-map-diagram".into())
            .relative()
            .flex_1()
            .min_h_0()
            .on_mouse_move(cx.listener(move |this, event: &gpui::MouseMoveEvent, _, cx| {
                let (width, height) = this.map_size.get();
                let origin = this.map_origin.get();
                let point = (f32::from(event.position.x) - origin.0, f32::from(event.position.y) - origin.1);
                let bow = if is_compact(width, height, count) { COMPACT_BOW } else { BOW };
                let centers = node_centers_with_box_height(width, height, count, box_height);
                let hover = hovered_arc(&hover_arcs, &centers, bow, box_height, point);
                if this.map_hover.replace(hover) != hover {
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !hovered && this.map_hover.take().is_some() {
                    cx.notify();
                }
            }))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseUpEvent, _, cx| {
                    let (width, height) = this.map_size.get();
                    let origin = this.map_origin.get();
                    let point = (f32::from(event.position.x) - origin.0, f32::from(event.position.y) - origin.1);
                    let bow = if is_compact(width, height, count) { COMPACT_BOW } else { BOW };
                    let centers = node_centers_with_box_height(width, height, count, box_height);
                    let Some(index) = arc_at(&click_arcs, &centers, bow, box_height, point, false) else {
                        return;
                    };
                    let Some(arc) = click_arcs.get(index) else {
                        return;
                    };
                    let (Some(publisher), Some(subscriber)) = (click_nodes.get(arc.from), click_nodes.get(arc.to)) else {
                        return;
                    };
                    let Some(cluster) = cluster.clone() else {
                        return;
                    };
                    let target = ReplicationLinkTarget {
                        cluster,
                        publisher: ClusterMember {
                            connection_id: publisher.connection_id.clone(),
                            database: publisher.database.clone(),
                        },
                        subscriber: ClusterMember {
                            connection_id: subscriber.connection_id.clone(),
                            database: subscriber.database.clone(),
                        },
                        subscriptions: arc.subscriptions.clone(),
                    };
                    let root = this.root.clone();
                    let _ = root.update(cx, |root, cx| root.reveal_replication_link_in_sidebar(target, cx));
                }),
            )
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
                        origin_cell.set(origin);
                        let bow = if is_compact(width, height, count) { COMPACT_BOW } else { BOW };
                        let centers = in_window(&node_centers_with_box_height(width, height, count, box_height), origin);
                        let geometries = diagram_arcs(&canvas_arcs, &centers, bow, box_height);
                        let mut scene = MapScene::default();
                        for (link, arc) in canvas_arcs.iter().zip(&geometries) {
                            scene.push(arc, link.color, link.partial);
                        }
                        scene
                    },
                    |_, mut scene, window, _| scene.paint(window),
                )
                .absolute()
                .size_full(),
            )
            .children(boxes);
        if let Some(subscription) = tooltip {
            area = area.tooltip(move |window, cx| {
                let subscription = subscription.clone();
                gpui_component::tooltip::Tooltip::element(move |_, _| {
                    div()
                        .debug_selector(|| "replication-map-link-tooltip".into())
                        .child(subscription.clone())
                })
                .build(window, cx)
            });
        }
        area.into_any_element()
    }

    /// The boxes of one diagram, positioned by the layout of its last measured size.
    /// Empty on the first frame, before the canvas has reported its size.
    fn diagram_boxes(&mut self, data: &DiagramData, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.sync_remote_selects(data, window, cx);
        let (width, height) = data.size.get();
        if width < 2.0 * MARGIN || height < 2.0 * MARGIN {
            return Vec::new();
        }
        let box_height = data.box_height;
        let centers = node_centers_with_box_height(width, height, data.nodes.len(), box_height);
        let mut boxes = Vec::new();
        for (index, node) in data.nodes.iter().enumerate() {
            let color = node.color;
            let (x, y) = centers[index];
            let selector = format!("{}{index}", data.selector);
            // The box is a positioned container: the click-to-open content fills it.
            let box_div = div()
                .absolute()
                .left(px(x - BOX_W / 2.0))
                .top(px(y - box_height / 2.0))
                .w(px(BOX_W))
                .h(px(box_height))
                .rounded(px(6.0))
                .border_1()
                .border_color(color)
                .bg(theme::surface())
                .debug_selector(move || selector.clone())
                .id((data.selector, index));
            let mut content = div()
                .id(("replication-map-node-content", index))
                .debug_selector(move || format!("replication-map-node-content-{index}"))
                .size_full()
                .px(px(BOX_PADDING_X))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(2.0))
                .child(
                    div()
                        .debug_selector(move || format!("replication-map-node-name-{index}"))
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .max_w_full()
                        .min_w_0()
                        .child(
                            ui::status_dot(color)
                                .debug_selector(move || format!("replication-map-node-bullet-{index}"))
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .debug_selector(move || format!("replication-map-node-name-text-{index}"))
                                .min_w_0()
                                .flex_shrink_1()
                                .truncate()
                                .text_size(px(11.5))
                                .child(node.name.clone()),
                        ),
                );
            if let Some(publication) = node.publication.clone() {
                let publication_selector = format!("replication-map-node-publication-{index}");
                content = content.child(
                    div()
                        .debug_selector(move || publication_selector.clone())
                        .truncate()
                        .max_w_full()
                        .min_w_0()
                        .text_size(px(10.5))
                        .child(publication),
                );
            }
            for (sender_index, line) in node.senders.iter().enumerate() {
                let sender_selector = format!("replication-map-node-sender-{index}-{sender_index}");
                content = content.child(
                    div()
                        .debug_selector(move || sender_selector.clone())
                        .truncate()
                        .max_w_full()
                        .min_w_0()
                        .text_size(px(10.5))
                        .text_color(theme::text_muted())
                        .child(line.clone()),
                );
            }
            content = content.child(
                div()
                    .truncate()
                    .max_w_full()
                    .min_w_0()
                    .text_size(px(10.5))
                    .text_color(theme::text_muted())
                    .child(node.id.database.clone()),
            );
            if node.openable {
                let connection = node.id.connection_id.clone();
                content = content.on_click(cx.listener(move |this, _, window, cx| this.open_node(&connection, window, cx)));
            } else if let Some(key) = node.remote_key.clone() {
                let remote = self
                    .live
                    .as_ref()
                    .and_then(|live| live.remote_selects.get(&key))
                    .map(|remote| (remote.state.clone(), remote.choice_signature.is_empty()));
                if let Some((state, empty)) = remote {
                    let placeholder = if empty {
                        t!("replication.discovery_remote_empty").into_owned()
                    } else {
                        t!("replication.discovery_remote_placeholder").into_owned()
                    };
                    let select = Select::new(&state)
                        .small()
                        .h(px(REMOTE_SELECT_H))
                        .w_full()
                        .menu_width(px(320.0))
                        .placeholder(placeholder)
                        .disabled(empty || self.scan_busy || self.scan_pending.is_some());
                    let select_selector = format!("replication-remote-select-{index}");
                    content = content.child(
                        div()
                            .debug_selector(move || select_selector.clone())
                            .flex_shrink_0()
                            .w_full()
                            .px(px(4.0))
                            .child(select),
                    );
                }
            }
            boxes.push(box_div.child(content).into_any_element());
        }
        boxes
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
        self.health_failures.clear();
        self.check_now_inner(cx);
    }

    /// Continues a check after its opening wait. Terminal failures already collected
    /// stay as per-node errors instead of sending the run back into the same wait.
    pub(super) fn check_now_inner(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some()
            || self.discovery_selected()
            || self.scan_busy
            || self.scan_pending.is_some()
        {
            return;
        }
        let Some(row) = self.selected_row().map(|row| (row.id.clone(), row.body.clone())) else {
            return;
        };
        if row.1.nodes.is_empty() {
            return;
        }
        let opening: Vec<String> = row
            .1
            .nodes
            .iter()
            .map(|node| node.id().connection_id)
            .filter(|connection| !self.health_failures.contains_key(connection))
            .collect();
        if !self.ensure_open(opening, PendingAction::CheckNow, cx) {
            return;
        }
        self.health_connections = row
            .1
            .nodes
            .iter()
            .map(|node| node.id().connection_id)
            .collect();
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
                let source = match (source, self.health_failures.get(&id.connection_id)) {
                    (Err(_), Some(message)) => Err(message.clone()),
                    (source, _) => source,
                };
                (id, source)
            })
            .collect();
        let group_id = row.0.clone();
        let refresh_cluster = group_id.clone();
        let db = self.db.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        self.run_cancel = Some(Arc::clone(&cancelled));
        let operations = self.cancel.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || monitor::run_health_work(&db, &group_id, "manual", now(), nodes, cancelled, operations)).await
            });
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                this.run_cancel = None;
                this.health_connections.clear();
                match result {
                    Ok(_) => this.reload(cx),
                    Err(message) => {
                        this.notice = Some(message.clone());
                        this.report_failure(message, cx);
                    }
                }
                // Refresh the sidebar from the stored pairs and the fresh health run;
                // this reads health only and never rewrites topology.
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

    fn diagram_link(from: usize, to: usize, subscription: Option<&str>) -> DiagramArc {
        DiagramArc {
            from,
            to,
            color: level_color(None),
            subscriptions: subscription.map(str::to_owned).into_iter().collect(),
            partial: false,
        }
    }

    fn diagram_node(publication: Option<&str>) -> DiagramNode {
        DiagramNode {
            id: id("conn-a"),
            name: "pg1".into(),
            publication: publication.map(str::to_owned),
            senders: Vec::new(),
            color: level_color(None),
            openable: true,
            remote_key: None,
        }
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
        let forward = arc_between(from, to, BOW, 0.0);
        let backward = arc_between(to, from, BOW, 0.0);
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
    fn only_reciprocal_arcs_get_a_lane_offset() {
        let arcs = vec![
            diagram_link(0, 1, Some("sub_a")),
            diagram_link(1, 0, Some("sub_b")),
            diagram_link(1, 2, None),
        ];
        let lane = reciprocal_lane_offset(&arcs, 0, 1);
        assert_eq!(lane, DUO_ENDPOINT_GAP / 2.0);
        assert_eq!(reciprocal_lane_offset(&arcs, 1, 0), lane, "the reverse arc gets the same lane offset");
        assert_eq!(reciprocal_lane_offset(&arcs, 1, 2), 0.0, "a one-way arc stays put");
        assert_eq!(reciprocal_lane_offset(&arcs, 0, 0), 0.0, "a self-link is not reciprocal");

        let one_way = arc_between((100.0, 100.0), (500.0, 100.0), BOW, reciprocal_lane_offset(&arcs, 1, 2));
        assert!((one_way.start.1 - 100.0).abs() < 0.01, "one-way start: {:?}", one_way.start);
        assert!((one_way.end.1 - 100.0).abs() < 0.01, "one-way end: {:?}", one_way.end);
    }

    #[test]
    fn publication_rows_are_optional_and_named_boxes_keep_arc_clearance() {
        let size = || Rc::new(Cell::new((0.0, 0.0)));
        let unnamed = DiagramData::new(size(), vec![diagram_node(None)], Vec::new(), "replication-map-node-");
        assert_eq!(unnamed.box_height, BOX_H, "an unnamed engine keeps the original box");
        let named = DiagramData::new(
            size(),
            vec![diagram_node(Some("cx_pub"))],
            Vec::new(),
            "replication-map-node-",
        );
        assert_eq!(named.box_height, BOX_H + PUBLICATION_ROW_H, "only a reported name reserves a row");
        assert_eq!(
            name_label(vec!["z_pub".to_owned(), "cx_pub".to_owned(), "cx_pub".to_owned()]),
            Some("cx_pub, z_pub".to_owned()),
            "multiple names are sorted and deduplicated"
        );
        assert_eq!(name_label(Vec::<String>::new()), None);

        let vertical = arc_between_with_box_height((100.0, 100.0), (100.0, 500.0), BOW, 0.0, named.box_height);
        let expected_start = 100.0 + BOX_WITH_PUBLICATION_H / 2.0 + GAP;
        assert!((vertical.start.1 - expected_start).abs() < 0.01, "named box clearance: {:?}", vertical.start);

        let compact_unnamed = compact_centers_with_box_height(400.0, 300.0, 2, BOX_H);
        let compact_named = compact_centers_with_box_height(400.0, 300.0, 2, BOX_WITH_PUBLICATION_H);
        let unnamed_room = (compact_unnamed[0].1 - compact_unnamed[1].1).abs() - BOX_H;
        let named_room = (compact_named[0].1 - compact_named[1].1).abs() - BOX_WITH_PUBLICATION_H;
        assert!((unnamed_room - COMPACT_ARROW).abs() < 0.01, "unnamed compact room: {unnamed_room}");
        assert!((named_room - COMPACT_ARROW).abs() < 0.01, "named compact room: {named_room}");
    }

    #[test]
    fn hover_picks_only_named_arcs_on_their_painted_lanes() {
        let centers = vec![(100.0, 100.0), (500.0, 100.0)];
        let reciprocal = vec![diagram_link(0, 1, Some("sub_a")), diagram_link(1, 0, Some("sub_b"))];
        let geometries = diagram_arcs(&reciprocal, &centers, BOW, BOX_H);
        assert!((arc_midpoint(&geometries[0]).1 - 154.0).abs() < 0.01, "forward lane");
        assert!((arc_midpoint(&geometries[1]).1 - 46.0).abs() < 0.01, "reverse lane");
        assert_eq!(hovered_arc(&reciprocal, &centers, BOW, BOX_H, (300.0, 154.0)), Some(0));
        assert_eq!(hovered_arc(&reciprocal, &centers, BOW, BOX_H, (300.0, 46.0)), Some(1));
        assert_eq!(hovered_arc(&reciprocal, &centers, BOW, BOX_H, (300.0, 100.0)), None);

        let one_way = vec![diagram_link(0, 1, Some("sub_a"))];
        assert_eq!(hovered_arc(&one_way, &centers, BOW, BOX_H, (300.0, 148.0)), Some(0));
        assert_eq!(hovered_arc(&one_way, &centers, BOW, BOX_H, (300.0, 170.0)), None, "outside the tolerance");
        let unnamed = vec![diagram_link(0, 1, None)];
        assert_eq!(hovered_arc(&unnamed, &centers, BOW, BOX_H, (300.0, 148.0)), None, "no name, no tooltip");
        assert_eq!(arc_at(&unnamed, &centers, BOW, BOX_H, (300.0, 148.0), false), Some(0), "an unnamed arc is still clickable");
    }

    #[test]
    fn reciprocal_arcs_separate_heads_from_opposing_tails() {
        let distance = |a: (f32, f32), b: (f32, f32)| ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
        for (from, to) in [
            ((100.0, 100.0), (500.0, 100.0)),
            ((100.0, 100.0), (500.0, 220.0)),
            ((100.0, 100.0), (260.0, 460.0)),
        ] {
            let lane = DUO_ENDPOINT_GAP / 2.0;
            let forward = arc_between(from, to, BOW, lane);
            let backward = arc_between(to, from, BOW, lane);
            assert!(
                (distance(forward.start, backward.end) - DUO_ENDPOINT_GAP).abs() < 0.01,
                "source head/tail gap: {}",
                distance(forward.start, backward.end),
            );
            assert!(
                (distance(forward.end, backward.start) - DUO_ENDPOINT_GAP).abs() < 0.01,
                "target head/tail gap: {}",
                distance(forward.end, backward.start),
            );

            // Shifting the control point and both endpoints together preserves the tangent.
            let single = arc_between(from, to, BOW, 0.0);
            assert!((forward.end.0 - forward.ctrl.0 - (single.end.0 - single.ctrl.0)).abs() < 0.01);
            assert!((forward.end.1 - forward.ctrl.1 - (single.end.1 - single.ctrl.1)).abs() < 0.01);

            for (arc, source, target) in [(&forward, from, to), (&backward, to, from)] {
                for (point, center) in [(arc.start, source), (arc.end, target)] {
                    let outside = (point.0 - center.0).abs() > BOX_W / 2.0
                        || (point.1 - center.1).abs() > BOX_H / 2.0;
                    assert!(outside, "endpoint {point:?} is inside the box at {center:?}");
                }
            }
        }
    }

    #[test]
    fn the_arc_starts_and_ends_outside_the_boxes() {
        let from = (100.0, 100.0);
        let to = (500.0, 100.0);
        let arc = arc_between(from, to, BOW, 0.0);
        let start_distance = ((arc.start.0 - from.0).powi(2) + (arc.start.1 - from.1).powi(2)).sqrt();
        let end_distance = ((arc.end.0 - to.0).powi(2) + (arc.end.1 - to.1).powi(2)).sqrt();
        assert!(start_distance >= BOX_H / 2.0 + GAP, "start clear of the box: {start_distance}");
        assert!(end_distance >= BOX_H / 2.0 + GAP, "end clear of the box: {end_distance}");
        // The arrowhead sits at the end, pointing along the tangent.
        assert_eq!(arc.head[0], arc.end);
    }

    #[test]
    fn flatter_shorter_arcs_keep_compact_links_ordered() {
        let arc = arc_between((100.0, 100.0), (500.0, 100.0), BOW, 0.0);
        assert!((arc.start.0 - 187.0).abs() < 0.01, "start: {:?}", arc.start);
        assert!((arc.end.0 - 413.0).abs() < 0.01, "end: {:?}", arc.end);
        assert!((arc_midpoint(&arc).1 - 148.0).abs() < 0.01, "midpoint: {:?}", arc_midpoint(&arc));

        let compact = arc_between((100.0, 100.0), (500.0, 100.0), COMPACT_BOW, 0.0);
        assert!((arc_midpoint(&compact).1 - 116.0).abs() < 0.01, "compact midpoint: {:?}", arc_midpoint(&compact));

        // The two-node compact layout keeps a positive 24px shaft inside the 48px
        // clear space between the boxes.
        let centers = compact_centers(400.0, 300.0, 2);
        let short = arc_between(centers[0], centers[1], COMPACT_BOW, 0.0);
        let length = ((short.end.0 - short.start.0).powi(2) + (short.end.1 - short.start.1).powi(2)).sqrt();
        assert!((length - 24.0).abs() < 0.01, "compact shaft length: {length}");
        assert!(short.start.1 > centers[0].1 + BOX_H / 2.0, "start clears the source box");
        assert!(short.end.1 < centers[1].1 - BOX_H / 2.0, "end clears the target box");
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
            r#"[{"connection_id":"conn-a","database":"shop","level":"Warn","subscriptions":2,"notes":["subscription sub_a: the subscription is disabled"],"publications":[{"name":"shop_pub","all_tables":true,"tables":null}],"subscription_list":[{"name":"sub_a","enabled":false,"ongoing":false}],"senders":1}]"#,
        ));
        assert_eq!(parsed.levels.get(&("conn-a".to_string(), "shop".to_string())), Some(&Level::Warn));
        let objects = parsed.objects.get(&("conn-a".to_string(), "shop".to_string())).expect("the node's objects parse");
        assert_eq!(objects.publications.len(), 1);
        assert_eq!(objects.publications[0].name, "shop_pub");
        assert_eq!(objects.publications[0].all_tables, Some(true));
        assert_eq!(objects.subscriptions.len(), 1);
        assert_eq!(objects.subscriptions[0].name, "sub_a");
        assert!(objects.subscriptions[0].publications.is_empty(), "an old relation stays unknown");
        assert_eq!(parsed.outcome, "ok");
        let broken = parse_run(&group_run("not json"));
        assert!(broken.levels.is_empty(), "a broken result reads as no levels");
        assert!(broken.objects.is_empty(), "a broken result reads as no objects");
        assert_eq!(broken.outcome, "ok", "the run's outcome survives");
        // A run recorded before publication/subscription history has no object lists.
        let old = parse_run(&group_run(r#"[{"connection_id":"conn-a","database":"shop","level":"Normal","subscriptions":0,"notes":[]}]"#));
        assert!(old.objects.is_empty(), "an old run reads as no objects: {:?}", old.objects);
    }

    #[test]
    fn link_level_uses_the_matching_subscription_and_legacy_fallback() {
        let subscriber = id("conn-b");
        let mut run = run("ok", &[("conn-b", Level::Warn)]);
        run.objects.insert(
            ("conn-b".into(), "shop".into()),
            NodeObjects {
                publications: Vec::new(),
                subscriptions: vec![
                    RecordedSubscription { name: "good".into(), level: Some(Level::Normal), publications: Vec::new() },
                    RecordedSubscription { name: "bad".into(), level: Some(Level::Crit), publications: Vec::new() },
                    RecordedSubscription { name: "legacy".into(), level: None, publications: Vec::new() },
                ],
            },
        );
        assert_eq!(link_level(Some(&run), &subscriber, &["good".into()]), Some(Level::Normal));
        assert_eq!(link_level(Some(&run), &subscriber, &["bad".into()]), Some(Level::Crit));
        assert_eq!(
            link_level(Some(&run), &subscriber, &["good".into(), "bad".into()]),
            Some(Level::Crit),
            "the worst subscription sharing an arc wins"
        );
        assert_eq!(link_level(Some(&run), &subscriber, &["legacy".into()]), Some(Level::Warn));
        assert_eq!(link_level(Some(&run), &subscriber, &["missing".into()]), Some(Level::Warn));
        assert_eq!(link_level(Some(&run), &subscriber, &[]), Some(Level::Warn));
        assert_eq!(link_level(None, &subscriber, &["good".into()]), None);
    }

    #[test]
    fn subscription_levels_are_parsed_when_present() {
        let run = engine_storage::replication::GroupRun {
            id: 0,
            group_id: "g".into(),
            kind: "health".into(),
            started_at: 1.0,
            duration_ms: 0,
            outcome: "ok".into(),
            started_by: "manual".into(),
            result_json: r#"[{"connection_id":"conn-a","database":"shop","level":"Warn","publications":[{"name":"shop_pub","all_tables":false,"tables":1}],"subscription_list":[{"name":"sub_a","level":"Crit","publications":["shop_pub"]}]}]"#.into(),
            message: String::new(),
        };
        let parsed = parse_run(&run);
        let objects = parsed.objects.get(&("conn-a".into(), "shop".into())).expect("the objects parse");
        assert_eq!(objects.subscriptions[0].level, Some(Level::Crit));
        assert_eq!(objects.subscriptions[0].publications, ["shop_pub"]);
        assert_eq!(objects.publications[0].all_tables, Some(false));
    }

    #[test]
    fn partial_scope_requires_matching_publication_evidence() {
        let names = vec!["shop_pub".to_string()];
        assert_eq!(scope_for_names(&names, &[("shop_pub".into(), Some(true))]), Some(false));
        assert_eq!(scope_for_names(&names, &[("shop_pub".into(), Some(false))]), Some(true));
        assert_eq!(scope_for_names(&names, &[("shop_pub".into(), None)]), None);
        assert_eq!(scope_for_names(&names, &[("other_pub".into(), Some(false))]), None);

        let shared = vec!["full_pub".to_string(), "partial_pub".to_string()];
        let publications = vec![("full_pub".into(), Some(true)), ("partial_pub".into(), Some(false))];
        assert_eq!(scope_for_names(&shared, &publications), Some(true), "a known partial name wins on a shared subscription");
        let no_names: Vec<String> = Vec::new();
        let no_publications: Vec<(String, Option<bool>)> = Vec::new();
        assert_eq!(scope_for_names(&no_names, &no_publications), None);
    }

    #[test]
    fn saved_arrows_dash_only_when_the_run_links_partial_publications() {
        let pair = Pair { publisher: id("pg1"), subscriber: id("pg2") };
        let subscriptions = vec!["sub".to_string()];
        let publisher_key = ("pg1".to_string(), "shop".to_string());
        let subscriber_key = ("pg2".to_string(), "shop".to_string());
        let mut run = run("ok", &[]);
        run.objects.insert(
            publisher_key.clone(),
            NodeObjects {
                publications: vec![RecordedPublication { name: "shop_pub".into(), all_tables: Some(false) }],
                subscriptions: Vec::new(),
            },
        );
        run.objects.insert(
            subscriber_key.clone(),
            NodeObjects {
                publications: Vec::new(),
                subscriptions: vec![RecordedSubscription {
                    name: "sub".into(),
                    level: Some(Level::Normal),
                    publications: vec!["shop_pub".into()],
                }],
            },
        );

        assert!(recorded_arc_is_partial(Some(&run), &pair, &subscriptions));
        run.objects.get_mut(&publisher_key).unwrap().publications[0].all_tables = Some(true);
        assert!(!recorded_arc_is_partial(Some(&run), &pair, &subscriptions));
        run.objects.get_mut(&publisher_key).unwrap().publications[0].all_tables = Some(false);
        run.objects.get_mut(&subscriber_key).unwrap().subscriptions[0].publications.clear();
        assert!(!recorded_arc_is_partial(Some(&run), &pair, &subscriptions), "legacy runs stay solid");
        assert!(!recorded_arc_is_partial(None, &pair, &subscriptions));
    }
}
