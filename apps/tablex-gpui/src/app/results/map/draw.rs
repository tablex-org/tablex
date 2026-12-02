//! Painting of a map: the coordinate grid and its labels, then the shapes.
//!
//! One pass over the shapes, no entity and no element per shape. A shape is skipped by its box
//! when it is off the screen; a line or polygon smaller than a pixel is a dot; the vertices of the
//! rest are dropped while they stay within half a pixel of the one before (pixel tolerance), so the
//! work at a low zoom follows the pixels on screen and not the vertices in the data. Polygons and
//! lines are collected into a few paths (a batch of shapes each) and points are quads: a
//! 50 000-shape result is a few hundred draw items, not 50 000. The buffers the pass needs live in
//! [`Scratch`], kept between frames, so a frame allocates only what the path builders take.

use super::super::super::*;
use super::Space;
use crate::geo::clip;
use crate::geo::view::{
    format_number, mercator_latitude, mercator_longitude, mercator_x, mercator_y, tick_decimals, tick_steps, View,
    EARTH_RADIUS,
};
use crate::geo::{GeoSet, Kind};
use gpui::{point, quad, size, Bounds, PathBuilder, PathStyle, Pixels, Rgba};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Shapes per painted path.
const FILL_BATCH: usize = 200;
const STROKE_BATCH: usize = 400;
/// Vertices closer than this to the last one kept are dropped, in pixels.
const TOLERANCE: f64 = 0.5;
/// Parts with a vertex farther than this from the area are cut to it first (`f32` paths lose the
/// edges that cross the view at millions of pixels).
const CLIP_LIMIT: f64 = 30_000.0;
const DOT_RADIUS: f32 = 3.5;
/// Up to this many dots are quads (a round dot with a ring); more are batched hexagon paths.
const QUAD_DOT_LIMIT: usize = 1_500;
const DOTS_PER_PATH: usize = 1_500;
const OCCUPANCY_CELL: f64 = 3.0;
const MAX_HIGHLIGHTED: usize = 256;

/// What the last paint did (tests and measurements read it).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(in crate::app) struct PaintStats {
    /// Shapes in the set.
    pub shapes: u32,
    /// Shapes whose box was on the screen.
    pub visible: u32,
    /// Vertices put into paths after the pixel tolerance.
    pub vertices: u32,
    /// Points and sub-pixel shapes painted as dots.
    pub dots: u32,
    /// Paths handed to the window.
    pub paths: u32,
    /// Wall time of the whole paint pass, in microseconds.
    pub micros: u32,
    /// Of which: handing the batched paths to the window (building and binning them), the dots, the grid.
    pub path_micros: u32,
    pub dot_micros: u32,
    pub grid_micros: u32,
}

/// Buffers kept between frames.
#[derive(Default)]
pub(super) struct Scratch {
    occupied: Vec<u64>,
    columns: usize,
    rows: usize,
    dots: Vec<[f32; 2]>,
    verts: Vec<[f64; 2]>,
    clipped: Vec<[f64; 2]>,
    spare: Vec<[f64; 2]>,
    highlight: Vec<u32>,
}

impl Scratch {
    fn begin(&mut self, width: f64, height: f64) {
        self.columns = (width / OCCUPANCY_CELL).ceil() as usize + 1;
        self.rows = (height / OCCUPANCY_CELL).ceil() as usize + 1;
        let words = (self.columns * self.rows).div_ceil(64);
        self.occupied.clear();
        self.occupied.resize(words, 0);
        self.dots.clear();
        self.highlight.clear();
    }

    /// Marks the cell of a dot; false when another dot already took it.
    fn take(&mut self, x: f64, y: f64) -> bool {
        if x < 0.0 || y < 0.0 {
            return true;
        }
        let (cx, cy) = ((x / OCCUPANCY_CELL) as usize, (y / OCCUPANCY_CELL) as usize);
        if cx >= self.columns || cy >= self.rows {
            return true;
        }
        let bit = cy * self.columns + cx;
        let (word, mask) = (bit / 64, 1u64 << (bit % 64));
        let free = self.occupied[word] & mask == 0;
        self.occupied[word] |= mask;
        free
    }
}

