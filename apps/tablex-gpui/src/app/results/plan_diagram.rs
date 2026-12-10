//! The Diagram of an Explain plan: the layout of its visible nodes, what a box says, and the SVG of
//! the whole diagram (the export; PNG is that SVG rasterised). Pure: no GPUI, so a layout is built
//! and an export is written on any thread. The view that draws it is `plan_diagram_view`.
//!
//! Layout: left to right. The root is on the left and each level of the plan is a column to its
//! right, so the boxes read in the order of the Tree list, top to bottom. A box is wider than it is
//! tall; stacking siblings across the short side and letting depth run along the long side keeps a
//! wide, deep plan near the aspect of a window, where top-down would spread a fan-out over several
//! screens of width. Leaves take consecutive rows and a parent sits at the middle of its first and
//! last child, so boxes of one column never overlap and an edge is one elbow. Every box has the same
//! size, so nothing is measured: a layout is arithmetic over the visible nodes, one pass forward and
//! one back. Nodes arrive in pre-order, so a column holds its boxes in the order of their rows, which
//! lets the drawing find the boxes and edges in view by binary search instead of visiting all of them.
//!
//! The ER diagram (`diagram::layout`) lays out entities of unequal height in three roles and routes
//! around them; it has no tree layout, and its `Viewport` (pan, zoom, fit) is reused as it is. The
//! chart export (`chart_svg`) draws axes and series. Neither draws a tree, hence this layout.

use super::diagram::layout::{DiagramPoint, DiagramRect};
use crate::plan_view::{fmt_ms, fmt_rows, fmt_share, PlanView};
use engine_plan::{Plan, PlanNode};
use std::fmt::Write as _;
use std::sync::Arc;

/// Size of a box and the room between boxes, in diagram units (pixels at zoom 1).
pub(in crate::app) const BOX_W: f32 = 236.0;
pub(in crate::app) const BOX_H: f32 = 68.0;
/// The channel between two columns, where the elbows run.
pub(in crate::app) const GAP_X: f32 = 44.0;
const GAP_Y: f32 = 12.0;
const PITCH_X: f32 = BOX_W + GAP_X;
const PITCH_Y: f32 = BOX_H + GAP_Y;
const NONE: u32 = u32::MAX;

/// The tint of a box (its share of 1), as the opacity of the accent over the surface. The text stays readable on
/// the strongest one in both themes.
pub(in crate::app) const MAX_TINT: f32 = 0.42;
/// The same on the dark theme. The dark accent is close to the dark surface in lightness, so a tint that shows on
/// light needs more opacity and a floor to show at all; the strongest one is held where the light text keeps
/// 4:1 on it.
pub(in crate::app) const MAX_TINT_DARK: f32 = 0.5;
const TINT_FLOOR_DARK: f32 = 0.06;

/// The tint of a box with `share` of the plan's cost (or time): the square root spreads the small
/// shares, which are most of them, so a 4% node still differs from a 0% one. `dark` is the dark theme.
pub(in crate::app) fn tint(share: f32, dark: bool) -> f32 {
    let share = share.clamp(0.0, 1.0);
    match (dark, share > 0.0) {
        (_, false) => 0.0,
        (false, true) => MAX_TINT * share.sqrt(),
        (true, true) => TINT_FLOOR_DARK + (MAX_TINT_DARK - TINT_FLOOR_DARK) * share.sqrt(),
    }
}

/// The boxes of the visible nodes of one plan, laid out. Built once per plan and per set of
/// collapsed nodes, then only read.
#[derive(Debug)]
pub(in crate::app) struct PlanLayout {
    pub(in crate::app) plan: Arc<Plan>,
    /// `(plan id, revision)` of the `PlanView` it was built for.
    pub(in crate::app) key: (u64, u64),
    /// Index in `plan.nodes` of each box, ascending (the visible nodes in pre-order).
    nodes: Vec<u32>,
    /// Top of each box.
    top: Vec<f32>,
    /// Position of each box's parent box, `NONE` for a root.
    parent: Vec<u32>,
    /// The node's share of the plan's cost, else of its time (0..=1; 0 when the plan has neither).
    share: Vec<f32>,
    /// Some node has a share: the plan has costs or times, and the boxes are labelled and tinted.
    has_shares: bool,
    /// The positions of the boxes of each depth, in order of their tops.
    columns: Vec<Vec<u32>>,
    /// `(position, nodes under it)` of the collapsed boxes.
    hidden: Vec<(u32, u32)>,
    bounds: DiagramRect,
}

