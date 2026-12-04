//! The line chart of one dashboard card: up to three series over time, a gap where a reading failed, a crosshair and a tooltip with the
//! values at the hovered time.
//!
//! **Why not the official `LineChart`:** it draws one series, and a card with sessions by state, or rows inserted, updated and deleted,
//! has three; it also lays its x axis out by index, not by time, so a reading that failed could not be a gap. This is the same
//! construction `results::chart::plots::LinePlot` uses for the result charts (a `Plot` over the official `Line` shape, `ScaleLinear`,
//! `Grid` and the tooltip overlay), minus what a small card has no room for (axis labels: the card's header says the current value and
//! the range).
//!
//! One element painted in one pass: no entity, listener or timer per point. The history is shared with the view (`Rc`), so a frame
//! copies nothing; the geometry of a repaint is one `Vec` of points per stretch of a series, and the tessellated path of a stretch is
//! kept by `PathCaches` until its points change.

use std::rc::Rc;

use gpui::{point, px, quad, size, AnyElement, App, BorderStyle, Bounds, ElementId, Hsla, IntoElement, Pixels, Point, SharedString, Window};
use gpui_component::plot::scale::{Scale, ScaleLinear};
use gpui_component::plot::shape::Line;
use gpui_component::plot::tooltip::{CrossLine, Dot, Tooltip};
use gpui_component::plot::{Curve, Grid, PathCaches, Plot, PlotElement, TooltipState};

use super::series::{format_value, ChartHistory, Unit, WINDOW_SECS};
use crate::chart_data::{runs, LINE_STROKE};

const TOP: f32 = 6.0;
const BOTTOM: f32 = 6.0;
const SIDE: f32 = 4.0;
/// The least time the x axis spans, so the first readings of a new card do not stretch over its whole width.
const MIN_SPAN: f64 = 30.0;
const HOVER_DOT: f32 = 8.0;
const HOVER_HALO: f32 = 20.0;

/// How a hovered time is written: the wall-clock time of the reading.
#[derive(Clone, Copy)]
pub(super) struct WallClock {
    /// A reading's time on the dashboard's clock, and the local time it happened at.
    pub(super) at: f64,
    pub(super) local: chrono::DateTime<chrono::Local>,
}

impl WallClock {
    fn text(&self, time: f64) -> String {
        let moved = chrono::Duration::milliseconds(((time - self.at) * 1000.0) as i64);
        (self.local + moved).format("%H:%M:%S").to_string()
    }
}

pub(super) struct SeriesPlot {
    pub(super) history: Rc<ChartHistory>,
    pub(super) unit: Unit,
    pub(super) colors: Vec<Hsla>,
    /// One per series; what the tooltip names the series by.
    pub(super) labels: Vec<SharedString>,
    /// The top of the value axis (a round number above the highest value; 100 for a percentage).
    pub(super) top: f64,
    pub(super) id: ElementId,
    pub(super) grid: Hsla,
    pub(super) background: Hsla,
    pub(super) wall: WallClock,
}

/// A round number at or above `highest`: 1, 2, 5 times a power of ten.
pub(super) fn axis_top(unit: Unit, highest: f64) -> f64 {
    if unit == Unit::Percent {
        return 100.0;
    }
    if !highest.is_finite() || highest <= 0.0 {
        return 1.0;
    }
    let power = 10f64.powf(highest.log10().floor());
    [1.0, 2.0, 5.0, 10.0].into_iter().map(|step| step * power).find(|top| *top >= highest * 1.05).unwrap_or(10.0 * power)
}

impl SeriesPlot {
    /// The first and last time the x axis spans.
    fn domain(&self) -> (f64, f64) {
        let (Some(first), Some(last)) = (self.history.times.front().copied(), self.history.times.back().copied()) else { return (0.0, 1.0) };
        (first.max(last - WINDOW_SECS).min(last - MIN_SPAN), last)
    }

    fn x_scale(&self, bounds: Bounds<Pixels>) -> ScaleLinear<f64> {
        let (from, to) = self.domain();
        ScaleLinear::new([from, to], [SIDE, (bounds.size.width.as_f32() - SIDE).max(SIDE + 1.0)])
    }

    fn y_scale(&self, bounds: Bounds<Pixels>) -> ScaleLinear<f64> {
        ScaleLinear::new([0.0, self.top], [(bounds.size.height.as_f32() - BOTTOM).max(TOP + 1.0), TOP])
    }

    /// The stretches of each series, in pixels relative to the element: series, then stretch, then point.
    fn pieces(&self, bounds: Bounds<Pixels>) -> Vec<Vec<Vec<[f32; 2]>>> {
        let (x, y) = (self.x_scale(bounds), self.y_scale(bounds));
        let bottom = (bounds.size.height.as_f32() - BOTTOM).max(TOP + 1.0);
        self.history
            .series
            .iter()
            .map(|series| {
                // A stretch is where the series has values one after the other; `runs` wants a slice.
                let values: Vec<Option<f64>> = series.iter().copied().collect();
                runs(&values)
                    .into_iter()
                    .map(|range| {
                        range
                            .map(|at| [x.tick(&self.history.times[at]).unwrap_or(SIDE), y.tick(&values[at].unwrap_or_default().clamp(0.0, self.top)).unwrap_or(bottom)])
                            .collect()
                    })
                    .collect()
            })
            .collect()
    }

    fn color(&self, series: usize) -> Hsla {
        self.colors[series % self.colors.len().max(1)]
    }