/// `(value, display position)` of the ticks of one axis.
type Ticks = Vec<(f64, f64)>;

/// What the grid labels say.
#[derive(Debug, Clone, Copy)]
pub(super) struct Axes {
    pub x: &'static str,
    pub y: &'static str,
}

pub(super) struct Frame {
    pub set: Arc<GeoSet>,
    pub view: View,
    pub space: Space,
    pub hover: Option<u32>,
    pub selected_row: Option<u32>,
    pub axes: Axes,
    pub scratch: Rc<RefCell<Scratch>>,
    pub stats: Rc<Cell<PaintStats>>,
}

/// The data's own rectangle for a display rectangle (the raw coordinates of what is on screen).
pub(super) fn raw_rect(space: Space, display: [f64; 4]) -> [f64; 4] {
    match space {
        Space::Raw => display,
        Space::Mercator => [
            mercator_longitude(display[0]),
            mercator_latitude(display[1]),
            mercator_longitude(display[2]),
            mercator_latitude(display[3]),
        ],
    }
}

pub(super) fn paint(frame: &Frame, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let started = Instant::now();
    let mut view = frame.view;
    view.width = f64::from(bounds.size.width);
    view.height = f64::from(bounds.size.height);
    if view.width < 2.0 || view.height < 2.0 {
        return;
    }
    paint_grid(frame, &view, bounds.origin, window, cx);
    let grid_micros = started.elapsed().as_micros() as u32;
    let mut stats = PaintStats { shapes: frame.set.len() as u32, ..Default::default() };
    {
        let mut scratch = frame.scratch.borrow_mut();
        paint_shapes(frame, &view, bounds.origin, &mut scratch, &mut stats, window);
    }
    stats.grid_micros = grid_micros;
    stats.micros = started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
    frame.stats.set(stats);
}

fn pixel(origin: Pixels, offset: f64) -> Pixels {
    origin + px(offset as f32)
}

// ---- grid ---------------------------------------------------------------------------------------

fn paint_grid(frame: &Frame, view: &View, origin: gpui::Point<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let visible = view.visible();
    // Ticks in the units the data is written in; on the OpenStreetMap layer, in degrees.
    let (x_ticks, y_ticks): (Ticks, Ticks) = match frame.space {
        Space::Raw => (
            ticks(visible[0], visible[2], view.width / 110.0, |v| v),
            ticks(visible[1], visible[3], view.height / 70.0, |v| v),
        ),
        Space::Mercator => (
            ticks(mercator_longitude(visible[0]), mercator_longitude(visible[2]), view.width / 110.0, mercator_x),
            ticks(mercator_latitude(visible[1]), mercator_latitude(visible[3]), view.height / 70.0, mercator_y),
        ),
    };
    let line = Rgba { a: theme::border().a * 0.7, ..theme::border() };
    let mut lines = PathBuilder::stroke(px(1.0));
    let mut any = false;
    // Display position -> pixel; lines snap to the pixel centre so they stay one pixel wide.
    for &(_, at) in &x_ticks {
        let sx = (view.to_screen(at, 0.0).0).round() + 0.5;
        lines.move_to(point(pixel(origin.x, sx), origin.y));
        lines.line_to(point(pixel(origin.x, sx), origin.y + px(view.height as f32)));
        any = true;
    }
    for &(_, at) in &y_ticks {
        let sy = (view.to_screen(0.0, at).1).round() + 0.5;
        lines.move_to(point(origin.x, pixel(origin.y, sy)));
        lines.line_to(point(origin.x + px(view.width as f32), pixel(origin.y, sy)));
        any = true;
    }
    if any {
        if let Ok(path) = lines.build() {
            window.paint_path(path, line);
        }
    }
    let x_step = ticks_step(&x_ticks);
    let y_step = ticks_step(&y_ticks);
    let muted = theme::text_faint();
    for &(value, at) in &x_ticks {
        let sx = view.to_screen(at, 0.0).0;
        let text = format_number(value, tick_decimals(x_step));
        paint_text(window, cx, &text, point(pixel(origin.x, sx + 3.0), pixel(origin.y, view.height - 14.0)), muted, false);
    }
    for &(value, at) in &y_ticks {
        let sy = view.to_screen(0.0, at).1;
        let text = format_number(value, tick_decimals(y_step));
        paint_text(window, cx, &text, point(pixel(origin.x, 4.0), pixel(origin.y, sy - 13.0)), muted, false);
    }
    // The axis names, in the corners the labels leave free.
    paint_text(window, cx, frame.axes.x, point(pixel(origin.x, view.width - 6.0), pixel(origin.y, view.height - 28.0)), theme::text_muted(), true);
    paint_text(window, cx, frame.axes.y, point(pixel(origin.x, 4.0), pixel(origin.y, 4.0)), theme::text_muted(), false);
}

