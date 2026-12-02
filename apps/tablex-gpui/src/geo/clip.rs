//! Clipping of screen-space shapes to the drawing area. A map zoomed far into a large polygon has
//! vertices millions of pixels away; `f32` path coordinates would lose the edges that cross the view,
//! so such parts are cut to the area (plus a margin) first. Plain `f64` maths.

/// `[min x, min y, max x, max y]`.
pub type Rect = [f64; 4];

/// Sutherland-Hodgman: the part of the ring `input` inside `rect`, into `out` (replaced).
/// `scratch` is a second buffer the passes alternate with, so nothing is allocated once both are grown.
pub fn clip_ring(input: &[[f64; 2]], rect: Rect, out: &mut Vec<[f64; 2]>, scratch: &mut Vec<[f64; 2]>) {
    out.clear();
    out.extend_from_slice(input);
    for edge in 0..4 {
        if out.is_empty() {
            return;
        }
        std::mem::swap(out, scratch);
        out.clear();
        let inside = |p: &[f64; 2]| match edge {
            0 => p[0] >= rect[0],
            1 => p[0] <= rect[2],
            2 => p[1] >= rect[1],
            _ => p[1] <= rect[3],
        };
        let cross = |a: &[f64; 2], b: &[f64; 2]| -> [f64; 2] {
            match edge {
                0 | 1 => {
                    let x = if edge == 0 { rect[0] } else { rect[2] };
                    let t = (x - a[0]) / (b[0] - a[0]);
                    [x, a[1] + t * (b[1] - a[1])]
                }
                _ => {
                    let y = if edge == 2 { rect[1] } else { rect[3] };
                    let t = (y - a[1]) / (b[1] - a[1]);
                    [a[0] + t * (b[0] - a[0]), y]
                }
            }
        };
        let n = scratch.len();
        for i in 0..n {
            let (a, b) = (&scratch[(i + n - 1) % n], &scratch[i]);
            match (inside(a), inside(b)) {
                (true, true) => out.push(*b),
                (true, false) => out.push(cross(a, b)),
                (false, true) => {
                    out.push(cross(a, b));
                    out.push(*b);
                }
                (false, false) => {}
            }
        }
    }
}

/// Liang-Barsky: the part of the segment `a`-`b` inside `rect`, if any.
pub fn clip_segment(a: [f64; 2], b: [f64; 2], rect: Rect) -> Option<([f64; 2], [f64; 2])> {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    for (p, q) in [(-dx, a[0] - rect[0]), (dx, rect[2] - a[0]), (-dy, a[1] - rect[1]), (dy, rect[3] - a[1])] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                t0 = t0.max(t);
            } else {
                t1 = t1.min(t);
            }
            if t0 > t1 {
                return None;
            }
        }
    }
    Some(([a[0] + t0 * dx, a[1] + t0 * dy], [a[0] + t1 * dx, a[1] + t1 * dy]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: Rect = [0.0, 0.0, 10.0, 10.0];

    fn area(ring: &[[f64; 2]]) -> f64 {
        let n = ring.len();
        (0..n).map(|i| ring[i][0] * ring[(i + 1) % n][1] - ring[(i + 1) % n][0] * ring[i][1]).sum::<f64>() / 2.0
    }

    #[test]
    fn a_huge_square_around_the_view_becomes_the_view() {
        let ring = [[-1e9, -1e9], [1e9, -1e9], [1e9, 1e9], [-1e9, 1e9]];
        let (mut out, mut scratch) = (Vec::new(), Vec::new());
        clip_ring(&ring, R, &mut out, &mut scratch);
        assert!((area(&out).abs() - 100.0).abs() < 1e-6, "{out:?}");
        assert!(out.iter().all(|p| (0.0..=10.0).contains(&p[0]) && (0.0..=10.0).contains(&p[1])));
    }

    #[test]
    fn a_ring_inside_stays_and_one_outside_goes() {
        let inside = [[1.0, 1.0], [2.0, 1.0], [2.0, 2.0]];
        let (mut out, mut scratch) = (Vec::new(), Vec::new());
        clip_ring(&inside, R, &mut out, &mut scratch);
        assert_eq!(out, inside);
        clip_ring(&[[20.0, 20.0], [30.0, 20.0], [30.0, 30.0]], R, &mut out, &mut scratch);
        assert!(out.is_empty());
    }

    #[test]
    fn a_ring_crossing_one_edge_keeps_the_inside_half() {
        let ring = [[5.0, 5.0], [15.0, 5.0], [15.0, 8.0], [5.0, 8.0]];
        let (mut out, mut scratch) = (Vec::new(), Vec::new());
        clip_ring(&ring, R, &mut out, &mut scratch);
        assert!((area(&out).abs() - 15.0).abs() < 1e-9, "{out:?}");
    }

    #[test]
    fn segments_are_cut_at_the_edges() {
        let (a, b) = clip_segment([-5.0, 5.0], [15.0, 5.0], R).unwrap();
        assert_eq!((a, b), ([0.0, 5.0], [10.0, 5.0]));
        assert!(clip_segment([-5.0, -5.0], [-1.0, 20.0], R).is_none());
        assert_eq!(clip_segment([2.0, 2.0], [3.0, 3.0], R), Some(([2.0, 2.0], [3.0, 3.0])));
        let (a, b) = clip_segment([-1e12, -1e12], [1e12, 1e12], R).unwrap();
        assert!((a[0] - 0.0).abs() < 1e-3 && (b[0] - 10.0).abs() < 1e-3);
        // A vertical segment on the boundary counts as inside.
        assert!(clip_segment([0.0, -5.0], [0.0, 5.0], R).is_some());
    }
}
