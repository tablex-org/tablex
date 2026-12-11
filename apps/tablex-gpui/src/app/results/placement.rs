//! Where a query tab shows its results: below or right of its editor, in a tab of their own or in
//! a window of their own. Each tab picks from the Results header; a tab that picked nothing follows
//! the setting (below or right).
//!
//! The result area is always the tab's one cached view (`surface::TabResults`): moving it changes
//! only where that view is embedded, so a run, a sort or a page of the query tab shows wherever its
//! results are. It is shown in one place at a time, and the query tab shows a note where it was.
//! Closing the Results tab or window puts the results back beside the editor; closing the query tab
//! closes them.
//!
//! The Results header and a key (Toggle Results, Cmd/Ctrl+6) also hide the results beside the
//! editor, which then has the whole panel. The hiding lasts until the tab runs again (it holds the
//! run it was made for), is kept for the session only, and never applies to results in a tab or a
//! window: there the key brings the Results tab or window to the front, and from the Results tab
//! it goes back to the query tab.
//!
//! The aggregate tab (pipeline editor + output) uses the same places: its editor is the query
//! tab's editor area, and its output (`render_aggregate_output`) is the result view.
//!
//! The cell detail panel has the same fifth place (`CellDetailPlacement::Window`): the same window
//! type shows it (`ResultsWindow` with `WindowContent::CellDetail`), opened and kept in step by the
//! same helpers. It keeps following the selection of its tab, closing the window puts the panel back
//! where it was, and closing the tab closes the window.
//!
//! The cell detail panel has a Tab place too (`CellDetailPlacement::Tab`): a `TabKind::CellDetail`
//! tab next to the tab it follows, drawing the same cached `CellDetailSurface` as the window does,
//! so it follows the selection and builds nothing while nothing changed. Closing that tab closes the
//! panel (the place stays Tab), leaving Tab from its menu closes the tab and docks the panel, and
//! closing the result tab closes its Value tab. `AppRoot::set_cell_detail_placement` is the one
//! function that moves the panel to a place.
//!
//! The Error Log has the same fifth place (`ErrorLogPlace::Window`, one window for the app, not one
//! per tab): `ResultsWindow` with `WindowContent::ErrorLog`, opened and kept in step by
//! `AppRoot::sync_error_log_place`. Closing the window puts the Error Log back where it was.
//!
//! The Query History tab's detail pane has the places too (`HistoryDetailPlace`): Popup is the same
//! `floating_popup`, Window is `WindowContent::History`, a window whose view (`HistorySurface`) draws
//! the pane of the one `HistoryView`; closing it puts the pane back where it was.
//!
//! Known limit: gpui runs `AppRoot`'s `subscribe_in` callbacks (the editors, the find bar, the cell
//! editors) in the window that drew `AppRoot` last, and the results window's draw updates `AppRoot`.
//! The results window therefore has the app's window draw again right after it draws (only its root
//! view is notified: the cached views are not rendered again), which gives `AppRoot` back to it; in
//! between (one frame) such a callback may still get the results window.
//! The inputs a tab made for one window are dropped when its results move into or out of a window
//! (`forget_window_inputs`), so they are made again in the window that shows them; the layout,
//! selection, record view and chart settings stay.

use super::super::*;
use crate::app::aggregate::stage_output::StagePlace;

/// Where one query tab shows its results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ResultsPlace {
    Below,
    Right,
    /// A Results tab of its own.
    Tab,
    /// A window of its own.
    Window,
}

impl ResultsPlace {
    pub(in crate::app) const ALL: [Self; 4] = [Self::Below, Self::Right, Self::Tab, Self::Window];

    /// Beside the editor, in the query tab itself.
    pub(in crate::app) fn is_beside(self) -> bool {
        matches!(self, Self::Below | Self::Right)
    }

    pub(in crate::app) fn slug(self) -> &'static str {
        match self {
            Self::Below => "below",
            Self::Right => "right",
            Self::Tab => "tab",
            Self::Window => "window",
        }
    }

    pub(in crate::app) fn label(self) -> String {
        match self {
            Self::Below => t!("grid.results_below").into_owned(),
            Self::Right => t!("grid.results_right").into_owned(),
            Self::Tab => t!("grid.results_in_tab").into_owned(),
            Self::Window => t!("grid.results_in_window").into_owned(),
        }
    }

    pub(in crate::app) fn icon(self) -> &'static str {
        match self {
            Self::Below => "icons/panel-bottom.svg",
            Self::Right => "icons/panel-right.svg",
            Self::Tab => "icons/rows-3.svg",
            Self::Window => "icons/maximize-2.svg",
        }
    }
}

/// The places tabs picked, and where moved results are shown.
#[derive(Default)]
pub(in crate::app) struct ResultsPlacement {
    /// The place each tab picked; a tab not listed follows the setting.
    places: HashMap<u64, ResultsPlace>,
    /// A Results tab -> the query tab whose results it shows.
    hosts: HashMap<u64, u64>,
    /// A query tab -> the window that shows its results (set once the window is open).
    windows: HashMap<u64, gpui::AnyWindowHandle>,
    /// A query tab -> the run (`QueryState::generation`) whose results beside the editor it hid.
    hidden: HashMap<u64, u64>,
    /// A tab -> the window that shows its cell detail panel (set once the window is open).
    detail_windows: HashMap<u64, DetailWindow>,
    /// A Value tab -> the tab whose cell detail panel it shows.
    detail_tabs: HashMap<u64, DetailTab>,
    /// The window that shows the Error Log (set once the window is open).
    error_log_window: Option<ErrorLogWindow>,
    /// The Error Log's window is being opened (a window opens after the update that asks for it).
    error_log_opening: bool,
    /// The window that shows the Query History's detail pane (set once the window is open).
    history_window: Option<HistoryWindow>,
    /// An Aggregate tab -> the window that shows the output of its selected stage (set once the window is open).
    stage_windows: HashMap<u64, StageWindow>,
    /// The History pane's window is being opened.
    history_opening: bool,
}

/// The window of the Query History's pane and the view that draws the pane in it.
struct HistoryWindow {
    handle: gpui::AnyWindowHandle,
    surface: gpui::Entity<HistorySurface>,
}

/// The window of the stage outputs of an Aggregate tab and the cached view that renders the output in it.
struct StageWindow {
    handle: gpui::AnyWindowHandle,
    surface: gpui::Entity<StageOutputSurface>,
}

/// The window of the Error Log and the cached view that renders the pane in it.
struct ErrorLogWindow {
    handle: gpui::AnyWindowHandle,
    surface: gpui::Entity<ErrorLogSurface>,
}

impl ErrorLogWindow {
    /// The window is on its way out (it closes after the update that retires it): its view stops
    /// rendering the pane, which the app's window shows now, or two windows would draw the same
    /// input and notify each other until the window is gone.
    fn retire(&self, cx: &mut gpui::App) {
        self.surface.update(cx, |surface, cx| {
            surface.retired = true;
            cx.notify();
        });
    }
}

/// The window of a cell detail panel and the cached view that renders the panel in it.
struct DetailWindow {
    handle: gpui::AnyWindowHandle,
    surface: gpui::Entity<CellDetailSurface>,
}

/// A Value tab: the tab whose panel it shows and the cached view that renders the panel in it.
struct DetailTab {
    source: u64,
    surface: gpui::Entity<CellDetailSurface>,
}

/// What a window of its own shows for a tab.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowContent {
    Results,
    CellDetail,
    /// The app's Error Log (not a tab's: `tab_id` is 0, which no tab has).
    ErrorLog,
    /// The Query History's detail pane (not a tab's: `tab_id` is 0).
    History,
    /// The output of the selected stage of an Aggregate tab.
    StageOutput,
}

impl AppRoot {
    /// A tab whose results can move: a query tab with an editor above its results (SQL, MongoDB
    /// script, Redis console, aggregate pipeline). Table data and find tabs are results already.
    pub(in crate::app) fn results_movable(&self, tab_id: u64) -> bool {
        self.workspace.tab(tab_id).is_some_and(|tab| {
            tab.kind == TabKind::Query
                && !tab.query_mode.is_mongo_find()
                && !tab.query_mode.is_table_data()
                && !tab.query_mode.is_redis_key()
        })
    }

