//! The pan / zoom transform of a map, the Web Mercator maths and the axis ticks. Plain `f64`
//! numbers: nothing here knows GPUI.

/// Latitude where Web Mercator ends (the square world map).
pub const MAX_LATITUDE: f64 = 85.051_128_779_806_59;
/// Radius of the sphere Web Mercator uses, in metres.
pub const EARTH_RADIUS: f64 = 6_378_137.0;
/// Half the width of the Web Mercator world, in metres.
pub const HALF_WORLD: f64 = std::f64::consts::PI * EARTH_RADIUS;

/// Longitude in degrees to Web Mercator metres.
pub fn mercator_x(longitude: f64) -> f64 {
    longitude.to_radians() * EARTH_RADIUS
}

/// Latitude in degrees (clamped to the square world) to Web Mercator metres.
pub fn mercator_y(latitude: f64) -> f64 {
    let latitude = latitude.clamp(-MAX_LATITUDE, MAX_LATITUDE).to_radians();
    (std::f64::consts::FRAC_PI_4 + latitude / 2.0).tan().ln() * EARTH_RADIUS
}

pub fn mercator_longitude(x: f64) -> f64 {
    (x / EARTH_RADIUS).to_degrees()
}

pub fn mercator_latitude(y: f64) -> f64 {
    (2.0 * (y / EARTH_RADIUS).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees()
}

/// Which part of the world a map shows and how it is scaled: `scale` is pixels per world unit, the
/// centre is a world point, y grows up on the map and down on the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    pub cx: f64,
    pub cy: f64,
    pub scale: f64,
    /// The drawing area, in pixels.
    pub width: f64,
    pub height: f64,
}

impl Default for View {
    fn default() -> Self {
        Self { cx: 0.0, cy: 0.0, scale: 1.0, width: 1.0, height: 1.0 }
    }
}

/// How far the scale may move from the one that fits the data.
pub const ZOOM_OUT_LIMIT: f64 = 1.0 / 64.0;
pub const ZOOM_IN_LIMIT: f64 = 1.0e7;

impl View {
    /// The view that shows `bounds` whole, with `pad` pixels around it. A single point (or a
    /// vertical / horizontal line) gets a span of its own so the scale stays finite.
    pub fn fit(bounds: [f64; 4], width: f64, height: f64, pad: f64) -> Self {
        let (width, height) = (width.max(1.0), height.max(1.0));
        let mut span_x = bounds[2] - bounds[0];
        let mut span_y = bounds[3] - bounds[1];
        let magnitude = bounds.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        let floor = (magnitude * 1.0e-6).max(1.0e-9);
        if span_x < floor && span_y < floor {
            let single = if magnitude > 1_000.0 { 1_000.0 } else { 1.0 };
            span_x = single;
            span_y = single;
        } else {
            // A flat shape still gets room: a tenth of its long side.
            let long = span_x.max(span_y);
            span_x = span_x.max(long * 0.1);
            span_y = span_y.max(long * 0.1);
        }
        let room_x = (width - 2.0 * pad).max(1.0);
        let room_y = (height - 2.0 * pad).max(1.0);
        Self {
            cx: (bounds[0] + bounds[2]) / 2.0,
            cy: (bounds[1] + bounds[3]) / 2.0,
            scale: (room_x / span_x).min(room_y / span_y),
            width,
            height,
        }
    }

    pub fn to_screen(self, x: f64, y: f64) -> (f64, f64) {
        ((x - self.cx) * self.scale + self.width / 2.0, self.height / 2.0 - (y - self.cy) * self.scale)
    }

    pub fn to_world(self, sx: f64, sy: f64) -> (f64, f64) {
        (self.cx + (sx - self.width / 2.0) / self.scale, self.cy - (sy - self.height / 2.0) / self.scale)
    }

    /// Drags the content by `dx`, `dy` pixels.
    pub fn pan(&mut self, dx: f64, dy: f64) {
        self.cx -= dx / self.scale;
        self.cy += dy / self.scale;
    }

    /// Multiplies the scale by `factor` (kept within `limits`), the world point under `(sx, sy)` staying
    /// under it.
    pub fn zoom_at(&mut self, factor: f64, sx: f64, sy: f64, limits: (f64, f64)) {
        let (wx, wy) = self.to_world(sx, sy);
        self.scale = (self.scale * factor).clamp(limits.0, limits.1);
        self.cx = wx - (sx - self.width / 2.0) / self.scale;
        self.cy = wy + (sy - self.height / 2.0) / self.scale;
    }

    /// The world rectangle on screen: `[min x, min y, max x, max y]`.
    pub fn visible(&self) -> [f64; 4] {
        let (x0, y1) = self.to_world(0.0, 0.0);
        let (x1, y0) = self.to_world(self.width, self.height);
        [x0, y0, x1, y1]
    }