/// One elbow edge from a parent box to a child box, as three axis-aligned pieces.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::app) struct Edge {
    /// The parent's right middle.
    pub(in crate::app) from: DiagramPoint,
    /// The child's left middle.
    pub(in crate::app) to: DiagramPoint,
    /// Where the vertical piece runs, in the channel between the columns.
    pub(in crate::app) channel: f32,
}

impl PlanLayout {
    pub(in crate::app) fn build(view: &PlanView) -> Self {
        let plan = view.plan.clone();
        let nodes: Vec<u32> = view.visible_nodes().to_vec();
        let count = nodes.len();
        let depth = |position: usize| plan.nodes[nodes[position] as usize].depth;

        // Forward: the parent of each box, its last child, and the row of each leaf. A box with nothing
        // deeper after it is a leaf (a collapsed node is one too: its subtree is not in `nodes`).
        let mut parent = vec![NONE; count];
        let mut last_child = vec![NONE; count];
        let mut row = vec![0.0f32; count];
        let mut open: Vec<u32> = Vec::new();
        let mut leaves = 0u32;
        for position in 0..count {
            let here = depth(position);
            while open.last().is_some_and(|above| depth(*above as usize) >= here) {
                open.pop();
            }
            if let Some(&above) = open.last() {
                parent[position] = above;
                last_child[above as usize] = position as u32;
            }
            open.push(position as u32);
            if position + 1 == count || depth(position + 1) <= here {
                row[position] = leaves as f32;
                leaves += 1;
            }
        }
        // Back: a parent's descendants come after it, so they are done when it is reached.
        for position in (0..count).rev() {
            if last_child[position] != NONE {
                row[position] = (row[position + 1] + row[last_child[position] as usize]) / 2.0;
            }
        }
        let top: Vec<f32> = row.iter().map(|row| row * PITCH_Y).collect();

        let mut columns: Vec<Vec<u32>> = Vec::new();
        for position in 0..count {
            let column = depth(position) as usize;
            if columns.len() <= column {
                columns.resize_with(column + 1, Vec::new);
            }
            columns[column].push(position as u32);
        }

        let longest_time = plan
            .nodes
            .iter()
            .filter_map(|node| node.actual_time_ms)
            .fold(0.0f64, f64::max);
        let share: Vec<f32> = nodes
            .iter()
            .map(|&index| {
                let node = &plan.nodes[index as usize];
                match view.cost_shares(node) {
                    Some((own, _)) => own,
                    None if longest_time > 0.0 => {
                        (node.actual_time_ms.unwrap_or(0.0) / longest_time).clamp(0.0, 1.0) as f32
                    }
                    None => 0.0,
                }
            })
            .collect();

        // A gap in the plan indices after a box is the subtree it hides.
        let hidden: Vec<(u32, u32)> = (0..count)
            .filter_map(|position| {
                let next = nodes.get(position + 1).map_or(plan.nodes.len(), |next| *next as usize);
                let under = next - nodes[position] as usize - 1;
                (under > 0).then_some((position as u32, under as u32))
            })
            .collect();

        let bounds = if count == 0 {
            DiagramRect::default()
        } else {
            DiagramRect {
                x: 0.0,
                y: 0.0,
                width: (columns.len() - 1) as f32 * PITCH_X + BOX_W,
                height: (leaves - 1) as f32 * PITCH_Y + BOX_H,
            }
        };
        Self {
            key: (view.id, view.revision()),
            plan,
            nodes,
            top,
            parent,
            has_shares: share.iter().any(|share| *share > 0.0),
            share,
            columns,
            hidden,
            bounds,
        }
    }

    pub(in crate::app) fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Everything the diagram covers.
    pub(in crate::app) fn bounds(&self) -> DiagramRect {
        self.bounds
    }

    /// The plan node of the box at `position`.
    pub(in crate::app) fn node_index(&self, position: usize) -> usize {
        self.nodes[position] as usize
    }

    pub(in crate::app) fn node(&self, position: usize) -> &PlanNode {
        &self.plan.nodes[self.node_index(position)]
    }

    /// The box a plan node has, `None` while it is hidden under a collapsed node.
    pub(in crate::app) fn position_of(&self, node: usize) -> Option<usize> {
        self.nodes.binary_search(&(node as u32)).ok()
    }

    pub(in crate::app) fn rect(&self, position: usize) -> DiagramRect {
        DiagramRect {
            x: self.node(position).depth as f32 * PITCH_X,
            y: self.top[position],
            width: BOX_W,
            height: BOX_H,
        }
    }

    pub(in crate::app) fn share(&self, position: usize) -> f32 {
        self.share[position]
    }

    /// How many nodes the box hides, when it is collapsed.
    pub(in crate::app) fn hidden(&self, position: usize) -> Option<u32> {
        self.hidden
            .binary_search_by_key(&(position as u32), |(at, _)| *at)
            .ok()
            .map(|at| self.hidden[at].1)
    }