    /// Where `tab_id` shows its results now.
    pub(in crate::app) fn results_place(&self, tab_id: u64) -> ResultsPlace {
        self.results_placement.places.get(&tab_id).copied().unwrap_or(
            match self.settings.editor.results_position {
                crate::settings::ResultsPosition::Below => ResultsPlace::Below,
                crate::settings::ResultsPosition::Right => ResultsPlace::Right,
            },
        )
    }

    /// `tab_id` hid its results beside the editor, and has not run since.
    pub(in crate::app) fn results_hidden(&self, tab_id: u64) -> bool {
        self.results_placement.hidden.get(&tab_id).is_some_and(|run| {
            self.results_movable(tab_id)
                && self.results_place(tab_id).is_beside()
                && self.workspace.runtime(tab_id).map_or(0, |runtime| runtime.query.generation()) == *run
        })
    }

    /// Hides the results beside the editor, or shows them again; results in a Results tab or window
    /// come to the front instead (from the Results tab: the query tab does).
    pub(in crate::app) fn toggle_results(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if !self.results_movable(tab_id) {
            return;
        }
        if !self.results_place(tab_id).is_beside() {
            let host = self.results_host(tab_id);
            if host.is_some() && host == self.workspace.active_tab().map(|tab| tab.id) {
                self.activate_tab_ui(tab_id, cx);
            } else {
                self.show_moved_results(tab_id, cx);
            }
            return;
        }
        if self.results_hidden(tab_id) {
            self.results_placement.hidden.remove(&tab_id);
        } else {
            let run = self.workspace.runtime(tab_id).map_or(0, |runtime| runtime.query.generation());
            self.results_placement.hidden.insert(tab_id, run);
        }
        cx.notify();
    }

    /// The Toggle Results key and palette command: acts on the results of the active tab.
    pub(in crate::app) fn toggle_active_results(&mut self, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.active_results_tab() {
            self.toggle_results(tab_id, cx);
        }
    }

    /// The query tab a Results tab shows.
    pub(in crate::app) fn results_source(&self, host: u64) -> Option<u64> {
        self.results_placement.hosts.get(&host).copied()
    }

    /// What a bulk close (Close Others, ...) from the tab `anchor` closes: a Results tab does not
    /// close its own query tab (that would close the anchor).
    pub(in crate::app) fn tab_close_targets(
        &self,
        anchor: u64,
        scope: crate::workspace::TabCloseScope,
    ) -> Vec<u64> {
        let source = self.results_source(anchor).or_else(|| self.cell_detail_source(anchor));
        let mut ids = self.workspace.close_targets(anchor, scope);
        ids.retain(|id| Some(*id) != source);
        ids
    }

    /// The Results tab that shows `tab_id`'s results.
    pub(in crate::app) fn results_host(&self, tab_id: u64) -> Option<u64> {
        self.results_placement
            .hosts
            .iter()
            .find(|(_, source)| **source == tab_id)
            .map(|(host, _)| *host)
    }

    /// The query tab whose results the active tab shows: the active tab itself, or the query tab
    /// of an active Results tab.
    pub(in crate::app) fn active_results_tab(&self) -> Option<u64> {
        let active = self.workspace.active_tab()?.id;
        Some(self.results_source(active).unwrap_or(active))
    }

    /// `tab_id`'s results are what `window` shows to the user now: in their own window, or in the
    /// active tab of the app's window (the query tab or its Results tab).
    pub(in crate::app) fn results_in_view(&self, tab_id: u64, window: &Window) -> bool {
        match self.results_window(tab_id) {
            Some(handle) => handle == window.window_handle(),
            None => self.active_results_tab() == Some(tab_id),
        }
    }

    /// The window that shows `tab_id`'s results.
    pub(in crate::app) fn results_window(&self, tab_id: u64) -> Option<gpui::AnyWindowHandle> {
        self.results_placement.windows.get(&tab_id).copied()
    }

    /// Moves `tab_id`'s results to `place`. Picking the place they are in shows them there.
    pub(in crate::app) fn set_results_place(
        &mut self,
        tab_id: u64,
        place: ResultsPlace,
        cx: &mut Context<Self>,
    ) {
        if !self.results_movable(tab_id) {
            return;
        }
        self.results_placement.hidden.remove(&tab_id);
        if self.results_place(tab_id) == place {
            self.show_moved_results(tab_id, cx);
            cx.notify();
            return;
        }
        let window_change = place == ResultsPlace::Window || self.results_window(tab_id).is_some();
        self.leave_results_place(tab_id, cx);
        if window_change {
            self.forget_window_inputs(tab_id);
        }
        self.results_placement.places.insert(tab_id, place);
        match place {
            ResultsPlace::Tab => {
                let title = self
                    .workspace
                    .tab(tab_id)
                    .map(|tab| format!("{} · {}", t!("grid.results"), tab.title))
                    .unwrap_or_else(|| t!("grid.results").into_owned());
                let host = self.workspace.open_results_tab(tab_id, &title);
                self.results_placement.hosts.insert(host, tab_id);
                self.activate_tab_ui(host, cx);
            }
            ResultsPlace::Window => self.open_results_window(tab_id, cx),
            ResultsPlace::Below | ResultsPlace::Right => {}
        }
        cx.notify();
    }

    /// Puts `tab_id`'s results back beside its editor (where the setting puts them).
    pub(in crate::app) fn bring_results_back(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.results_window(tab_id).is_some() {
            self.forget_window_inputs(tab_id);
        }
        self.leave_results_place(tab_id, cx);
        self.results_placement.places.remove(&tab_id);
        self.results_placement.hidden.remove(&tab_id);
        cx.notify();
    }

    /// Brings the Results tab or window of `tab_id` to the front.
    pub(in crate::app) fn show_moved_results(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(host) = self.results_host(tab_id) {
            self.activate_tab_ui(host, cx);
        } else if let Some(handle) = self.results_window(tab_id) {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        }
    }

    /// Closes the Results tab or window of `tab_id`, if it has one. The window closes after this
    /// update: this may run from a menu or a key inside that window, which is being updated then.
    fn leave_results_place(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(host) = self.results_host(tab_id) {
            self.results_placement.hosts.remove(&host);
            self.close_tab_unremembered(host, cx);
        }
        if let Some(handle) = self.results_placement.windows.remove(&tab_id) {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
        }
    }

    /// Drops what the tab's result view made for the window that showed it (find bar, cell and
    /// document editors, plan and JSON viewers, chart controls, focus handles, the cached view): the
    /// next render makes them in the window that shows the results now. The rest of the view (column
    /// widths, selection, record view, chart spec) stays. Kept whole while a Mongo document edit
    /// holds unsaved text.
    fn forget_window_inputs(&mut self, tab_id: u64) {
        if self.view(tab_id).mongo.document_edit.is_some() {
            return;
        }
        if let Some(view) = self.tab_views.get_mut(&tab_id) {
            view.forget_window_bound();
        }
        self.columns_filter_inputs.remove(&tab_id);
    }

    /// A tab closes: a Results tab gives its results back to the query tab; a query tab takes its
    /// Results tab or window with it.
    pub(in crate::app) fn results_tab_closing(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(source) = self.results_placement.hosts.remove(&tab_id) {
            self.results_placement.places.remove(&source);
            cx.notify();
            return;
        }
        self.leave_results_place(tab_id, cx);
        self.results_placement.places.remove(&tab_id);
        self.results_placement.hidden.remove(&tab_id);
        // The panel's window goes with the tab too.
        self.close_cell_detail_window(tab_id, cx);
        self.cell_detail_tab_closing(tab_id, cx);
        self.close_stage_output_window(tab_id, cx);
    }

    /// The user closed the results window of `tab_id`: they go back beside the editor.
    fn results_window_closed(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.results_placement.windows.remove(&tab_id).is_some() {
            self.forget_window_inputs(tab_id);
            self.results_placement.places.remove(&tab_id);
            cx.notify();
        }
    }

