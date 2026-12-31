//! A tab's result area while a run is live: the rows of the last result stay where they are under a dimmed layer,
//! and once the run has gone on for a moment a spinner, "Running query… 12s" and a Cancel button show over them.
//! After a cancel the area says so ("Query cancelled") over the rows that were there before.
//!
//! The layer is a view of its own ([`RunningOverlay`]) and a child of the app's root, not of the tab's results: a view
//! that is notified draws its ancestors again and, with them, every view cached below them. Its spinner asks for a frame
//! every frame and its time ticks every second; as a child of the root it costs the root's own draw and leaves the
//! cached results (and their grid) replayed. The time follows one timer per running tab
//! ([`AppRoot::ensure_query_ticker`]), never one per row or cell; it stops when the run ends.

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

/// The view that draws the running layer of one tab's result area.
pub(in crate::app) struct RunningOverlay {
    root: gpui::WeakEntity<AppRoot>,
    tab_id: u64,
}

impl Render for RunningOverlay {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        self.root
            .update(cx, |root, root_cx| root.render_running_overlay(tab_id, root_cx))
            .unwrap_or_else(|_| div().into_any_element())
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
        // Rows loading below the ones on screen cover nothing: the pager's button spins.
        if runtime.pagination.is_loading_more() {
            return None;
        }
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
    pub(in crate::app) fn render_run_state(&mut self, tab_id: u64, results: AnyElement) -> AnyElement {
        let status = self.workspace.runtime(tab_id).map(|runtime| runtime.query.status().clone());
        let running = matches!(status, Some(crate::query::QueryStatus::Running { .. }));
        // A cancelled run with no rows before it is told by the empty area itself.
        let cancelled = matches!(status, Some(crate::query::QueryStatus::Cancelled)) && self.grid(tab_id).row_count() > 0;
        if !running {
            // The run ended: its timer goes with it, before it wakes for nothing.
            self.query_tasks.tickers.remove(&tab_id);
            self.view(tab_id).run_area.set(None);
        }
        if !running && !cancelled {
            return results;
        }
        // Where the results area is, for the layer over it (a sibling view: see `surface`).
        let area = self.view(tab_id).run_area.clone();
        let probe = running.then(|| {
            gpui::canvas(
                move |bounds, window, _| {
                    if area.replace(Some(bounds)) != Some(bounds) {
                        window.refresh();
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full()
        });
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
            .children(probe)
            .into_any_element()
    }

    /// The layer of `tab_id`: nothing until the run is due, then the dimmed cover with the spinner, the time and
    /// Cancel, placed over the results area inside the surface.
    fn render_running_overlay(&mut self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let Some(elapsed) = self.live_run_elapsed(tab_id) else {
            return div().into_any_element();
        };
        self.ensure_query_ticker(tab_id, cx);
        let Some(area) = self.view(tab_id).run_area.get() else {
            return div().into_any_element();
        };
        if elapsed.is_some_and(|elapsed| elapsed < OVERLAY_DELAY) {
            return div().into_any_element();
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
            .left(area.origin.x)
            .top(area.origin.y)
            .w(area.size.width)
            .h(area.size.height)
            .flex()
            .items_center()
            .justify_center()
            // A tint, not a wall: the old rows can still be scrolled and read (their editing says why it waits).
            .bg(theme::background().opacity(0.75))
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
                    if this.update(cx, |this, cx| this.notify_running_overlay(tab_id, cx)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = this.update(cx, |this, cx| {
                        this.query_tasks.tickers.remove(&tab_id);
                        this.notify_running_overlay(tab_id, cx);
                    });
                    break;
                }
                Err(_) => break,
            }
        });
        self.query_tasks.tickers.insert(tab_id, task);
    }
}

impl AppRoot {
    /// The tabs whose results show in a pane of the window and whose run is live.
    fn tabs_showing_a_run(&self) -> Vec<u64> {
        let mut tabs: Vec<u64> = Vec::new();
        for pane in self.workspace.panes().panes() {
            let Some(active) = pane.active() else { continue };
            // A Results tab shows the results of its query tab.
            let tab = self.results_source(active).unwrap_or(active);
            let beside = !self.results_movable(tab) || self.results_place(tab).is_beside();
            let live = self.workspace.runtime(tab).is_some_and(|runtime| !runtime.query.can_run());
            if live && beside && !self.results_hidden(tab) && !tabs.contains(&tab) {
                tabs.push(tab);
            }
        }
        tabs
    }

    /// The running layers of the window: children of the app's root, over the results areas they cover.
    pub(in crate::app) fn render_running_overlays(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use gpui::Styled as _;
        let root = cx.entity().downgrade();
        self.tabs_showing_a_run()
            .into_iter()
            .map(|tab_id| {
                let root = root.clone();
                self.view_mut(tab_id)
                    .running_overlay
                    .get_or_insert_with(|| cx.new(|_| RunningOverlay { root, tab_id }))
                    .clone()
                    .cached(gpui::StyleRefinement::default().absolute().top_0().left_0().size_full())
                    .into_any_element()
            })
            .collect()
    }

    /// Draws the running layer of `tab_id` again, and nothing else of the tab.
    fn notify_running_overlay(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(overlay) = self.tab_views.get(&tab_id).and_then(|view| view.running_overlay.as_ref()) else {
            return;
        };
        let id = overlay.entity_id();
        let app: &mut gpui::App = cx;
        app.notify(id);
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