    /// The box under a point of the diagram.
    pub(in crate::app) fn hit(&self, point: DiagramPoint) -> Option<usize> {
        if point.x < 0.0 || point.y < 0.0 {
            return None;
        }
        let column = (point.x / PITCH_X) as usize;
        if point.x - column as f32 * PITCH_X > BOX_W {
            return None;
        }
        let column = self.columns.get(column)?;
        let first = column.partition_point(|&at| self.top[at as usize] + BOX_H <= point.y);
        let position = *column.get(first)? as usize;
        (self.top[position] <= point.y).then_some(position)
    }

    /// The columns whose boxes can touch `area`.
    fn columns_of_boxes(&self, area: DiagramRect) -> std::ops::Range<usize> {
        if self.columns.is_empty() || area.right() < 0.0 {
            return 0..0;
        }
        let first = ((area.x - BOX_W) / PITCH_X).ceil().max(0.0) as usize;
        let end = ((area.right() / PITCH_X).floor() as usize).saturating_add(1).min(self.columns.len());
        first..end
    }

    /// The boxes that touch `area`, column by column.
    pub(in crate::app) fn boxes_in(&self, area: DiagramRect) -> impl Iterator<Item = usize> + '_ {
        self.columns_of_boxes(area).flat_map(move |column| {
            let column = &self.columns[column];
            let first = column.partition_point(|&at| self.top[at as usize] + BOX_H <= area.y);
            let end = column.partition_point(|&at| self.top[at as usize] < area.bottom()).max(first);
            column[first..end].iter().map(|&at| at as usize)
        })
    }

    /// The boxes whose parent is the box at `position`: one stretch of the next column, as the parents are in the
    /// order of their children.
    pub(in crate::app) fn children(&self, position: usize) -> impl Iterator<Item = usize> + '_ {
        let column = self.columns.get(self.node(position).depth as usize + 1).map_or(&[][..], Vec::as_slice);
        let first = column.partition_point(|&at| self.parent[at as usize] < position as u32);
        let end = column.partition_point(|&at| self.parent[at as usize] <= position as u32);
        column[first..end].iter().map(|&at| at as usize)
    }

    /// The vertical extent of the edge into a box (a root has none: its own middle).
    fn span(&self, position: usize) -> (f32, f32) {
        let middle = self.top[position] + BOX_H / 2.0;
        match self.parent[position] {
            NONE => (middle, middle),
            parent => {
                let above = self.top[parent as usize] + BOX_H / 2.0;
                (middle.min(above), middle.max(above))
            }
        }
    }

    /// The edge into the box at `position`, from its parent.
    pub(in crate::app) fn edge(&self, position: usize) -> Option<Edge> {
        let parent = self.parent[position];
        if parent == NONE {
            return None;
        }
        let (above, here) = (self.rect(parent as usize), self.rect(position));
        Some(Edge {
            from: DiagramPoint { x: above.right(), y: above.y + BOX_H / 2.0 },
            to: DiagramPoint { x: here.x, y: here.y + BOX_H / 2.0 },
            channel: here.x - GAP_X / 2.0,
        })
    }

    /// The boxes whose edge from the parent touches `area`. Within a column both ends of the extent grow
    /// with the position (the parents are in the order of their children), so the edges in view are one
    /// stretch found by binary search.
    pub(in crate::app) fn edges_in(&self, area: DiagramRect) -> impl Iterator<Item = usize> + '_ {
        let columns = if self.columns.len() < 2 || area.right() < 0.0 {
            0..0
        } else {
            // Column `d` holds the edges between the columns d - 1 and d.
            let first = ((area.x / PITCH_X).ceil().max(1.0)) as usize;
            let last = (((area.right() - BOX_W) / PITCH_X).floor() + 1.0).max(0.0) as usize;
            first..last.saturating_add(1).min(self.columns.len())
        };
        columns.flat_map(move |column| {
            let column = &self.columns[column];
            let first = column.partition_point(|&at| self.span(at as usize).1 < area.y);
            let end = column.partition_point(|&at| self.span(at as usize).0 <= area.bottom()).max(first);
            column[first..end]
                .iter()
                .map(|&at| at as usize)
                .filter(|&at| self.parent[at] != NONE)
        })
    }
}

/// The two texts of a box that carry a number, as the language on screen writes them. `{rows}` stands
/// where the count goes.
#[derive(Debug, Clone)]
pub(in crate::app) struct Labels {
    est: String,
    actual: String,
}

const ROWS: &str = "{rows}";