    /// Opens the window that shows `tab_id`'s results. Opened after this update: a window draws
    /// as it opens, and its results render through this `AppRoot`.
    fn open_results_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.open_tab_window(tab_id, WindowContent::Results, cx);
    }

    /// Opens the window that shows `tab_id`'s cell detail panel (same way as the results window).
    pub(in crate::app) fn open_cell_detail_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.open_tab_window(tab_id, WindowContent::CellDetail, cx);
    }

    fn open_tab_window(&mut self, tab_id: u64, content: WindowContent, cx: &mut Context<Self>) {
        let weak_root = cx.entity().downgrade();
        let (view, title, size, min_size): (gpui::AnyView, gpui::SharedString, _, _) = match content {
            WindowContent::Results => (
                self.tab_results_view(tab_id, cx).into(),
                self.workspace
                    .tab(tab_id)
                    .map(|tab| format!("{} · {}", t!("grid.results"), tab.title))
                    .unwrap_or_else(|| t!("grid.results").into_owned())
                    .into(),
                (960.0, 620.0),
                (480.0, 320.0),
            ),
            WindowContent::CellDetail => (
                cx.new(|_| CellDetailSurface::new(weak_root, tab_id, true)).into(),
                self.cell_detail_window_title(tab_id).into(),
                crate::cell_detail::POPUP_DEFAULT_SIZE,
                crate::cell_detail::POPUP_MIN_SIZE,
            ),
            WindowContent::ErrorLog => (
                cx.new(|_| ErrorLogSurface::new(weak_root)).into(),
                t!("menu.error_log").into_owned().into(),
                (860.0, 480.0),
                (480.0, 240.0),
            ),
            WindowContent::StageOutput => (
                cx.new(|_| StageOutputSurface { root: weak_root, tab_id }).into(),
                self.stage_output_window_title(tab_id).into(),
                (760.0, 520.0),
                (420.0, 280.0),
            ),
            WindowContent::History => {
                let Some(history) = self.history.view.clone() else {
                    self.results_placement.history_opening = false;
                    return;
                };
                (
                    cx.new(|cx| HistorySurface::new(history, cx)).into(),
                    t!("history.title").into_owned().into(),
                    (520.0, 600.0),
                    (360.0, 320.0),
                )
            }
        };
        let root = cx.entity();
        cx.defer(move |cx| {
            let window_title = title.clone();
            let options = tab_window_options(title, size, min_size, cx);
            let content_root = root.clone();
            let shown = view.clone();
            let opened = cx.open_window(options, move |window, cx| {
                let content = cx.new(|cx| ResultsWindow::new(content_root, tab_id, shown, content, window_title, window, cx));
                cx.new(|cx| gpui_component::Root::new(content, window, cx))
            });
            // The window opens on the next turn of the event loop: settle it when the task is done.
            cx.spawn(async move |cx| {
              let opened = opened.await;
              cx.update(|cx| root.update(cx, |this, cx| {
                // Still wanted: the place may have changed while the window opened.
                let wanted = match content {
                    WindowContent::Results => this.results_place(tab_id) == ResultsPlace::Window,
                    WindowContent::CellDetail => this.cell_detail_in_window(tab_id),
                    WindowContent::ErrorLog => this.error_log_wants_window(),
                    WindowContent::History => this.history_wants_window(cx),
                    WindowContent::StageOutput => this.stage_place(tab_id) == StagePlace::Window,
                };
                if content == WindowContent::ErrorLog {
                    this.results_placement.error_log_opening = false;
                }
                if content == WindowContent::History {
                    this.results_placement.history_opening = false;
                }
                match opened {
                    Ok(handle) if wanted => {
                        match content {
                            WindowContent::Results => {
                                this.results_placement.windows.insert(tab_id, handle.into());
                            }
                            WindowContent::CellDetail => {
                                if let Ok(surface) = view.downcast::<CellDetailSurface>() {
                                    this.results_placement
                                        .detail_windows
                                        .insert(tab_id, DetailWindow { handle: handle.into(), surface });
                                }
                            }
                            WindowContent::ErrorLog => {
                                if let Ok(surface) = view.downcast::<ErrorLogSurface>() {
                                    this.results_placement.error_log_window =
                                        Some(ErrorLogWindow { handle: handle.into(), surface });
                                }
                            }
                            WindowContent::History => {
                                if let Ok(surface) = view.downcast::<HistorySurface>() {
                                    this.results_placement.history_window =
                                        Some(HistoryWindow { handle: handle.into(), surface });
                                }
                            }
                            WindowContent::StageOutput => {
                                if let Ok(surface) = view.downcast::<StageOutputSurface>() {
                                    this.results_placement
                                        .stage_windows
                                        .insert(tab_id, StageWindow { handle: handle.into(), surface });
                                }
                            }
                        }
                        cx.notify();
                    }
                    Ok(handle) => {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    }
                    Err(error) => {
                        match content {
                            WindowContent::Results if wanted => {
                                this.results_placement.places.remove(&tab_id);
                            }
                            WindowContent::CellDetail if wanted => {
                                if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                                    runtime.cell_detail.leave_window();
                                }
                            }
                            WindowContent::ErrorLog if wanted => this.leave_error_log_window(cx),
                            WindowContent::History if wanted => this.leave_history_window(cx),
                            WindowContent::StageOutput if wanted => this.stage_output_window_closed(tab_id, cx),
                            _ => {}
                        }
                        let message = match content {
                            WindowContent::Results => {
                                t!("grid.could_not_open_results_window", error = error.to_string())
                            }
                            WindowContent::CellDetail => {
                                t!("grid.could_not_open_detail_window", error = error.to_string())
                            }
                            WindowContent::ErrorLog => {
                                t!("error_log.could_not_open_window", error = error.to_string())
                            }
                            WindowContent::History => {
                                t!("history.could_not_open_window", error = error.to_string())
                            }
                            WindowContent::StageOutput => {
                                t!("grid.could_not_open_results_window", error = error.to_string())
                            }
                        };
                        this.report_error(crate::error_log::Area::App, None, message);
                        cx.notify();
                    }
                }
              }));
            })
            .detach();
        });
    }

    /// The Error Log is open and set to be in a window of its own.
    fn error_log_wants_window(&self) -> bool {
        self.error_log.open && self.error_log_place() == crate::settings::ErrorLogPlace::Window
    }

    /// The window that shows the Error Log.
    pub(in crate::app) fn error_log_window(&self) -> Option<gpui::AnyWindowHandle> {
        self.results_placement.error_log_window.as_ref().map(|window| window.handle)
    }

    /// Opens the Error Log's window unless it is open or opening (same way as the other windows).
    pub(in crate::app) fn open_error_log_window(&mut self, cx: &mut Context<Self>) {
        if self.results_placement.error_log_window.is_some() {
            // Picking Window again brings that one to the front.
            if let Some(handle) = self.error_log_window() {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            }
            return;
        }
        if self.results_placement.error_log_opening {
            return;
        }
        self.results_placement.error_log_opening = true;
        // The search field is made again in the window that shows the pane.
        self.forget_error_log_inputs();
        self.open_tab_window(0, WindowContent::ErrorLog, cx);
    }

    /// Closes the Error Log's window, if it has one (after this update: it may be running from a
    /// key or menu inside it).
    pub(in crate::app) fn close_error_log_window(&mut self, cx: &mut Context<Self>) {
        if let Some(window) = self.results_placement.error_log_window.take() {
            let handle = window.handle;
            window.retire(cx);
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
            self.forget_error_log_inputs();
        }
    }

    /// The user closed the Error Log's window: the Error Log goes back where it was.
    fn error_log_window_closed(&mut self, cx: &mut Context<Self>) {
        if let Some(window) = self.results_placement.error_log_window.take() {
            window.retire(cx);
            self.forget_error_log_inputs();
            self.leave_error_log_window(cx);
        }
    }

    /// The window of the Error Log shows the log as it is now (runs when `AppRoot` or the chrome
    /// is notified). Free without a window.
    pub(in crate::app) fn notify_error_log_window(&self, cx: &mut Context<Self>) {
        if let Some(window) = &self.results_placement.error_log_window {
            let id = window.surface.entity_id();
            let app: &mut gpui::App = cx;
            app.notify(id);
        }
    }

    /// The History tab is open and its pane is set to be in a window of its own and shown.
    fn history_wants_window(&self, cx: &gpui::App) -> bool {
        self.history.view.as_ref().is_some_and(|view| view.read(cx).wants_window())
    }

    /// The window that shows the History pane.
    pub(in crate::app) fn history_window(&self) -> Option<gpui::AnyWindowHandle> {
        self.results_placement.history_window.as_ref().map(|window| window.handle)
    }

    /// Makes the History pane's window match the view: open while the pane is a shown window one,
    /// closed otherwise (after this update: it may be running from inside the window).
    pub(in crate::app) fn sync_history_window(&mut self, cx: &mut Context<Self>) {
        if self.history_wants_window(cx) {
            if let Some(handle) = self.history_window() {
                // Picking Window again brings that one to the front.
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            } else if !self.results_placement.history_opening {
                self.results_placement.history_opening = true;
                self.open_tab_window(0, WindowContent::History, cx);
            }
        } else {
            self.close_history_window(cx);
        }
    }

    pub(in crate::app) fn close_history_window(&mut self, cx: &mut Context<Self>) {
        if let Some(window) = self.results_placement.history_window.take() {
            let handle = window.handle;
            window.surface.update(cx, |surface, cx| {
                surface.retired = true;
                cx.notify();
            });
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
            self.history_forget_window_preview(cx);
        }
    }

    /// The user closed the History pane's window: the pane goes back where it was.
    fn history_window_closed(&mut self, cx: &mut Context<Self>) {
        if let Some(window) = self.results_placement.history_window.take() {
            window.surface.update(cx, |surface, cx| {
                surface.retired = true;
                cx.notify();
            });
            self.history_forget_window_preview(cx);
            self.leave_history_window(cx);
        }
    }

    /// `tab_id`'s cell detail panel is set to be in a window of its own (open or opening).
    pub(in crate::app) fn cell_detail_in_window(&self, tab_id: u64) -> bool {
        self.workspace
            .runtime(tab_id)
            .is_some_and(|runtime| runtime.cell_detail.open && runtime.cell_detail.placement == CellDetailPlacement::Window)
    }

    /// The window that shows `tab_id`'s cell detail panel.
    pub(in crate::app) fn cell_detail_window(&self, tab_id: u64) -> Option<gpui::AnyWindowHandle> {
        self.results_placement.detail_windows.get(&tab_id).map(|window| window.handle)
    }

    /// "Row 22 · tab": what the panel of the tab shows, and which tab.
    fn cell_detail_window_title(&self, tab_id: u64) -> String {
        let tab = self.workspace.tab(tab_id).map(|tab| tab.title.as_str()).unwrap_or_default();
        let state = self.tab_cell_detail(tab_id);
        let what = match state {
            Some(state) if state.tab == CellDetailTab::Column => t!("grid.column_details"),
            Some(state) if state.detail.is_some() => {
                std::borrow::Cow::Owned(format!("{} {}", t!("grid.row"), state.detail.as_ref().map_or(0, |detail| detail.row_number)))
            }
            _ => t!("grid.cell_details"),
        };
        format!("{what} · {tab}")
    }

    /// The title the window of the panel's tab shows now (tests only).
    #[cfg(test)]
    pub(in crate::app) fn cell_detail_window_title_shown(&self, tab_id: u64, cx: &gpui::App) -> Option<String> {
        let window = self.results_placement.detail_windows.get(&tab_id)?;
        Some(window.surface.read(cx).title.clone())
    }

    /// Brings the panel's window to the front (picking Window again).
    pub(in crate::app) fn show_cell_detail_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(handle) = self.cell_detail_window(tab_id) {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        }
    }

    /// Keeps the panel's window in step with the state of its tab (runs on each notification of the
    /// tab): the window follows the selection, and closes, with the panel back where it was, once
    /// the panel is no longer a window one (closed, or put somewhere else). Free without a window.
    pub(in crate::app) fn sync_cell_detail_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.sync_cell_detail_tab(tab_id, cx);
        let Some(window) = self.results_placement.detail_windows.get(&tab_id) else {
            return;
        };
        if self.cell_detail_in_window(tab_id) {
            let id = window.surface.entity_id();
            let app: &mut gpui::App = cx;
            app.notify(id);
            return;
        }
        self.close_cell_detail_window(tab_id, cx);
    }

    /// Closes the panel's window (after this update: it may be running from a key or menu inside
    /// it) and puts the panel back where it was before the window.
    pub(in crate::app) fn close_cell_detail_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.cell_detail.leave_window();
        }
        if let Some(window) = self.results_placement.detail_windows.remove(&tab_id) {
            let handle = window.handle;
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
            self.forget_cell_detail_inputs(tab_id);
            self.notify_tab(tab_id, cx);
        }
    }

    /// The user closed the panel's window: the panel goes back where it was.
    fn cell_detail_window_closed(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.results_placement.detail_windows.remove(&tab_id).is_some() {
            if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                runtime.cell_detail.leave_window();
            }
            self.forget_cell_detail_inputs(tab_id);
            self.notify_tab(tab_id, cx);
        }
    }

    /// Drops the viewers the panel made for the window that showed it: the next render makes them in
    /// the window that shows the panel now. A cell edit in progress is the user's text and stays.
    pub(in crate::app) fn forget_cell_detail_inputs(&mut self, tab_id: u64) {
        if let Some(view) = self.tab_views.get_mut(&tab_id) {
            view.forget_detail_viewers();
        }
    }

    /// The panel of every tab with a window follows the app (`AppRoot` itself was notified).
    pub(in crate::app) fn sync_cell_detail_windows(&mut self, cx: &mut Context<Self>) {
        let placement = &self.results_placement;
        if placement.detail_windows.is_empty() && placement.detail_tabs.is_empty() {
            return;
        }
        let tabs: Vec<u64> = placement
            .detail_windows
            .keys()
            .copied()
            .chain(placement.detail_tabs.values().map(|tab| tab.source))
            .collect();
        for tab_id in tabs {
            self.sync_cell_detail_window(tab_id, cx);
        }
    }
}