    /// The point nearest to `x` (relative to the element).
    fn nearest(&self, bounds: Bounds<Pixels>, cursor_x: f32) -> Option<usize> {
        let times = &self.history.times;
        if times.is_empty() {
            return None;
        }
        let x = self.x_scale(bounds);
        let after = times.partition_point(|time| x.tick(time).unwrap_or(f32::MAX) < cursor_x);
        let at = |index: usize| (x.tick(&times[index]).unwrap_or(f32::MAX) - cursor_x).abs();
        let before = after.checked_sub(1);
        Some(match (before, (after < times.len()).then_some(after)) {
            (Some(b), Some(a)) => if at(b) <= at(a) { b } else { a },
            (Some(only), None) | (None, Some(only)) => only,
            (None, None) => return None,
        })
    }
}

impl IntoElement for SeriesPlot {
    type Element = PlotElement<Self>;

    fn into_element(self) -> Self::Element {
        PlotElement::new(self)
    }
}

impl Plot for SeriesPlot {
    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let bottom = (bounds.size.height.as_f32() - BOTTOM).max(TOP + 1.0);
        Grid::new().y([TOP, (TOP + bottom) / 2.0, bottom]).stroke(self.grid).dash_array(&[px(4.0), px(2.0)]).paint(&bounds, window);
        let pieces = self.pieces(bounds);
        let caches = PathCaches::for_paint("dashboard-lines", window, cx);
        caches.update(cx, |caches, _| {
            let mut slot = 0;
            for (series, stretches) in pieces.iter().enumerate() {
                let color = self.color(series);
                for stretch in stretches {
                    if let [only] = stretch.as_slice() {
                        // A value alone between gaps has no line to be seen by.
                        let at = point(px(only[0]), px(only[1])) + bounds.origin;
                        window.paint_quad(quad(gpui::bounds(at - point(px(1.5), px(1.5)), size(px(3.0), px(3.0))), px(1.5), color, px(0.0), gpui::transparent_black(), BorderStyle::default()));
                    } else {
                        Line::new()
                            .data(stretch.iter().copied())
                            .x(|p| Some(p[0]))
                            .y(|p| Some(p[1]))
                            .stroke(color)
                            .stroke_width(px(LINE_STROKE))
                            .curve(Curve::Linear)
                            .paint_cached(&bounds, caches.slot(slot), window);
                    }
                    slot += 1;
                }
            }
        });
    }

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn tooltip_state(&self, position: Point<Pixels>, bounds: Bounds<Pixels>, _cx: &App) -> Option<TooltipState> {
        let index = self.nearest(bounds, position.x.as_f32())?;
        let at_x = self.x_scale(bounds).tick(&self.history.times[index])?;
        let y = self.y_scale(bounds);
        let dots = self.history.series.iter().filter_map(|series| Some(point(px(at_x), px(y.tick(&series.get(index).copied().flatten()?.clamp(0.0, self.top))?)))).collect();
        Some(TooltipState::new(index, point(px(at_x), position.y), dots))
    }

    fn tooltip(&self, state: &TooltipState, cursor: Point<Pixels>, bounds: Bounds<Pixels>, _window: &mut Window, _cx: &mut App) -> Option<AnyElement> {
        let time = *self.history.times.get(state.index)?;
        let title = self.wall.text(time);
        let rows: Vec<(SharedString, String)> = self
            .history
            .series
            .iter()
            .enumerate()
            .map(|(series, values)| {
                let value = values.get(state.index).copied().flatten().map_or_else(|| "\u{2014}".to_owned(), |value| format_value(self.unit, value));
                (self.labels.get(series).cloned().unwrap_or_default(), value)
            })
            .collect();
        #[cfg(test)]
        TOOLTIP.with(|shown| *shown.borrow_mut() = Some((title.clone(), rows.iter().map(|(label, value)| (label.to_string(), value.clone())).collect())));
        let mut tooltip = Tooltip::new(cursor, bounds.size)
            .gap(px(8.0))
            .cross_line(CrossLine::new(state.cross_line).span(TOP, (bounds.size.height.as_f32() - BOTTOM - TOP).max(1.0)))
            .dots(
                self.history
                    .series
                    .iter()
                    .enumerate()
                    .filter(|(_, series)| series.get(state.index).copied().flatten().is_some())
                    .zip(state.dots.iter())
                    .map(|((series, _), at)| Dot::new(*at).size(HOVER_DOT).halo(HOVER_HALO).stroke(self.background).fill(self.color(series))),
            )
            .title(title);
        for (series, (label, value)) in rows.into_iter().enumerate() {
            tooltip = tooltip.row(self.color(series), label, value);
        }
        Some(tooltip.into_any_element())
    }
}

// Test probe: the title and the rows (name, value) of the tooltip drawn last.
#[cfg(test)]
pub(in crate::app) type TooltipShown = Option<(String, Vec<(String, String)>)>;

#[cfg(test)]
thread_local! {
    pub(in crate::app) static TOOLTIP: std::cell::RefCell<TooltipShown> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_axis_tops_out_at_a_round_number_above_the_highest_value() {
        assert_eq!(axis_top(Unit::Percent, 12.0), 100.0);
        assert_eq!(axis_top(Unit::Count, 0.0), 1.0);
        assert_eq!(axis_top(Unit::Count, 3.0), 5.0);
        assert_eq!(axis_top(Unit::Count, 5.0), 10.0, "a value on the line keeps some room above it");
        assert_eq!(axis_top(Unit::PerSec, 130.0), 200.0);
        assert_eq!(axis_top(Unit::Bytes, 0.3), 0.5);
        assert_eq!(axis_top(Unit::Count, f64::NAN), 1.0);
    }
}