    /// The scale limits around a fitted scale.
    pub fn limits(fit_scale: f64) -> (f64, f64) {
        (fit_scale * ZOOM_OUT_LIMIT, fit_scale * ZOOM_IN_LIMIT)
    }
}

/// Ticks of an axis: the step (1, 2 or 5 times a power of ten, about `target` of them across the
/// range) and the first tick at or after `lo`.
pub fn tick_steps(lo: f64, hi: f64, target: f64) -> Option<(f64, f64)> {
    let range = hi - lo;
    if !(range.is_finite() && range > 0.0 && target >= 1.0) {
        return None;
    }
    let raw = range / target;
    let power = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|m| m * power)
        .find(|step| *step >= raw)
        .unwrap_or(10.0 * power);
    Some((step, (lo / step).ceil() * step))
}

/// How many decimals a tick of this `step` needs.
pub fn tick_decimals(step: f64) -> usize {
    if step >= 1.0 {
        0
    } else {
        ((-step.log10()).ceil() as usize).min(12)
    }
}

/// A coordinate as the tooltip and the axes write it.
pub fn format_number(value: f64, decimals: usize) -> String {
    let text = format!("{value:.decimals$}");
    if text == "-0" || text.starts_with("-0.") && text[1..].chars().all(|c| c == '0' || c == '.') {
        text[1..].to_string()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mercator_round_trips_and_clamps() {
        for (lon, lat) in [(0.0, 0.0), (105.8, 21.0), (-122.4, 37.8), (179.9, -60.0)] {
            assert!((mercator_longitude(mercator_x(lon)) - lon).abs() < 1e-9);
            assert!((mercator_latitude(mercator_y(lat)) - lat).abs() < 1e-9);
        }
        assert!((mercator_y(90.0) - mercator_y(MAX_LATITUDE)).abs() < 1e-6, "the poles are cut at the square world");
        assert!((mercator_x(180.0) - HALF_WORLD).abs() < 1e-6);
    }

    #[test]
    fn fit_centres_the_data_and_keeps_a_point_finite() {
        let view = View::fit([0.0, 0.0, 100.0, 50.0], 400.0, 300.0, 20.0);
        assert_eq!((view.cx, view.cy), (50.0, 25.0));
        assert!((view.scale - 3.6).abs() < 1e-9, "{view:?}");
        let (sx, sy) = view.to_screen(50.0, 25.0);
        assert_eq!((sx, sy), (200.0, 150.0));
        let point = View::fit([10.0, 10.0, 10.0, 10.0], 400.0, 300.0, 20.0);
        assert!(point.scale.is_finite() && point.scale > 0.0);
        let flat = View::fit([0.0, 5.0, 100.0, 5.0], 400.0, 300.0, 20.0);
        assert!(flat.scale.is_finite() && flat.scale > 0.0);
    }

    #[test]
    fn pan_and_zoom_move_the_view_and_zoom_keeps_the_point_under_the_pointer() {
        let mut view = View::fit([0.0, 0.0, 100.0, 100.0], 400.0, 400.0, 0.0);
        let before = view;
        view.pan(40.0, 0.0);
        assert!(view.cx < before.cx, "dragging right moves the map right: the centre goes left");
        view.pan(-40.0, 30.0);
        assert!(view.cy > before.cy, "dragging down moves the map down: the centre goes up");
        let mut view = before;
        let anchor = (100.0, 300.0);
        let world = view.to_world(anchor.0, anchor.1);
        view.zoom_at(2.0, anchor.0, anchor.1, View::limits(before.scale));
        assert!((view.scale - 2.0 * before.scale).abs() < 1e-9);
        let (sx, sy) = view.to_screen(world.0, world.1);
        assert!((sx - anchor.0).abs() < 1e-6 && (sy - anchor.1).abs() < 1e-6);
        view.zoom_at(1e30, 0.0, 0.0, View::limits(before.scale));
        assert_eq!(view.scale, before.scale * ZOOM_IN_LIMIT, "the zoom stops at its limit");
    }

    #[test]
    fn ticks_are_round_numbers_across_the_range() {
        let (step, first) = tick_steps(0.0, 100.0, 5.0).unwrap();
        assert_eq!((step, first), (20.0, 0.0));
        let (step, first) = tick_steps(-0.3, 0.7, 5.0).unwrap();
        assert_eq!(step, 0.2);
        assert!((first + 0.2).abs() < 1e-12);
        assert_eq!(tick_decimals(0.2), 1);
        assert_eq!(tick_decimals(0.005), 3);
        assert_eq!(tick_decimals(50.0), 0);
        assert!(tick_steps(1.0, 1.0, 5.0).is_none());
        assert_eq!(format_number(-0.0004, 2), "0.00");
        assert_eq!(format_number(-1.5, 1), "-1.5");
    }
}