impl AppRoot {
    /// "Stage output · tab": the title of the window of the stage outputs.
    fn stage_output_window_title(&self, tab_id: u64) -> String {
        let tab = self.workspace.tab(tab_id).map(|tab| tab.title.as_str()).unwrap_or_default();
        t!("aggregate.stage_output_window_title", tab = tab).into_owned()
    }

    /// The window that shows the stage outputs of `tab_id`.
    pub(in crate::app) fn stage_output_window(&self, tab_id: u64) -> Option<gpui::AnyWindowHandle> {
        self.results_placement.stage_windows.get(&tab_id).map(|window| window.handle)
    }

    /// Opens the window of the stage outputs of `tab_id` (after this update, like the other windows).
    pub(in crate::app) fn open_stage_output_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.open_tab_window(tab_id, WindowContent::StageOutput, cx);
    }

    /// Brings the window of the stage outputs to the front (picking Window again).
    pub(in crate::app) fn show_stage_output_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(handle) = self.stage_output_window(tab_id) {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        }
    }

    /// Takes the window of the stage outputs away (after this update: it may run from a menu inside it).
    pub(in crate::app) fn drop_stage_output_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(window) = self.results_placement.stage_windows.remove(&tab_id) {
            let handle = window.handle;
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
        }
    }

    /// Closes the window of the stage outputs of `tab_id` and puts the outputs back where they were before it.
    pub(in crate::app) fn close_stage_output_window(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let in_window = self.stage_place(tab_id) == StagePlace::Window;
        if !in_window && !self.results_placement.stage_windows.contains_key(&tab_id) {
            return;
        }
        if in_window {
            let ui = self.aggregate_ui.tab_mut(tab_id);
            ui.stage_place = ui.stage_return;
        }
        self.forget_stage_window_inputs(tab_id);
        self.drop_stage_output_window(tab_id, cx);
        cx.notify();
    }

    /// The user closed the window of the stage outputs: they go back where they were.
    fn stage_output_window_closed(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        self.results_placement.stage_windows.remove(&tab_id);
        if self.stage_place(tab_id) == StagePlace::Window {
            let ui = self.aggregate_ui.tab_mut(tab_id);
            ui.stage_place = ui.stage_return;
        }
        self.forget_stage_window_inputs(tab_id);
        cx.notify();
    }

    /// The window of every Aggregate tab that has one follows the app (`AppRoot` itself was notified): the output
    /// of the selected stage, its title, and the window closes once the outputs are no longer in a window.
    pub(in crate::app) fn sync_stage_output_windows(&mut self, cx: &mut Context<Self>) {
        if self.results_placement.stage_windows.is_empty() {
            return;
        }
        let tabs: Vec<u64> = self.results_placement.stage_windows.keys().copied().collect();
        for tab_id in tabs {
            if self.stage_place(tab_id) != StagePlace::Window || self.aggregate_draft(tab_id).is_none() {
                self.close_stage_output_window(tab_id, cx);
                continue;
            }
            let title = self.stage_output_window_title(tab_id);
            if let Some(window) = self.results_placement.stage_windows.get(&tab_id) {
                let id = window.surface.entity_id();
                let _ = window.handle.update(cx, |_, window, _| window.set_window_title(&title));
                let app: &mut gpui::App = cx;
                app.notify(id);
            }
        }
    }

    /// `tab_id`'s cell detail panel is open and set to be in a tab of its own.
    pub(in crate::app) fn cell_detail_in_tab(&self, tab_id: u64) -> bool {
        self.workspace
            .runtime(tab_id)
            .is_some_and(|runtime| runtime.cell_detail.open && runtime.cell_detail.placement == CellDetailPlacement::Tab)
    }

    /// The Value tab that shows `tab_id`'s cell detail panel.
    pub(in crate::app) fn cell_detail_host(&self, tab_id: u64) -> Option<u64> {
        self.results_placement
            .detail_tabs
            .iter()
            .find(|(_, tab)| tab.source == tab_id)
            .map(|(host, _)| *host)
    }

    /// The tab whose panel the Value tab `host` shows.
    pub(in crate::app) fn cell_detail_source(&self, host: u64) -> Option<u64> {
        self.results_placement.detail_tabs.get(&host).map(|tab| tab.source)
    }

    /// Brings the panel's Value tab to the front (picking Tab again).
    pub(in crate::app) fn show_cell_detail_host(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(host) = self.cell_detail_host(tab_id) {
            self.activate_tab_ui(host, cx);
        }
    }

    /// Keeps the Value tab in step with the panel of `tab_id` (runs on each notification of the tab):
    /// an open panel set to Tab has its tab (made here, the first time) which follows the selection,
    /// and the tab closes once the panel is closed or put somewhere else. Free without either.
    fn sync_cell_detail_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let wanted = self.cell_detail_in_tab(tab_id);
        if !wanted && self.results_placement.detail_tabs.is_empty() {
            return;
        }
        match (wanted, self.cell_detail_host(tab_id)) {
            (true, Some(host)) => {
                if let Some(tab) = self.results_placement.detail_tabs.get(&host) {
                    let id = tab.surface.entity_id();
                    let app: &mut gpui::App = cx;
                    app.notify(id);
                }
            }
            (true, None) => self.open_cell_detail_host(tab_id, cx),
            (false, Some(host)) => {
                // The panel stays as it is: only its tab goes, and the user lands where they were.
                let back = self.workspace.active_tab().is_some_and(|tab| tab.id == host);
                self.results_placement.detail_tabs.remove(&host);
                self.close_tab_unremembered(host, cx);
                if back {
                    self.activate_tab_ui(tab_id, cx);
                }
            }
            (false, None) => {}
        }
    }

    /// Opens the Value tab of `tab_id`'s panel, named after the tab it follows.
    fn open_cell_detail_host(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(source_title) = self.workspace.tab(tab_id).map(|tab| tab.title.clone()) else {
            return;
        };
        let weak_root = cx.entity().downgrade();
        let host = self.workspace.open_cell_detail_host_tab(tab_id, &format!("{} · {source_title}", t!("grid.value")));
        let surface = cx.new(|_| CellDetailSurface::new(weak_root, tab_id, false));
        self.results_placement.detail_tabs.insert(host, DetailTab { source: tab_id, surface });
        self.activate_tab_ui(host, cx);
    }

    /// A tab closes: a Value tab closes its panel (the place stays Tab, so the panel opens in a tab
    /// again); a tab with a Value tab takes it along.
    fn cell_detail_tab_closing(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(tab) = self.results_placement.detail_tabs.remove(&tab_id) {
            self.close_cell_detail_panel(tab.source, cx);
        } else if let Some(host) = self.cell_detail_host(tab_id) {
            self.results_placement.detail_tabs.remove(&host);
            self.close_tab_unremembered(host, cx);
        }
    }

    /// The content of a Value tab: the panel's cached view, filling the tab.
    pub(in crate::app) fn render_cell_detail_host(&self, host: u64) -> gpui::AnyElement {
        let body = match self.results_placement.detail_tabs.get(&host) {
            // Built when its tab notifies it, not on every draw of the app's window.
            Some(tab) => tab.surface.clone().cached(gpui::StyleRefinement::default().size_full()).into_any_element(),
            None => div().into_any_element(),
        };
        div()
            .debug_selector(|| "cell-detail-tab".into())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .bg(theme::background())
            .text_color(theme::text())
            .child(body)
            .into_any_element()
    }
}