impl Labels {
    /// Reads the texts in the language on screen (on the UI thread: a worker may not know it).
    pub(in crate::app) fn current() -> Self {
        Self {
            est: t!("explain.diagram_est", rows = ROWS).into_owned(),
            actual: t!("explain.diagram_actual", rows = ROWS).into_owned(),
        }
    }
}

/// What a box says about its node.
#[derive(Debug, PartialEq)]
pub(in crate::app) struct BoxText<'a> {
    pub(in crate::app) operation: &'a str,
    /// The table or index; a node without one says its detail (the condition) there.
    pub(in crate::app) object: Option<&'a str>,
    pub(in crate::app) estimated: Option<String>,
    /// With Analyze: the rows it produced and the time it took.
    pub(in crate::app) actual: Option<String>,
}

pub(in crate::app) fn box_text<'a>(node: &'a PlanNode, labels: &Labels) -> BoxText<'a> {
    let actual = match (node.actual_rows, node.actual_time_ms) {
        (Some(rows), Some(ms)) => Some(format!("{} · {} ms", labels.actual.replace(ROWS, &fmt_rows(rows)), fmt_ms(ms))),
        (Some(rows), None) => Some(labels.actual.replace(ROWS, &fmt_rows(rows))),
        (None, Some(ms)) => Some(format!("{} ms", fmt_ms(ms))),
        (None, None) => None,
    };
    BoxText {
        operation: &node.operation,
        object: node.object.as_deref().or(node.detail.as_deref()),
        estimated: node.est_rows.map(|rows| labels.est.replace(ROWS, &fmt_rows(rows))),
        actual,
    }
}

// ---- SVG -----------------------------------------------------------------------------

/// Margin around the drawing, diagram units.
const PADDING: f32 = 24.0;
const FONT: &str = "Helvetica, Arial, sans-serif";
// The export is always light, whatever theme is on screen: it goes into documents and tickets (the ER
// diagram's export does the same).
const PAPER: &str = "#ffffff";
const SURFACE: [u8; 3] = [0xf4, 0xf5, 0xf7];
const ACCENT: [u8; 3] = [0x2a, 0x62, 0xb5];
const TEXT: &str = "#1f2329";
const MUTED: &str = "#555b66";
const WARNING: &str = "#955f00";
const LINE: &str = "#9aa1ad";
const OUTLINE: &str = "#b9bfc9";

fn mix(over: [u8; 3], under: [u8; 3], amount: f32) -> String {
    let channel = |at: usize| {
        (f32::from(over[at]) * amount + f32::from(under[at]) * (1.0 - amount)).round() as u8
    };
    format!("#{:02x}{:02x}{:02x}", channel(0), channel(1), channel(2))
}

/// `text` cut to `max` characters, with an ellipsis (a box is `BOX_W` wide, which the SVG cannot measure).
fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

impl PlanLayout {
    /// The whole diagram as an SVG, in the light palette.
    pub(in crate::app) fn svg(&self, labels: &Labels) -> String {
        use super::diagram::export::xml;
        let width = self.bounds.width + 2.0 * PADDING;
        let height = self.bounds.height + 2.0 * PADDING;
        let mut svg = String::with_capacity(self.len() * 700 + 512);
        let _ = write!(
            svg,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\" font-family=\"{FONT}\" font-size=\"11\">\n\
             <rect width=\"{width}\" height=\"{height}\" fill=\"{PAPER}\"/>\n<g transform=\"translate({PADDING} {PADDING})\">\n",
        );
        let _ = writeln!(svg, "<g fill=\"none\" stroke=\"{LINE}\" stroke-width=\"1.2\">");
        for position in 0..self.len() {
            if let Some(edge) = self.edge(position) {
                let _ = writeln!(
                    svg,
                    "<path d=\"M{} {}H{}V{}H{}\"/>",
                    edge.from.x, edge.from.y, edge.channel, edge.to.y, edge.to.x
                );
            }
        }
        svg.push_str("</g>\n");
        for position in 0..self.len() {
            let (node, rect) = (self.node(position), self.rect(position));
            let text = box_text(node, labels);
            let share = self.share(position);
            let fill = mix(ACCENT, SURFACE, tint(share, false));
            let _ = writeln!(
                svg,
                "<rect x=\"{}\" y=\"{}\" width=\"{BOX_W}\" height=\"{BOX_H}\" rx=\"4\" fill=\"{fill}\" stroke=\"{OUTLINE}\"/>",
                rect.x, rect.y
            );
            let flagged = PlanView::is_misestimated(node);
            if flagged {
                let _ = writeln!(
                    svg,
                    "<rect x=\"{}\" y=\"{}\" width=\"3\" height=\"{BOX_H}\" rx=\"1.5\" fill=\"{WARNING}\"/>",
                    rect.x, rect.y
                );
            }
            let left = rect.x + 10.0;
            let mut line = |offset: f32, color: &str, weight: &str, content: &str| {
                let _ = writeln!(
                    svg,
                    "<text x=\"{left}\" y=\"{}\" fill=\"{color}\" font-weight=\"{weight}\">{}</text>",
                    rect.y + offset,
                    xml(content)
                );
            };
            line(16.0, TEXT, "600", &cut(text.operation, 30));
            if let Some(object) = text.object {
                line(31.0, MUTED, "400", &cut(object, 40));
            }
            if let Some(estimated) = &text.estimated {
                line(46.0, MUTED, "400", estimated);
            }
            if let Some(actual) = &text.actual {
                line(61.0, if flagged { WARNING } else { TEXT }, "400", &cut(actual, 40));
            }
            let label = if self.plan_has_shares() { fmt_share(share) } else { String::new() };
            if !label.is_empty() {
                let _ = writeln!(
                    svg,
                    "<text x=\"{}\" y=\"{}\" fill=\"{MUTED}\" text-anchor=\"end\">{}</text>",
                    rect.right() - 8.0,
                    rect.y + 16.0,
                    xml(&label)
                );
            }
            if let Some(under) = self.hidden(position) {
                let _ = writeln!(
                    svg,
                    "<text x=\"{}\" y=\"{}\" fill=\"{MUTED}\" text-anchor=\"end\">+{under}</text>",
                    rect.right() - 8.0,
                    rect.bottom() - 6.0
                );
            }
        }
        svg.push_str("</g>\n</svg>\n");
        svg
    }