/// `(value, display position)` of the ticks of an axis between `lo` and `hi`, about `target` of them;
/// `display` turns a value into the display axis (the identity, or Web Mercator).
fn ticks(lo: f64, hi: f64, target: f64, display: impl Fn(f64) -> f64) -> Vec<(f64, f64)> {
    let Some((step, first)) = tick_steps(lo, hi, target.clamp(2.0, 14.0)) else { return Vec::new() };
    let mut out = Vec::new();
    let mut value = first;
    while value <= hi && out.len() < 40 {
        out.push((value, display(value)));
        value += step;
    }
    out
}

fn ticks_step(ticks: &[(f64, f64)]) -> f64 {
    match ticks {
        [a, b, ..] => (b.0 - a.0).abs(),
        _ => 1.0,
    }
}

fn paint_text(window: &mut Window, cx: &mut gpui::App, text: &str, at: gpui::Point<Pixels>, color: Rgba, right_aligned: bool) {
    if text.is_empty() {
        return;
    }
    let style = window.text_style();
    let run = gpui::TextRun { color: color.into(), ..style.to_run(text.len()) };
    let line = window.text_system().shape_line(text.to_owned().into(), px(10.0), &[run], None);
    let origin = if right_aligned { point(at.x - line.width, at.y) } else { at };
    let _ = line.paint(origin, px(12.0), gpui::TextAlign::Left, None, window, cx);
}

// ---- shapes -------------------------------------------------------------------------------------

struct Batches {
    fill: PathBuilder,
    stroke: PathBuilder,
    fill_n: usize,
    stroke_n: usize,
}

fn fill_builder() -> PathBuilder {
    PathBuilder::fill().with_style(PathStyle::Fill(gpui::FillOptions { fill_rule: gpui::FillRule::NonZero }))
}

impl Batches {
    fn new(width: f32) -> Self {
        Self { fill: fill_builder(), stroke: PathBuilder::stroke(px(width)), fill_n: 0, stroke_n: 0 }
    }

    fn flush(&mut self, window: &mut Window, fill: Rgba, stroke: Rgba, width: f32, stats: &mut PaintStats) {
        let started = Instant::now();
        if self.fill_n > 0 {
            let done = std::mem::replace(&mut self.fill, fill_builder());
            if let Ok(path) = done.build() {
                window.paint_path(path, fill);
                stats.paths += 1;
            }
            self.fill_n = 0;
        }
        if self.stroke_n > 0 {
            let done = std::mem::replace(&mut self.stroke, PathBuilder::stroke(px(width)));
            if let Ok(path) = done.build() {
                window.paint_path(path, stroke);
                stats.paths += 1;
            }
            self.stroke_n = 0;
        }
        stats.path_micros += started.elapsed().as_micros() as u32;
    }
}