/// Options of every window the results, cell detail, error log and history places open. `Floating`
/// (an `NSPanel` at the floating level on macOS) keeps them above the app's main window, so a click
/// there (a cell the detail panel follows) does not bury them, while a panel hides with the app
/// instead of floating over other apps. It still becomes key, so its inputs and shortcuts work.
pub(in crate::app) fn tab_window_options(
    title: gpui::SharedString,
    size: (f32, f32),
    min_size: (f32, f32),
    cx: &gpui::App,
) -> gpui::WindowOptions {
    gpui::WindowOptions {
        window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::centered(
            None,
            gpui::size(px(size.0), px(size.1)),
            cx,
        ))),
        titlebar: Some(gpui::TitlebarOptions {
            title: Some(title),
            // On Linux the window draws its own title bar (see `ResultsWindow`), as the app's does.
            appears_transparent: cfg!(target_os = "linux"),
            ..Default::default()
        }),
        kind: gpui::WindowKind::Floating,
        is_resizable: true,
        window_min_size: Some(gpui::size(px(min_size.0), px(min_size.1))),
        app_id: Some("tablex".into()),
        // A Wayland compositor without server-side decorations (GNOME) gives a window no title bar
        // of its own: client-side, the window draws one that moves it.
        window_decorations: cfg!(target_os = "linux").then_some(gpui::WindowDecorations::Client),
        ..Default::default()
    }
}

/// The content of a window of its own: the query tab's result view or the tab's cell detail panel,
/// both of which render through `AppRoot`. `AppRoot`'s key handlers are not in this window's
/// dispatch tree, so the few commands such a window needs are handled here.
pub(in crate::app) struct ResultsWindow {
    root: gpui::WeakEntity<AppRoot>,
    tab_id: u64,
    content: WindowContent,
    view: gpui::AnyView,
    /// The title the results window's own title bar shows on Linux.
    title: gpui::SharedString,
    focus: gpui::FocusHandle,
    _root_released: gpui::Subscription,
}

impl ResultsWindow {
    fn new(
        root: gpui::Entity<AppRoot>,
        tab_id: u64,
        view: gpui::AnyView,
        content: WindowContent,
        title: gpui::SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Closed with the close box: the results (the panel) go back to their tab.
        let weak = root.downgrade();
        window.on_window_should_close(cx, {
            let weak = weak.clone();
            move |_, cx| {
                let _ = weak.update(cx, |this, cx| match content {
                    WindowContent::Results => this.results_window_closed(tab_id, cx),
                    WindowContent::CellDetail => this.cell_detail_window_closed(tab_id, cx),
                    WindowContent::ErrorLog => this.error_log_window_closed(cx),
                    WindowContent::History => this.history_window_closed(cx),
                    WindowContent::StageOutput => this.stage_output_window_closed(tab_id, cx),
                });
                true
            }
        });
        // The app's window is gone: nothing renders these results any more.
        let released = cx.observe_release_in(&root, window, |_, _, window, _| window.remove_window());
        // Focused, so that the actions below reach this window with nothing else focused.
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            root: weak,
            tab_id,
            content,
            view,
            title,
            focus,
            _root_released: released,
        }
    }
}

