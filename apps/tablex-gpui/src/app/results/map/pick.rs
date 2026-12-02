//! Which shape is under the pointer: points and lines within a few pixels, a polygon when the
//! pointer is inside it (or on its edge). Culled by the shapes' boxes, so a pointer move costs a
//! scan of the boxes and the vertices of the few shapes near the pointer.

use super::draw::raw_rect;
use super::Space;
use crate::geo::view::{mercator_latitude, View};
use crate::geo::{GeoSet, Kind};

/// The index of the shape at `(sx, sy)` (pixels in the area), if any within `tolerance` pixels.
/// Points beat lines, lines beat polygons; of several polygons the smallest wins (the one on top).
pub(super) fn pick(set: &GeoSet, space: Space, view: &View, sx: f64, sy: f64, tolerance: f64) -> Option<u32> {
    let buf: &[f64] = match space {
        Space::Raw => set.coords(),
        Space::Mercator => set.mercator(),
    };
    let (x0, y1) = view.to_world(sx - tolerance, sy - tolerance);
    let (x1, y0) = view.to_world(sx + tolerance, sy + tolerance);
    let raw = raw_rect(space, [x0, y0, x1, y1]);
    // Box of a shape in pixels, to rank polygons: raw units are enough (only the order matters).
    let mut best: Option<(u8, f64, u32)> = None;
    for (index, shape) in set.shapes().iter().enumerate() {
        let b = &shape.bbox;
        if b[2] < raw[0] || b[0] > raw[2] || b[3] < raw[1] || b[1] > raw[3] {
            continue;
        }
        let candidate = match shape.kind {
            Kind::Point => {
                let at = &buf[set.part_range(set.parts_of(shape).start)];
                let (px, py) = view.to_screen(at[0], at[1]);
                let d = (px - sx).hypot(py - sy);
                (d <= tolerance + 2.0).then_some((0u8, d))
            }
            Kind::Line => {
                let mut nearest = f64::INFINITY;
                for part in set.parts_of(shape) {
                    nearest = nearest.min(polyline_distance(&buf[set.part_range(part)], view, sx, sy, false));
                }
                (nearest <= tolerance).then_some((1, nearest))
            }
            Kind::Polygon => {
                let mut inside = false;
                let mut edge = f64::INFINITY;
                for part in set.parts_of(shape) {
                    let ring = &buf[set.part_range(part)];
                    edge = edge.min(polyline_distance(ring, view, sx, sy, true));
                    inside ^= ring_contains(ring, view, sx, sy);
                }
                (inside || edge <= tolerance / 2.0).then_some((2, (b[2] - b[0]) * (b[3] - b[1])))
            }
        };
        if let Some((class, metric)) = candidate {
            if best.is_none_or(|(c, m, _)| (class, metric) < (c, m)) {
                best = Some((class, metric, index as u32));
            }
        }
    }
    best.map(|(_, _, index)| index)
}

/// Distance in pixels from `(sx, sy)` to the polyline (a ring when `closed`).
fn polyline_distance(coordinates: &[f64], view: &View, sx: f64, sy: f64, closed: bool) -> f64 {
    let count = coordinates.len() / 2;
    let at = |i: usize| view.to_screen(coordinates[2 * i], coordinates[2 * i + 1]);
    let mut nearest = f64::INFINITY;
    let segments = if closed { count } else { count.saturating_sub(1) };
    for i in 0..segments {
        let (a, b) = (at(i), at((i + 1) % count));
        nearest = nearest.min(segment_distance(a, b, (sx, sy)));
    }
    nearest
}

fn segment_distance(a: (f64, f64), b: (f64, f64), p: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = dx * dx + dy * dy;
    let t = if length == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length).clamp(0.0, 1.0) };
    (p.0 - (a.0 + t * dx)).hypot(p.1 - (a.1 + t * dy))
}

/// Ray casting: whether `(sx, sy)` is inside the ring.
fn ring_contains(coordinates: &[f64], view: &View, sx: f64, sy: f64) -> bool {
    let count = coordinates.len() / 2;
    let at = |i: usize| view.to_screen(coordinates[2 * i], coordinates[2 * i + 1]);
    let mut inside = false;
    let mut j = count.wrapping_sub(1);
    for i in 0..count {
        let (a, b) = (at(i), at(j));
        if (a.1 > sy) != (b.1 > sy) && sx < (b.0 - a.0) * (sy - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// The pointer as the data's own coordinates (what the tooltip prints).
pub(super) fn data_at(space: Space, view: &View, sx: f64, sy: f64) -> (f64, f64) {
    let (x, y) = view.to_world(sx, sy);
    match space {
        Space::Raw => (x, y),
        Space::Mercator => (crate::geo::view::mercator_longitude(x), mercator_latitude(y)),
    }
}