    /// Whether the boxes carry a share worth a label (the plan has costs or times).
    pub(in crate::app) fn plan_has_shares(&self) -> bool {
        self.has_shares
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_view::fixtures;
    use engine_plan::{ExplainDialect, ExplainMode};

    fn layout_of(view: &PlanView) -> PlanLayout {
        PlanLayout::build(view)
    }

    fn fixture(dialect: ExplainDialect, mode: ExplainMode, path: &str) -> PlanLayout {
        layout_of(&fixtures::view(dialect, mode, path))
    }

    /// Every property the drawing relies on, for any layout.
    fn assert_sound(layout: &PlanLayout) {
        let count = layout.len();
        // No two boxes share area.
        let mut by_column: Vec<Vec<DiagramRect>> = vec![Vec::new(); layout.columns.len()];
        for position in 0..count {
            let rect = layout.rect(position);
            by_column[layout.node(position).depth as usize].push(rect);
        }
        for column in &by_column {
            for pair in column.windows(2) {
                assert!(pair[0].bottom() + GAP_Y <= pair[1].y + 1e-3, "{pair:?}");
            }
        }
        if count <= 400 {
            for a in 0..count {
                for b in a + 1..count {
                    assert!(!layout.rect(a).intersects(&layout.rect(b)), "boxes {a} and {b} overlap");
                }
            }
        }
        // The columns list every box once, in order, and both ends of the edges grow along them.
        let listed: usize = layout.columns.iter().map(Vec::len).sum();
        assert_eq!(listed, count);
        for column in &layout.columns {
            for pair in column.windows(2) {
                let (before, after) = (layout.span(pair[0] as usize), layout.span(pair[1] as usize));
                assert!(before.0 <= after.0 && before.1 <= after.1, "{before:?} {after:?}");
            }
        }
        // Edges join the box to the box of its parent node, one level up.
        for position in 0..count {
            let node = layout.node(position);
            match layout.edge(position) {
                None => assert_eq!(node.depth, 0),
                Some(edge) => {
                    let (here, above) = (layout.rect(position), layout.rect(layout.parent[position] as usize));
                    assert_eq!(layout.node(layout.parent[position] as usize).depth + 1, node.depth);
                    assert_eq!((edge.from.x, edge.to.x), (above.right(), here.x));
                    assert!(edge.from.x < edge.channel && edge.channel < edge.to.x);
                    assert_eq!(edge.from.y, above.y + BOX_H / 2.0);
                    assert_eq!(edge.to.y, here.y + BOX_H / 2.0);
                }
            }
            // The box is inside the bounds and found where it is.
            let rect = layout.rect(position);
            assert!(rect.is_inside(&layout.bounds(), 1e-3), "{rect:?}");
            assert_eq!(layout.hit(rect.center()), Some(position));
        }
    }

    #[test]
    fn every_node_of_every_dialect_gets_a_box_without_overlap_and_with_its_edge() {
        let fixtures = [
            (ExplainDialect::Postgres, ExplainMode::Analyze, "postgres/join_analyze.json"),
            (ExplainDialect::Postgres, ExplainMode::Estimate, "postgres/cte_estimate.json"),
            (ExplainDialect::Postgres, ExplainMode::Analyze, "postgres/nested_analyze.json"),
            (ExplainDialect::MySql, ExplainMode::Analyze, "mysql/union_analyze.txt"),
            (ExplainDialect::MySql, ExplainMode::Estimate, "mysql/join_estimate.json"),
            (ExplainDialect::MariaDb, ExplainMode::Analyze, "mariadb/nested_analyze.json"),
            (ExplainDialect::Sqlite, ExplainMode::Estimate, "sqlite/join_estimate.tsv"),
            (ExplainDialect::Sqlite, ExplainMode::Estimate, "sqlite/union_estimate.tsv"),
            (ExplainDialect::ClickHouse, ExplainMode::Estimate, "clickhouse/union_estimate.json"),
            (ExplainDialect::DuckDb, ExplainMode::Analyze, "duckdb/join_analyze.json"),
            (ExplainDialect::Oracle, ExplainMode::Estimate, "oracle/join_estimate.tsv"),
            (ExplainDialect::Db2, ExplainMode::Estimate, "db2/join_estimate.tsv"),
            (ExplainDialect::Firebird, ExplainMode::Estimate, "firebird/join_estimate.txt"),
            (ExplainDialect::Firebird, ExplainMode::Estimate, "firebird/subquery_estimate.txt"),
            (ExplainDialect::Firebird, ExplainMode::Estimate, "firebird/legacy_join_estimate.txt"),
        ];
        for (dialect, mode, path) in fixtures {
            let view = fixtures::view(dialect, mode, path);
            let layout = layout_of(&view);
            assert_eq!(layout.len(), view.plan.nodes.len(), "{path}: a box for every node");
            assert!(layout.len() > 1, "{path}");
            assert_sound(&layout);
            // The edge of a box ends at the box of the node the engine names as its parent.
            for position in 0..layout.len() {
                let node = layout.node(position);
                let parent = layout.parent[position];
                assert_eq!(
                    (parent != NONE).then(|| layout.node_index(parent as usize)),
                    node.parent,
                    "{path}: node {}",
                    layout.node_index(position)
                );
            }
        }
    }

    #[test]
    fn a_parent_sits_between_its_first_and_last_child_and_the_rows_follow_the_list() {
        let layout = fixture(ExplainDialect::Postgres, ExplainMode::Estimate, "postgres/cte_estimate.json");
        for position in 0..layout.len() {
            let children: Vec<usize> = (0..layout.len()).filter(|child| layout.parent[*child] == position as u32).collect();
            if let (Some(first), Some(last)) = (children.first(), children.last()) {
                let middle = (layout.top[*first] + layout.top[*last]) / 2.0;
                assert!((layout.top[position] - middle).abs() < 1e-3);
            }
        }
        // Leaves go down the page in the order of the Tree list.
        let leaves: Vec<f32> = (0..layout.len())
            .filter(|position| layout.last_child_free(*position))
            .map(|position| layout.top[position])
            .collect();
        assert!(leaves.windows(2).all(|pair| pair[0] < pair[1]), "{leaves:?}");
    }

    impl PlanLayout {
        fn last_child_free(&self, position: usize) -> bool {
            !(0..self.len()).any(|child| self.parent[child] == position as u32)
        }
    }

    #[test]
    fn collapsing_a_node_takes_its_subtree_out_and_says_how_many_it_hides() {
        let mut view = fixtures::view(ExplainDialect::Postgres, ExplainMode::Estimate, "postgres/cte_estimate.json");
        let full = layout_of(&view);
        let total = full.len();
        assert!(full.hidden.is_empty());
        let target = (0..total).find(|node| view.has_children(*node) && *node > 0).expect("a subtree below the root");
        let under = (target + 1..total).take_while(|node| view.node(*node).unwrap().depth > view.node(target).unwrap().depth).count();
        view.toggle(target);
        let collapsed = layout_of(&view);
        assert_ne!(collapsed.key, full.key, "a new set of visible nodes is a new layout");
        assert_eq!(collapsed.len(), total - under);
        assert!(collapsed.position_of(target + 1).is_none() || under == 0);
        let position = collapsed.position_of(target).unwrap();
        assert_eq!(collapsed.hidden(position), Some(under as u32));
        assert_eq!(collapsed.hidden.len(), 1);
        assert_sound(&collapsed);
        // A node after the subtree stays, above where it was.
        assert!(collapsed.bounds().height <= full.bounds().height);
        view.toggle(target);
        assert_eq!(layout_of(&view).len(), total);
        // Collapsing the root leaves one box that hides the rest.
        view.toggle(0);
        let root = layout_of(&view);
        assert_eq!((root.len(), root.hidden(0)), (1, Some(total as u32 - 1)));
        assert_eq!(root.bounds().height, BOX_H);
        assert_sound(&root);
    }

    #[test]
    fn the_children_of_a_box_are_the_boxes_that_name_it_as_their_parent() {
        for (dialect, mode, path) in [
            (ExplainDialect::Postgres, ExplainMode::Estimate, "postgres/cte_estimate.json"),
            (ExplainDialect::MySql, ExplainMode::Analyze, "mysql/union_analyze.txt"),
        ] {
            let layout = fixture(dialect, mode, path);
            let mut counted = 0;
            for position in 0..layout.len() {
                let children: Vec<usize> = layout.children(position).collect();
                let expected: Vec<usize> = (0..layout.len()).filter(|child| layout.parent[*child] == position as u32).collect();
                assert_eq!(children, expected, "{path}: box {position}");
                counted += children.len();
            }
            assert_eq!(counted, layout.len() - 1, "{path}: every box but the root is somebody's child");
        }
    }

    #[test]
    fn a_click_finds_the_box_and_the_gaps_find_none() {
        let layout = fixture(ExplainDialect::Postgres, ExplainMode::Analyze, "postgres/join_analyze.json");
        let first = layout.rect(0);
        assert_eq!(layout.hit(DiagramPoint { x: first.x + 5.0, y: first.y + 5.0 }), Some(0));
        assert_eq!(layout.hit(DiagramPoint { x: first.right() + 2.0, y: first.y + 5.0 }), None, "the channel");
        assert_eq!(layout.hit(DiagramPoint { x: first.x + 5.0, y: first.bottom() + 1.0 }), None, "below the box");
        assert_eq!(layout.hit(DiagramPoint { x: -3.0, y: 5.0 }), None);
        assert_eq!(layout.hit(DiagramPoint { x: 1e7, y: 5.0 }), None);
    }

    #[test]
    fn the_boxes_and_edges_in_view_are_the_ones_that_touch_it() {
        let view = PlanView::new(fixtures::synthetic(3000), ExplainDialect::Postgres, ExplainMode::Analyze, String::new());
        let layout = layout_of(&view);
        assert_sound(&layout);
        let bounds = layout.bounds();
        for area in [
            DiagramRect { x: 0.0, y: 0.0, width: 900.0, height: 500.0 },
            DiagramRect { x: 1234.0, y: 20_000.0, width: 700.0, height: 900.0 },
            DiagramRect { x: bounds.width - 100.0, y: bounds.height - 100.0, width: 800.0, height: 800.0 },
            DiagramRect { x: -500.0, y: -500.0, width: 600.0, height: 600.0 },
            DiagramRect { x: 1e7, y: 0.0, width: 100.0, height: 100.0 },
            bounds,
        ] {
            let touching: Vec<usize> = (0..layout.len()).filter(|p| layout.rect(*p).intersects(&area)).collect();
            let mut found: Vec<usize> = layout.boxes_in(area).collect();
            found.sort_unstable();
            assert_eq!(found, touching, "boxes in {area:?}");
            // An edge is in view when the box of its child or of its parent is, or its elbow crosses the view.
            let edge_touches = |position: usize| {
                layout.edge(position).is_some_and(|edge| {
                    let spans = DiagramRect {
                        x: edge.from.x,
                        y: edge.from.y.min(edge.to.y),
                        width: edge.to.x - edge.from.x,
                        height: (edge.from.y - edge.to.y).abs(),
                    };
                    spans.x <= area.right() && spans.right() >= area.x && spans.y <= area.bottom() && spans.bottom() >= area.y
                })
            };
            let touching: Vec<usize> = (0..layout.len()).filter(|p| edge_touches(*p)).collect();
            let mut found: Vec<usize> = layout.edges_in(area).collect();
            found.sort_unstable();
            assert_eq!(found, touching, "edges in {area:?}");
        }
        // A window of the diagram finds a few of 3000, not all.
        let window = DiagramRect { x: 600.0, y: 2000.0, width: 900.0, height: 600.0 };
        assert!(layout.boxes_in(window).count() < 60 && layout.edges_in(window).count() < 60);
    }

    #[test]
    fn boxes_are_tinted_by_cost_else_by_time_else_not_at_all() {
        let postgres = fixture(ExplainDialect::Postgres, ExplainMode::Analyze, "postgres/join_analyze.json");
        assert!((0..postgres.len()).all(|p| (0.0..=1.0).contains(&postgres.share(p))));
        assert!((0..postgres.len()).any(|p| postgres.share(p) > 0.05), "some node carries the cost");
        // DuckDB reports no cost: the time decides, and the slowest operator is the hottest.
        let duckdb = fixture(ExplainDialect::DuckDb, ExplainMode::Analyze, "duckdb/join_analyze.json");
        let hottest = (0..duckdb.len()).map(|p| duckdb.share(p)).fold(0.0f32, f32::max);
        assert!((hottest - 1.0).abs() < 1e-6, "{hottest}");
        // SQLite has neither.
        let sqlite = fixture(ExplainDialect::Sqlite, ExplainMode::Estimate, "sqlite/join_estimate.tsv");
        assert!(!sqlite.plan_has_shares());
        assert!(tint(0.0, false) == 0.0 && tint(0.0, true) == 0.0);
        assert!((tint(1.0, false) - MAX_TINT).abs() < 1e-6 && (tint(1.0, true) - MAX_TINT_DARK).abs() < 1e-6);
        // A small share shows in both, and the dark theme's is the stronger.
        assert!(tint(0.04, false) > 0.05 && tint(0.04, true) > tint(0.04, false));
        assert!(tint(0.5, false) < tint(0.9, false) && tint(0.5, true) < tint(0.9, true), "monotonic");
    }

    #[test]
    fn a_box_says_the_operation_the_object_the_estimate_and_with_analyze_the_actual() {
        let labels = Labels { est: "est. {rows} rows".into(), actual: "actual {rows} rows".into() };
        let node = PlanNode {
            operation: "Seq Scan".into(),
            object: Some("orders".into()),
            est_rows: Some(1200.0),
            actual_rows: Some(5.0),
            actual_time_ms: Some(0.25),
            ..PlanNode::default()
        };
        assert_eq!(
            box_text(&node, &labels),
            BoxText {
                operation: "Seq Scan",
                object: Some("orders"),
                estimated: Some("est. 1,200 rows".into()),
                actual: Some("actual 5 rows · 0.250 ms".into()),
            }
        );
        let estimate_only = PlanNode { actual_rows: None, actual_time_ms: None, detail: Some("(a = 1)".into()), object: None, ..node };
        let text = box_text(&estimate_only, &labels);
        assert_eq!((text.object, text.actual), (Some("(a = 1)"), None));
    }

    #[test]
    fn the_svg_draws_every_box_and_edge_and_escapes_what_the_server_said() {
        let mut view = fixtures::view(ExplainDialect::Postgres, ExplainMode::Analyze, "postgres/join_analyze.json");
        let labels = Labels { est: "est. {rows} rows".into(), actual: "actual {rows} rows".into() };
        let layout = layout_of(&view);
        let svg = layout.svg(&labels);
        assert!(svg.starts_with("<svg ") && svg.trim_end().ends_with("</svg>"));
        assert_eq!(svg.matches(" rx=\"4\"").count(), layout.len(), "a rect per box");
        assert_eq!(svg.matches("<path ").count(), layout.len() - 1, "an edge per child");
        assert!(svg.contains("actual ") && svg.contains(" ms"));
        // Text from the server never opens a tag.
        let mut plan = (*view.plan).clone();
        plan.nodes[0].operation = "A <b> & \"c\"".into();
        view = PlanView::new(plan, ExplainDialect::Postgres, ExplainMode::Analyze, String::new());
        let svg = layout_of(&view).svg(&labels);
        assert!(svg.contains("A &lt;b&gt; &amp; &quot;c&quot;") && !svg.contains("<b>"));
        // It is a picture resvg reads, and a PNG comes out of it.
        let png = super::super::diagram::export::rasterize(&svg).expect("the SVG rasterises");
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
    }

    #[test]
    fn a_ten_thousand_node_plan_lays_out_in_milliseconds_and_stays_sound() {
        let view = PlanView::new(fixtures::synthetic(10_000), ExplainDialect::Postgres, ExplainMode::Analyze, String::new());
        let started = std::time::Instant::now();
        let layout = layout_of(&view);
        let elapsed = started.elapsed();
        eprintln!("layout of 10000 nodes: {elapsed:?}");
        assert_eq!(layout.len(), 10_000);
        assert_sound(&layout);
        assert!(elapsed < std::time::Duration::from_millis(250), "{elapsed:?}");
        let started = std::time::Instant::now();
        let view = PlanView::new(fixtures::synthetic(50_000), ExplainDialect::Postgres, ExplainMode::Analyze, String::new());
        let layout = layout_of(&view);
        eprintln!("layout of 50000 nodes: {:?}", started.elapsed());
        assert_eq!(layout.len(), 50_000);
    }
}