impl Render for ResultsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Drawing this window made it `AppRoot`'s current window (the results update `AppRoot`
        // while they render); the app's window takes that back once this frame is done.
        let root = self.root.entity_id();
        cx.defer(move |cx| give_app_window_its_root(root, cx));
        let tab_id = self.tab_id;
        let results = self.content == WindowContent::Results;
        let content = self.content;
        let body = if results {
            self.view.clone().into_any_element()
        } else {
            // The panel is built when its tab notifies it, not on every draw of this window.
            self.view
                .clone()
                .cached(gpui::StyleRefinement::default().size_full())
                .into_any_element()
        };
        div()
            .debug_selector(move || match content {
                WindowContent::Results => "results-window",
                WindowContent::CellDetail => "cell-detail-window",
                WindowContent::ErrorLog => "error-log-window",
                WindowContent::History => "history-window",
                WindowContent::StageOutput => "stage-output-window",
            }.into())
            .track_focus(&self.focus)
            .when(results, |this| {
                this.on_action(cx.listener(move |this, _: &RunActiveQuery, window, cx| {
                    let _ = this.root.update(cx, |root, cx| root.run_tab_as_its_run_button(tab_id, window, cx));
                }))
                .on_action(cx.listener(move |this, _: &CommitTransaction, window, cx| {
                    let _ = this.root.update(cx, |root, cx| root.end_tab_transaction(tab_id, transaction::TxEnd::Commit, window, cx));
                }))
                .on_action(cx.listener(move |this, _: &RollbackTransaction, window, cx| {
                    let _ = this.root.update(cx, |root, cx| root.end_tab_transaction(tab_id, transaction::TxEnd::Rollback, window, cx));
                }))
                .on_action(cx.listener(move |this, _: &ToggleAutoCommit, window, cx| {
                    let _ = this.root.update(cx, |root, cx| root.toggle_tab_commit_mode(tab_id, window, cx));
                }))
                .on_action(cx.listener(move |this, _: &OpenGridFind, window, cx| {
                    let _ = this.root.update(cx, |root, cx| root.open_grid_find(tab_id, window, cx));
                }))
            })
            // Closing the tab of the window gives the window's content back to the tab.
            .on_action(cx.listener(move |this, _: &CloseActiveTab, _, cx| {
                let content = this.content;
                let _ = this.root.update(cx, |root, cx| match content {
                    WindowContent::Results => root.bring_results_back(tab_id, cx),
                    WindowContent::CellDetail => root.close_cell_detail_window(tab_id, cx),
                    WindowContent::ErrorLog => root.leave_error_log_window(cx),
                    WindowContent::History => root.leave_history_window(cx),
                    WindowContent::StageOutput => root.close_stage_output_window(tab_id, cx),
                });
            }))
            // The Error Log's key closes the log (and with it this window), as it does in the app's window.
            .when(content == WindowContent::ErrorLog, |this| {
                this.on_action(cx.listener(|this, _: &ToggleErrorLog, _, cx| {
                    let _ = this.root.update(cx, |root, cx| root.close_error_log(cx));
                }))
            })
            // Save and Format act on an editor, and this window has none: stop them here so they do
            // not reach the app's window and change a tab the user is not looking at.
            .on_action(cx.listener(|_, _: &SaveActiveSql, _, _| {}))
            .on_action(cx.listener(|_, _: &SaveSqlFileAs, _, _| {}))
            .on_action(cx.listener(|_, _: &FormatSql, _, _| {}))
            // Toggle Results in the results window goes back to the app's window.
            .on_action(cx.listener(|_, _: &ToggleResults, _, cx| {
                cx.defer(|cx| {
                    if let Some((main, _)) = super::super::menus::app_window(cx) {
                        let _ = main.update(cx, |_, window, _| window.activate_window());
                    }
                });
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_color(theme::text())
            // Linux: the results have no header to move their window by, so the window draws a
            // title bar; the panels' own headers move theirs (see `move_window_on_linux`).
            .when(cfg!(target_os = "linux") && (results || content == WindowContent::StageOutput), |this| {
                this.child(self.render_title_bar(window, cx))
            })
            .child(div().flex_1().min_h_0().min_w_0().flex().flex_col().child(body))
    }
}

impl ResultsWindow {
    /// Linux: the results window's own title bar (client-side decorations), which moves the window;
    /// its close button gives the results back to their tab, as the close box does elsewhere.
    fn render_title_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let root = self.root.clone();
        let content = self.content;
        gpui_component::TitleBar::new()
            .bg(theme::chrome())
            .border_b_1()
            .border_color(theme::border())
            .on_close_window(move |_, _, cx| {
                let _ = root.update(cx, |root, cx| match content {
                    WindowContent::StageOutput => root.close_stage_output_window(tab_id, cx),
                    _ => root.bring_results_back(tab_id, cx),
                });
            })
            .child(
                div()
                    .debug_selector(|| "tab-window-title".into())
                    .h_full()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(div().min_w_0().truncate().text_size(px(12.0)).text_color(theme::text_muted()).child(self.title.clone())),
            )
            .children(crate::app::window_buttons::extra_window_buttons(window, cx))
    }
}

/// Linux: a panel in a window of its own (client-side decorations, no title bar) moves the window
/// by the empty part of its header, as a popup moves by it.
pub(in crate::app) fn move_window_on_linux<E: gpui::InteractiveElement + gpui::Styled>(element: E, in_window: bool) -> E {
    if cfg!(target_os = "linux") && in_window {
        element.cursor_grab().on_mouse_down(gpui::MouseButton::Left, |_, window, _| window.start_window_move())
    } else {
        element
    }
}

/// The cached view of a cell detail panel in its window: it owns nothing, `render` forwards to
/// [`AppRoot::render_cell_detail_window`].
pub(in crate::app) struct CellDetailSurface {
    root: gpui::WeakEntity<AppRoot>,
    tab_id: u64,
    /// It is in a window of its own (not in a Value tab of the app's window).
    in_window: bool,
    /// The window's title as last set: only a changed one is set again.
    title: String,
}

impl CellDetailSurface {
    fn new(root: gpui::WeakEntity<AppRoot>, tab_id: u64, in_window: bool) -> Self {
        Self { root, tab_id, in_window, title: String::new() }
    }
}

impl Render for CellDetailSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let in_window = self.in_window;
        let root_id = self.root.entity_id();
        if in_window {
            // The panel renders through `AppRoot`, which makes this window its current one; the app's
            // window takes that back (see `give_app_window_its_root`).
            cx.defer(move |cx| give_app_window_its_root(root_id, cx));
        }
        let title = &mut self.title;
        self.root
            .update(cx, |root, root_cx| {
                if in_window {
                    let new_title = root.cell_detail_window_title(tab_id);
                    if new_title != *title {
                        window.set_window_title(&new_title);
                        *title = new_title;
                    }
                }
                root.render_cell_detail_window(tab_id, window, root_cx)
            })
            .unwrap_or_else(|_| div().into_any_element())
    }
}

/// The cached view of the stage outputs in their window: it owns nothing, `render` forwards to
/// [`AppRoot::render_stage_output_window`].
pub(in crate::app) struct StageOutputSurface {
    root: gpui::WeakEntity<AppRoot>,
    tab_id: u64,
}