/// Screen pixels per display unit and, for longitude / latitude data on the tile layer, per degree.
struct Scale {
    /// Pixels per raw x unit.
    x: f64,
    /// Pixels per raw y unit at the centre of the view.
    y: f64,
}

fn paint_shapes(
    frame: &Frame,
    view: &View,
    origin: gpui::Point<Pixels>,
    scratch: &mut Scratch,
    stats: &mut PaintStats,
    window: &mut Window,
) {
    let set = &*frame.set;
    let buf: &[f64] = match frame.space {
        Space::Raw => set.coords(),
        Space::Mercator => set.mercator(),
    };
    // On screen, with a margin for the width of a stroke and the radius of a dot.
    let margin = 8.0 / view.scale;
    let visible = view.visible();
    let raw = raw_rect(frame.space, [visible[0] - margin, visible[1] - margin, visible[2] + margin, visible[3] + margin]);
    let scale = match frame.space {
        Space::Raw => Scale { x: view.scale, y: view.scale },
        Space::Mercator => {
            let per_degree = view.scale * EARTH_RADIUS.to_radians();
            let latitude = mercator_latitude(view.cy).to_radians().cos().max(0.05);
            Scale { x: per_degree, y: per_degree / latitude }
        }
    };
    let accent = theme::accent();
    let fill_color = Rgba { a: 0.22, ..accent };
    let stroke_color = Rgba { a: 0.95, ..accent };
    scratch.begin(view.width, view.height);
    let to = |x: f64, y: f64| view.to_screen(x, y);
    let (ox, oy) = (origin.x, origin.y);
    let mut batches = Batches::new(1.25);
    let clip_rect = [-64.0, -64.0, view.width + 64.0, view.height + 64.0];
    for (index, shape) in set.shapes().iter().enumerate() {
        let b = &shape.bbox;
        if b[2] < raw[0] || b[0] > raw[2] || b[3] < raw[1] || b[1] > raw[3] {
            continue;
        }
        stats.visible += 1;
        if (frame.selected_row == Some(shape.row) || frame.hover == Some(index as u32)) && scratch.highlight.len() < MAX_HIGHLIGHTED {
            scratch.highlight.push(index as u32);
        }
        if shape.kind == Kind::Point {
            let at = &buf[set.part_range(set.parts_of(shape).start)];
            let (sx, sy) = to(at[0], at[1]);
            if scratch.take(sx, sy) {
                scratch.dots.push([sx as f32, sy as f32]);
            }
            continue;
        }
        // Smaller than a pixel both ways: a dot.
        if (b[2] - b[0]) * scale.x < 1.0 && (b[3] - b[1]) * scale.y < 1.0 {
            let first = &buf[set.part_range(set.parts_of(shape).start)];
            let (sx, sy) = to(first[0], first[1]);
            if scratch.take(sx, sy) {
                scratch.dots.push([sx as f32, sy as f32]);
            }
            continue;
        }
        for part in set.parts_of(shape) {
            let coordinates = &buf[set.part_range(part)];
            project(coordinates, view, scratch);
            let verts = std::mem::take(&mut scratch.verts);
            let far = verts.iter().any(|v| v[0].abs() > CLIP_LIMIT || v[1].abs() > CLIP_LIMIT);
            match shape.kind {
                Kind::Polygon if verts.len() >= 3 => {
                    let ring: &[[f64; 2]] = if far {
                        clip::clip_ring(&verts, clip_rect, &mut scratch.clipped, &mut scratch.spare);
                        &scratch.clipped
                    } else {
                        &verts
                    };
                    if ring.len() >= 3 {
                        for (i, v) in ring.iter().enumerate() {
                            let p = point(pixel(ox, v[0]), pixel(oy, v[1]));
                            if i == 0 {
                                batches.fill.move_to(p);
                                batches.stroke.move_to(p);
                            } else {
                                batches.fill.line_to(p);
                                batches.stroke.line_to(p);
                            }
                        }
                        batches.fill.close();
                        batches.stroke.close();
                        stats.vertices += ring.len() as u32;
                    }
                }
                // A line, or a polygon thinner than the tolerance that is left with two vertices.
                _ if verts.len() >= 2 && (shape.kind == Kind::Line || verts.len() == 2) => {
                    if far {
                        for pair in verts.windows(2) {
                            if let Some((a, c)) = clip::clip_segment(pair[0], pair[1], clip_rect) {
                                batches.stroke.move_to(point(pixel(ox, a[0]), pixel(oy, a[1])));
                                batches.stroke.line_to(point(pixel(ox, c[0]), pixel(oy, c[1])));
                            }
                        }
                    } else {
                        for (i, v) in verts.iter().enumerate() {
                            let p = point(pixel(ox, v[0]), pixel(oy, v[1]));
                            if i == 0 {
                                batches.stroke.move_to(p);
                            } else {
                                batches.stroke.line_to(p);
                            }
                        }
                    }
                    stats.vertices += verts.len() as u32;
                }
                _ => {}
            }
            scratch.verts = verts;
        }
        batches.fill_n += usize::from(shape.kind == Kind::Polygon);
        batches.stroke_n += 1;
        if batches.fill_n >= FILL_BATCH || batches.stroke_n >= STROKE_BATCH {
            batches.flush(window, fill_color, stroke_color, 1.25, stats);
        }
    }
    batches.flush(window, fill_color, stroke_color, 1.25, stats);
    // Points over the polygons and lines.
    let dots_started = Instant::now();
    let background = Rgba { a: 0.85, ..theme::background() };
    if scratch.dots.len() <= QUAD_DOT_LIMIT {
        for dot in &scratch.dots {
            paint_dot(window, point(pixel(ox, f64::from(dot[0])), pixel(oy, f64::from(dot[1]))), DOT_RADIUS, accent, background, 1.0);
        }
    } else {
        // A quad costs a z-order lookup against everything painted before it: tens of thousands of them are slower than
        // the paths of all the polygons. Many dots go into a few paths as small hexagons instead (the ring is dropped).
        const HEXAGON: [[f32; 2]; 6] = [[1.0, 0.0], [0.5, 0.866], [-0.5, 0.866], [-1.0, 0.0], [-0.5, -0.866], [0.5, -0.866]];
        for chunk in scratch.dots.chunks(DOTS_PER_PATH) {
            let mut path = fill_builder();
            for dot in chunk {
                for (i, corner) in HEXAGON.iter().enumerate() {
                    let p = point(pixel(ox, f64::from(dot[0] + corner[0] * DOT_RADIUS)), pixel(oy, f64::from(dot[1] + corner[1] * DOT_RADIUS)));
                    if i == 0 {
                        path.move_to(p);
                    } else {
                        path.line_to(p);
                    }
                }
                path.close();
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, accent);
                stats.paths += 1;
            }
        }
    }
    stats.dots = scratch.dots.len() as u32;
    stats.dot_micros = dots_started.elapsed().as_micros() as u32;
    paint_highlight(frame, view, origin, buf, scratch, window, stats);
}

