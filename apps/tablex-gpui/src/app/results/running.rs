//! A tab's result area while a run is live: the rows of the last result stay where they are under a dimmed layer,
//! and once the run has gone on for a moment a spinner, "Running query… 12s" and a Cancel button show over them.
//! After a cancel the area says so ("Query cancelled") over the rows that were there before.
//!
//! The time on the layer follows one timer per running tab ([`AppRoot::ensure_query_ticker`]), never one per row or
//! cell; it stops when the run ends.

use super::super::*;
use std::time::Duration;

/// How long a run goes on before the layer shows: a quick query never flashes it.
pub(in crate::app) const OVERLAY_DELAY: Duration = Duration::from_millis(300);

/// How long to wait before the layer needs drawing again: until it is due, then until the next full second of the run.
pub(in crate::app) fn next_tick(elapsed: Duration) -> Duration {
    if elapsed < OVERLAY_DELAY {
        OVERLAY_DELAY - elapsed
    } else {
        Duration::from_millis(u64::from(1000 - elapsed.subsec_millis()))
    }
}

/// What the layer says: "Running query… 12s", or just the words while the run's clock has not started.
pub(in crate::app) fn running_text(elapsed: Option<Duration>) -> String {
    match elapsed {
        Some(elapsed) => t!("grid.running_query_elapsed", elapsed = crate::transaction::elapsed_label(elapsed)).into_owned(),
        None => t!("grid.running_query").into_owned(),
    }
}

impl AppRoot {
    /// How long the live run of `tab_id` has gone on: `None` when it has none, `Some(None)` while its clock has not
    /// started (it waits for its connection to open).
    fn live_run_elapsed(&self, tab_id: u64) -> Option<Option<Duration>> {
        let runtime = self.workspace.runtime(tab_id)?;
        let crate::query::QueryStatus::Running { run } = runtime.query.status() else {
            return None;
        };
        Some(
            self.query_tasks
                .started_at
                .get(&tab_id)
                .filter(|(started, _)| started == run)
                .map(|(_, at)| at.elapsed()),
        )
    }

    /// The result area of `tab_id` (`results`) with what its run state adds: the layer while a run is live, the
    /// cancelled notice above the rows a cancelled run left.
    pub(in crate::app) fn render_run_state(&mut self, tab_id: u64, results: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        let status = self.workspace.runtime(tab_id).map(|runtime| runtime.query.status().clone());
        let running = matches!(status, Some(crate::query::QueryStatus::Running { .. }));
        // A cancelled run with no rows before it is told by the empty area itself.
        let cancelled = matches!(status, Some(crate::query::QueryStatus::Cancelled)) && self.grid(tab_id).row_count() > 0;
        if !running {
            // The run ended: its timer goes with it, before it wakes for nothing.
            self.query_tasks.tickers.remove(&tab_id);
        }
        if !running && !cancelled {
            return results;
        }
        let overlay = running.then(|| self.render_running_overlay(tab_id, cx));
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .when(cancelled, |this| {
                this.child(
                    div()
                        .debug_selector(|| "query-cancelled-notice".into())
                        .flex_shrink_0()
                        .h(px(24.0))
                        .px(px(10.0))
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .bg(theme::chrome())
                        .border_b_1()
                        .border_color(theme::border())
                        .child(t!("grid.query_cancelled")),
                )
            })
            .child(div().flex().flex_1().min_h_0().min_w_0().child(results))
            .children(overlay.flatten())
            .into_any_element()
    }

    /// The layer of `tab_id`: nothing until the run is due, then the dimmed cover with the spinner, the time and
    /// Cancel. `None` when the tab has no live run.
    fn render_running_overlay(&mut self, tab_id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let elapsed = self.live_run_elapsed(tab_id)?;
        self.ensure_query_ticker(tab_id, cx);
        if elapsed.is_some_and(|elapsed| elapsed < OVERLAY_DELAY) {
            return None;
        }
        let text = running_text(elapsed);
        let cancel = Button::new(("running-cancel", tab_id))
            .debug_selector(|| "running-cancel".into())
            .small()
            .label(t!("common.cancel"))
            .compact()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.cancel_tab_query(tab_id, cx);
                cx.notify();
            }));
        div()
            .debug_selector(|| "running-overlay".into())
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .items_center()
            .justify_center()
            // A tint, not a wall: the old rows can still be scrolled and read (their editing says why it waits).
            .bg(theme::background().opacity(0.65))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(20.0))
                    .py(px(14.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme::border())
                    .bg(theme::surface())
                    .child(gpui_component::spinner::Spinner::new().icon(Icon::empty().path("icons/loader-circle.svg")).with_size(Size::Small).color(theme::accent().into()))
                    .child(
                        div()
                            .debug_selector(|| "running-overlay-text".into())
                            .text_size(px(12.0))
                            .text_color(theme::text())
                            .child(text),
                    )
                    .child(cancel),
            )
            .into_any_element()
            .into()
    }

    /// Starts the timer of `tab_id`'s running layer when it has none: it draws the layer again when it is due and at every
    /// full second, and ends (leaving no task behind) once the run does.
    fn ensure_query_ticker(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.query_tasks.tickers.contains_key(&tab_id) {
            return;
        }
        let task = cx.spawn(async move |this, cx| loop {
            let wait = this.update(cx, |this, _| {
                this.live_run_elapsed(tab_id)
                    .map(|elapsed| elapsed.map_or(OVERLAY_DELAY, next_tick))
            });
            match wait {
                Ok(Some(wait)) => {
                    cx.background_executor().timer(wait).await;
                    if this.update(cx, |this, cx| this.notify_tab(tab_id, cx)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = this.update(cx, |this, cx| {
                        this.query_tasks.tickers.remove(&tab_id);
                        this.notify_tab(tab_id, cx);
                    });
                    break;
                }
                Err(_) => break,
            }
        });
        self.query_tasks.tickers.insert(tab_id, task);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layer_is_due_after_the_delay_then_ticks_at_every_full_second() {
        assert_eq!(next_tick(Duration::ZERO), OVERLAY_DELAY);
        assert_eq!(next_tick(Duration::from_millis(100)), Duration::from_millis(200));
        // Due at 300 ms: the seconds count from the start of the run.
        assert_eq!(next_tick(Duration::from_millis(300)), Duration::from_millis(700));
        assert_eq!(next_tick(Duration::from_millis(1000)), Duration::from_millis(1000));
        assert_eq!(next_tick(Duration::from_millis(12_250)), Duration::from_millis(750));
    }
}