impl Render for StageOutputSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        let root_id = self.root.entity_id();
        // The output renders through `AppRoot`, which makes this window its current one; the app's window takes
        // that back (see `give_app_window_its_root`).
        cx.defer(move |cx| give_app_window_its_root(root_id, cx));
        self.root
            .update(cx, |root, root_cx| root.render_stage_output_window(tab_id, window, root_cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

/// The cached view of the Error Log pane in its window: it owns nothing, `render` forwards to
/// [`AppRoot::render_error_log_window`].
pub(in crate::app) struct ErrorLogSurface {
    root: gpui::WeakEntity<AppRoot>,
    /// The pane has been given the keyboard focus (once, when the window first draws).
    focused: bool,
    /// The window is closing: nothing is drawn (see `ErrorLogWindow::retire`).
    retired: bool,
}

impl ErrorLogSurface {
    fn new(root: gpui::WeakEntity<AppRoot>) -> Self {
        Self { root, focused: false, retired: false }
    }
}

impl Render for ErrorLogSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.retired {
            return div().into_any_element();
        }
        let root_id = self.root.entity_id();
        // The pane renders through `AppRoot`, which makes this window its current one; the app's
        // window takes that back (see `give_app_window_its_root`).
        cx.defer(move |cx| give_app_window_its_root(root_id, cx));
        if !self.focused {
            self.focused = true;
            cx.defer_in(window, |this, window, cx| {
                let _ = this.root.update(cx, |root, root_cx| root.focus_error_log(window, root_cx));
            });
        }
        self.root
            .update(cx, |root, root_cx| root.render_error_log_window(window, root_cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

/// The view of the History pane in its window: it owns nothing, it draws the one `HistoryView`'s
/// pane (and follows it: the view notifies it).
pub(in crate::app) struct HistorySurface {
    view: gpui::Entity<super::super::history::HistoryView>,
    /// The window is closing: nothing is drawn.
    retired: bool,
    _follow: gpui::Subscription,
}

impl HistorySurface {
    fn new(view: gpui::Entity<super::super::history::HistoryView>, cx: &mut Context<Self>) -> Self {
        let follow = cx.observe(&view, |_, _, cx| cx.notify());
        Self { view, retired: false, _follow: follow }
    }
}

impl Render for HistorySurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.retired {
            return div().into_any_element();
        }
        self.view.update(cx, |view, view_cx| view.render_pane_window(window, view_cx))
    }
}

/// Draws the app's window again when `AppRoot` (`root`) took a results window as its current
/// window: any draw of the app's window gives it back (`AppRoot` renders under the window's root
/// view, which every draw renders), so only the window's root view is notified, not the whole window
/// (`Window::refresh` would render every cached view again, on every frame of the results window:
/// a scroll there would redraw the editors, tab strips and sidebar here). Nothing in the app's
/// window notifies a results view, so it does not loop.
fn give_app_window_its_root(root: gpui::EntityId, cx: &mut gpui::App) {
    let Some((main, _)) = super::super::menus::app_window(cx) else {
        return;
    };
    let current = cx.with_window(root, |window, _| window.window_handle());
    if current != Some(main) {
        let _ = main.update(cx, |root_view, _, cx| cx.notify(root_view.entity_id()));
    }
}

/// Where a side panel (the Value panel, the Query History's detail pane, the Error Log) can be
/// put. One list of places, one wording, one order for the three panels; each offers the places
/// it supports (`Tab` only where the panel is not in a tab already). The stored settings enums
/// keep their own names: this is only what the menus show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum PanelPlace {
    Right,
    Bottom,
    Popup,
    Window,
    Tab,
}

impl PanelPlace {
    /// The debug selector suffix of the place's menu item.
    pub(in crate::app) fn slug(self) -> &'static str {
        match self {
            Self::Right => "right",
            Self::Bottom => "bottom",
            Self::Popup => "popup",
            Self::Window => "window",
            Self::Tab => "tab",
        }
    }

    pub(in crate::app) fn label(self) -> String {
        match self {
            Self::Right => t!("grid.place_right"),
            Self::Bottom => t!("grid.place_bottom"),
            Self::Popup => t!("grid.place_popup"),
            Self::Window => t!("grid.place_window"),
            Self::Tab => t!("grid.place_tab"),
        }
        .into_owned()
    }

    /// The icons of the Results place menu, so the same place looks the same everywhere.
    pub(in crate::app) fn icon(self) -> &'static str {
        match self {
            Self::Right => "icons/panel-right.svg",
            Self::Bottom => "icons/panel-bottom.svg",
            Self::Popup => "icons/maximize.svg",
            Self::Window => "icons/maximize-2.svg",
            Self::Tab => "icons/rows-3.svg",
        }
    }
}

/// The height of the header of the three side panels.
pub(in crate::app) const PANEL_HEADER_HEIGHT: f32 = 34.0;

/// A panel's header height in `place`: beside the grid (the Right place) it is the grid header's, so
/// the two lines under them are one line; the other places keep `PANEL_HEADER_HEIGHT`.
pub(in crate::app) fn panel_header_height(place: PanelPlace) -> f32 {
    if place == PanelPlace::Right {
        theme::RESULT_GRID_HEADER_HEIGHT
    } else {
        PANEL_HEADER_HEIGHT
    }
}

/// The header bar the three side panels share: height, padding, fill and the line under it. The
/// caller adds the title, its own actions, then `panel_place_button` and the close button.
pub(in crate::app) fn panel_header(selector: &'static str, place: PanelPlace) -> gpui::Div {
    div()
        .debug_selector(move || selector.into())
        .h(px(panel_header_height(place)))
        .flex()
        .items_center()
        .flex_shrink_0()
        .gap(px(2.0))
        .pr(px(6.0))
        .text_size(px(11.0))
        .bg(theme::chrome())
        .border_b_1()
        .border_color(theme::border())
}

/// A panel's title: small and muted.
pub(in crate::app) fn panel_title(title: impl IntoElement) -> gpui::Div {
    div().flex().items_center().flex_shrink_0().gap(px(6.0)).pl(px(12.0)).pr(px(8.0)).whitespace_nowrap().text_size(px(11.0)).text_color(theme::text_muted()).child(title)
}

/// An icon button of a panel's header (actions, close): the same size and look in all three.
/// `chrome` is `detail_view::chrome_button_variant(false, cx)`.
pub(in crate::app) fn panel_icon_button(id: impl Into<gpui::ElementId>, icon: Icon, chrome: gpui_component::button::ButtonCustomVariant) -> Button {
    Button::new(id)
        .icon(icon.size(px(13.0)))
        .with_size(Size::Small)
        .compact()
        .custom(chrome)
        .rounded(px(4.0))
}

/// The control of a panel's header that picks where the panel goes: the icon of the current
/// place and a chevron, opening a menu of `places` (in the order given) with the debug selectors
/// `<selector>-<slug>`. `on_pick` is called with the place chosen.
pub(in crate::app) fn panel_place_button(
    id: impl Into<gpui::ElementId>,
    selector: &'static str,
    places: &'static [PanelPlace],
    current: PanelPlace,
    tooltip: String,
    cx: &gpui::App,
    on_pick: impl Fn(PanelPlace, &mut gpui::App) + Clone + 'static,
) -> AnyElement {
    // The icon is a child, not `.icon()`: gpui-component sizes an icon-only Button as a fixed
    // square, which clips the dropdown caret.
    Button::new(id)
        .debug_selector(move || selector.into())
        .child(Icon::empty().path(current.icon()).size(px(13.0)))
        .with_size(Size::XSmall)
        .compact()
        .custom(super::detail_view::chrome_button_variant(false, cx))
        .rounded(px(4.0))
        .dropdown_caret(true)
        .tooltip(tooltip)
        .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
            places.iter().fold(menu.min_w(px(120.0)), |menu, place| {
                let place = *place;
                let on_pick = on_pick.clone();
                menu.item(place_menu_item(selector, place.slug(), place.icon(), place.label(), place == current, move |app| {
                    on_pick(place, app)
                }))
            })
        })
        .into_any_element()
}

/// One checked item of a placement dropdown (the Results header's and the side panels'): the
/// place's `icon` and `label`, with the debug selector `<selector>-<slug>`.
pub(in crate::app) fn place_menu_item(
    selector: &'static str,
    slug: &'static str,
    icon: &'static str,
    label: String,
    checked: bool,
    on_pick: impl Fn(&mut gpui::App) + 'static,
) -> PopupMenuItem {
    PopupMenuItem::element(move |_, _| {
        div()
            .debug_selector(move || format!("{selector}-{slug}"))
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(12.0))
            .child(Icon::empty().path(icon).size(px(13.0)))
            .child(label.clone())
            // Marks the picked place for the tests (a checked item's check mark is the menu's own).
            .when(checked, |this| {
                this.relative().child(div().debug_selector(move || format!("{selector}-{slug}-checked")).absolute().size(px(1.0)))
            })
    })
    .checked(checked)
    .on_click(move |_, _, app| on_pick(app))
}