fn paint_dot(window: &mut Window, center: gpui::Point<Pixels>, radius: f32, color: Rgba, border: Rgba, border_width: f32) {
    window.paint_quad(quad(
        Bounds::centered_at(center, size(px(radius * 2.0), px(radius * 2.0))),
        px(radius),
        color,
        px(border_width),
        border,
        gpui::BorderStyle::default(),
    ));
}

/// The vertices of one part in pixels, dropping those within the tolerance of the last one kept.
fn project(coordinates: &[f64], view: &View, scratch: &mut Scratch) {
    let verts = &mut scratch.verts;
    verts.clear();
    let mut last = [f64::NAN, f64::NAN];
    let (pairs, _) = coordinates.as_chunks::<2>();
    let count = pairs.len();
    for (i, pair) in pairs.iter().enumerate() {
        let (sx, sy) = view.to_screen(pair[0], pair[1]);
        let keep = i + 1 == count || i == 0 || (sx - last[0]).abs() >= TOLERANCE || (sy - last[1]).abs() >= TOLERANCE;
        if keep {
            // The final vertex of a ring sits on the first: it is kept for a line, and harmless for a ring.
            verts.push([sx, sy]);
            last = [sx, sy];
        }
    }
}

/// The hovered shape and the shapes of the selected row, over everything: bolder and in their own colours.
fn paint_highlight(
    frame: &Frame,
    view: &View,
    origin: gpui::Point<Pixels>,
    buf: &[f64],
    scratch: &mut Scratch,
    window: &mut Window,
    stats: &mut PaintStats,
) {
    let set = &*frame.set;
    let (ox, oy) = (origin.x, origin.y);
    let selected = theme::warning();
    let hover = theme::text();
    let background = Rgba { a: 0.9, ..theme::background() };
    let clip_rect = [-64.0, -64.0, view.width + 64.0, view.height + 64.0];
    let list = std::mem::take(&mut scratch.highlight);
    for &index in &list {
        let Some(shape) = set.shapes().get(index as usize) else { continue };
        let color = if frame.selected_row == Some(shape.row) { selected } else { hover };
        if shape.kind == Kind::Point {
            let at = &buf[set.part_range(set.parts_of(shape).start)];
            let (sx, sy) = view.to_screen(at[0], at[1]);
            paint_dot(window, point(pixel(ox, sx), pixel(oy, sy)), DOT_RADIUS + 2.0, color, background, 1.5);
            continue;
        }
        let mut stroke = PathBuilder::stroke(px(2.5));
        let mut fill = fill_builder();
        let mut any_fill = false;
        for part in set.parts_of(shape) {
            project(&buf[set.part_range(part)], view, scratch);
            let verts = std::mem::take(&mut scratch.verts);
            // Vertices far off the area are cut to it, as in the main pass: `f32` path coordinates lose the edges there.
            let far = verts.iter().any(|v| v[0].abs() > CLIP_LIMIT || v[1].abs() > CLIP_LIMIT);
            if shape.kind == Kind::Polygon && verts.len() >= 3 {
                let ring: &[[f64; 2]] = if far {
                    clip::clip_ring(&verts, clip_rect, &mut scratch.clipped, &mut scratch.spare);
                    &scratch.clipped
                } else {
                    &verts
                };
                if ring.len() >= 3 {
                    for (i, v) in ring.iter().enumerate() {
                        let p = point(pixel(ox, v[0]), pixel(oy, v[1]));
                        if i == 0 {
                            stroke.move_to(p);
                            fill.move_to(p);
                        } else {
                            stroke.line_to(p);
                            fill.line_to(p);
                        }
                    }
                    stroke.close();
                    fill.close();
                    any_fill = true;
                }
            } else if verts.len() >= 2 {
                if far {
                    for pair in verts.windows(2) {
                        if let Some((a, c)) = clip::clip_segment(pair[0], pair[1], clip_rect) {
                            stroke.move_to(point(pixel(ox, a[0]), pixel(oy, a[1])));
                            stroke.line_to(point(pixel(ox, c[0]), pixel(oy, c[1])));
                        }
                    }
                } else {
                    for (i, v) in verts.iter().enumerate() {
                        let p = point(pixel(ox, v[0]), pixel(oy, v[1]));
                        if i == 0 {
                            stroke.move_to(p);
                        } else {
                            stroke.line_to(p);
                        }
                    }
                }
            }
            scratch.verts = verts;
        }
        if any_fill {
            if let Ok(path) = fill.build() {
                window.paint_path(path, Rgba { a: 0.28, ..color });
                stats.paths += 1;
            }
        }
        if let Ok(path) = stroke.build() {
            window.paint_path(path, color);
            stats.paths += 1;
        }
    }
    scratch.highlight = list;
}