/// What `floating_popup` draws: the panel's selector (its resize grip is `<selector>-resize`, the
/// overlay of a drag `<selector>-drag-overlay`), its clamped geometry and window position, the
/// window's size and whether a drag is in progress.
pub(in crate::app) struct FloatingPopup {
    pub selector: &'static str,
    pub geometry: crate::cell_detail::PopupGeometry,
    pub position: (f32, f32),
    pub viewport: gpui::Size<gpui::Pixels>,
    pub dragging: bool,
}

/// A floating, non-modal panel around `content`, shared by the cell detail panel and the Error Log.
/// gpui-component 0.6.6 only offers modal dialogs/sheets and anchored popovers that dismiss on
/// outside click, none of which keep the window interactive or can be dragged, so this composes
/// gpui's own `deferred` + `anchored` primitives (window coordinates, snapped to the window) with
/// a corner resize grip (`on_resize` is its mouse down; the header's drag handle is the caller's).
/// A transparent full-window overlay exists only while dragging, so mouse moves (`on_drag`) are not
/// lost when the pointer leaves the handle; a mouse up ends the drag (`on_end`).
pub(in crate::app) fn floating_popup(
    frame: FloatingPopup,
    content: AnyElement,
    on_resize: impl Fn(&gpui::MouseDownEvent, &mut Window, &mut gpui::App) + 'static,
    on_drag: impl Fn(&gpui::MouseMoveEvent, &mut Window, &mut gpui::App) + 'static,
    on_end: impl Fn(&gpui::MouseUpEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let FloatingPopup { selector, geometry, position: (x, y), viewport, dragging } = frame;
    let on_end = std::rc::Rc::new(on_end);
    let grip = div()
        .debug_selector(move || format!("{selector}-resize"))
        .absolute()
        .right_0()
        .bottom_0()
        .w(px(16.0))
        .h(px(16.0))
        .cursor_nwse_resize()
        .child(
            Icon::empty()
                .path("icons/maximize.svg")
                .size(px(10.0))
                .text_color(theme::text_faint())
                .absolute()
                .right(px(3.0))
                .bottom(px(3.0)),
        )
        .on_mouse_down(gpui::MouseButton::Left, on_resize);
    let popup = div()
        .id(selector)
        .debug_selector(move || selector.into())
        // The popup floats over the window in a deferred layer; without occluding, wheel/click
        // events also reach what is behind it (scrolling the popup scrolled the table). `occlude`
        // blocks all mouse interaction, including scroll, for hitboxes behind it.
        .occlude()
        .relative()
        .w(px(geometry.size.0))
        .h(px(geometry.size.1))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme::border_strong())
        // Visible elevation: 1px border plus a soft, dark drop shadow (offset down, wide blur).
        .shadow(vec![
            gpui::BoxShadow {
                color: gpui::hsla(0.0, 0.0, 0.0, 0.55),
                offset: gpui::point(px(0.0), px(10.0)),
                blur_radius: px(28.0),
                spread_radius: px(0.0),
                inset: false,
            },
            gpui::BoxShadow {
                color: gpui::hsla(0.0, 0.0, 0.0, 0.35),
                offset: gpui::point(px(0.0), px(2.0)),
                blur_radius: px(6.0),
                spread_radius: px(0.0),
                inset: false,
            },
        ])
        .overflow_hidden()
        .bg(theme::background())
        .child(content)
        .child(grip);
    let overlay = dragging.then(|| {
        let (up, up_out) = (on_end.clone(), on_end);
        gpui::deferred(
            gpui::anchored().position(gpui::point(px(0.0), px(0.0))).child(
                div()
                    .debug_selector(move || format!("{selector}-drag-overlay"))
                    .w(viewport.width)
                    .h(viewport.height)
                    .on_mouse_move(on_drag)
                    .on_mouse_up(gpui::MouseButton::Left, move |event, window, cx| up(event, window, cx))
                    .on_mouse_up_out(gpui::MouseButton::Left, move |event, window, cx| up_out(event, window, cx)),
            ),
        )
        .with_priority(2)
    });
    div()
        .children(overlay)
        .child(
            gpui::deferred(
                gpui::anchored()
                    .position(gpui::point(px(x), px(y)))
                    .snap_to_window()
                    .child(popup),
            )
            .with_priority(1),
        )
        .into_any_element()
}

impl AppRoot {
    /// The control in the Results header that picks where the results of `tab_id` go.
    pub(in crate::app) fn render_results_place_menu(
        &self,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = self.results_place(tab_id);
        let root = cx.entity().downgrade();
        let hide_key = shortcuts::label(&self.settings.shortcuts, "results.toggle");
        Button::new(("results-place", tab_id))
            .debug_selector(|| "results-place".into())
            .icon(Icon::empty().path(current.icon()).size(px(12.0)))
            .compact()
            .ghost()
            .tooltip(t!("grid.results_position"))
            .dropdown_menu(move |menu, _, _| {
                let menu = ResultsPlace::ALL.iter().fold(menu, |menu, place| {
                    let place = *place;
                    let root = root.clone();
                    menu.item(place_menu_item("results-place", place.slug(), place.icon(), place.label(), place == current, move |app| {
                        let _ = root.update(app, |this, cx| this.set_results_place(tab_id, place, cx));
                    }))
                });
                // Results in a Results tab or window are not "hidden": they have a place already.
                if !current.is_beside() {
                    return menu;
                }
                let root = root.clone();
                let hide_key = hide_key.clone();
                menu.separator().item(
                    PopupMenuItem::element(move |_, _| {
                        div()
                            .debug_selector(|| "results-hide".into())
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(Icon::empty().path("icons/eye-off.svg").size(px(13.0)))
                            .child(div().flex_1().child(t!("grid.hide_results")))
                            .children(hide_key.clone().map(|key| {
                                div().text_size(px(11.0)).text_color(theme::text_muted()).child(key)
                            }))
                    })
                    .on_click(move |_, _, app| {
                        let _ = root.update(app, |this, cx| this.toggle_results(tab_id, cx));
                    }),
                )
            })
            .into_any_element()
    }

    /// What a query tab shows under its editor while its results are hidden (Toggle Results): that
    /// they are, the key, and a button that shows them again.
    pub(in crate::app) fn render_hidden_results_note(&self, tab_id: u64, cx: &mut Context<Self>) -> AnyElement {
        let key = shortcuts::label(&self.settings.shortcuts, "results.toggle");
        div()
            .debug_selector(|| "results-hidden-note".into())
            .flex_shrink_0()
            .h(px(36.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .bg(theme::chrome())
            .border_t_1()
            .border_color(theme::border())
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            .child(Icon::empty().path("icons/eye-off.svg").size(px(13.0)))
            .child(div().flex_1().min_w_0().truncate().child(t!("grid.results_are_hidden")))
            .child(
                Button::new(("results-hidden-show", tab_id))
                    .debug_selector(|| "results-hidden-show".into())
                    .label(t!("grid.show_hidden_results"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_results(tab_id, cx))),
            )
            .children(key.map(|key| {
                div()
                    .debug_selector(|| "results-hidden-key".into())
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .child(key)
            }))
            .into_any_element()
    }

    /// What a query tab shows where its results were, while they are in a tab or a window of
    /// their own: where they are, a button that shows them and one that brings them back.
    pub(in crate::app) fn render_moved_results_note(
        &self,
        tab_id: u64,
        place: ResultsPlace,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = match place {
            ResultsPlace::Window => t!("grid.results_are_in_a_window"),
            _ => t!("grid.results_are_in_a_tab"),
        };
        div()
            .debug_selector(|| "results-moved-note".into())
            .flex_shrink_0()
            .h(px(36.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .bg(theme::chrome())
            .border_t_1()
            .border_color(theme::border())
            .text_size(px(12.0))
            .text_color(theme::text_muted())
            .child(Icon::empty().path(place.icon()).size(px(13.0)))
            .child(div().flex_1().min_w_0().truncate().child(text))
            .child(
                Button::new(("results-moved-show", tab_id))
                    .debug_selector(|| "results-moved-show".into())
                    .label(t!("grid.show_results"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| this.show_moved_results(tab_id, cx))),
            )
            .child(
                Button::new(("results-moved-back", tab_id))
                    .debug_selector(|| "results-moved-back".into())
                    .label(t!("grid.bring_results_back"))
                    .compact()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| this.bring_results_back(tab_id, cx))),
            )
            .into_any_element()
    }
}
