//! Scrolling to the end of the rows loads the next page below them (the `results.load_on_scroll` setting), for every kind of
//! connection whose result has a next page: the same request the pager's Next sends, and rows that are added instead of
//! rows that replace. The scroll position, the selection, the column widths and staged changes stay.

use super::*;
use crate::grid_source::GridContentSource;

/// The next page is asked for when this many rows or fewer are left below the ones in view.
const ROWS_AHEAD: usize = 20;

impl AppRoot {
    pub(in crate::app) fn is_loading_more(&self, tab_id: u64) -> bool {
        self.workspace.runtime(tab_id).is_some_and(|runtime| runtime.pagination.is_loading_more())
    }

    /// Called while the rows of `tab_id` are laid out, `end` the row after the last one in view. Only scrolling down loads:
    /// a page that opens, a repaint, or a refresh that lands at the end of the rows does not.
    pub(in crate::app) fn watch_end_of_rows(&self, tab_id: u64, end: usize, cx: &mut Context<Self>) {
        if end + ROWS_AHEAD < self.grid(tab_id).row_count() || !self.settings.results.load_on_scroll {
            return;
        }
        // Not while the list is being laid out: a run changes what it shows.
        let root = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = root.update(cx, |this, cx| {
                let documents = this.mongo_documents_view_active(tab_id);
                let view = this.view_mut(tab_id);
                let scroll = if documents { &view.mongo_document_scroll } else { &view.grid_scroll };
                let offset = scroll.0.borrow().base_handle.offset().y;
                let down = offset < view.scrolled_to - px(0.5);
                view.scrolled_to = offset;
                if down {
                    this.load_more_rows(tab_id, cx);
                }
            });
        });
    }

    /// The wheel turned over the grid, `delta` down when negative. Rows that all fit in the view have nothing to scroll, and down
    /// asks for more all the same; and beside narrow columns the space to their right scrolls the rows as the rows do.
    pub(in crate::app) fn wheel_over_grid(&mut self, tab_id: u64, at: gpui::Point<gpui::Pixels>, delta: gpui::Pixels, cx: &mut Context<Self>) {
        let rows = self.view(tab_id).grid_scroll.0.borrow().base_handle.clone();
        let (bounds, offset, most) = (rows.bounds(), rows.offset(), rows.max_offset().y);
        if most <= px(0.0) {
            if delta < px(0.0) && self.settings.results.load_on_scroll {
                self.load_more_rows(tab_id, cx);
            }
        } else if at.x >= bounds.right() && at.y >= bounds.top() && at.y < bounds.bottom() {
            let to = (offset.y + delta).clamp(-most, px(0.0));
            if to != offset.y {
                rows.set_offset(gpui::point(offset.x, to));
                self.notify_tab(tab_id, cx);
            }
        }
    }

    /// Loads the page after the loaded rows below them, unless something else holds the result: a run, an open editor, a local
    /// sort (whose order covers the rows it was made with), or a failure the user has not seen to.
    pub(in crate::app) fn load_more_rows(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let view = self.view(tab_id);
        if view.grid_ui.inline_edit.is_some() || view.mongo.document_edit.is_some() || self.scenario_ui.service.is_some() {
            return;
        }
        let (Some(tab), Some(runtime)) = (self.workspace.tab(tab_id), self.workspace.runtime(tab_id)) else {
            return;
        };
        let ready = matches!(runtime.query.status(), crate::query::QueryStatus::Ready { .. } | crate::query::QueryStatus::Cancelled);
        if !ready || !runtime.pagination.has_next() || runtime.grid.is_page_sorted() || runtime.sql_apply_running {
            return;
        }
        if self.query_tasks.pending_runs.contains_key(&tab_id) || !self.driver_runtime.sessions.contains_key(&tab.connection_id) {
            return;
        }
        let Some(statement) = runtime.last_executed_query.clone().filter(|statement| !statement.is_empty()) else {
            return;
        };
        let mongo = tab.query_mode.is_mongo();
        if mongo {
            // The page is asked for with what the tab says now: not when that is no longer what the rows came from.
            let same = if tab.query_mode.is_mongo_find() {
                let (filter, sort, project) = runtime.mongo.find_texts();
                super::mongo::mongo_query_signature_from_parts(&filter, &sort, &project) == statement
            } else if tab.query_mode.is_mongo_aggregate() {
                self.aggregate_draft(tab_id)
                    .is_some_and(|draft| draft.final_write().is_none() && draft.run_payload(false)["pipeline"].as_str() == Some(statement.as_str()))
            } else {
                runtime.shell.is_none()
            };
            if !same || !matches!(runtime.grid.source(), GridContentSource::Bson(_)) {
                return;
            }
        } else if tab.query_mode.is_redis_key() && self.redis_tab_key_type(tab_id) == Some(crate::redis::KeyType::String) {
            // The value of a string is one text, not rows.
            return;
        }
        let asked = self.workspace.runtime_mut(tab_id).is_some_and(|runtime| runtime.pagination.ask_more());
        if !asked {
            return;
        }
        if mongo {
            self.run_tab_query(tab_id, cx);
        } else {
            self.run_sql(tab_id, statement, None, cx);
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.pagination.forget_more();
        }
        if self.is_loading_more(tab_id) {
            if let Some((run, _)) = self.query_tasks.started_at.get(&tab_id) {
                self.query_tasks.paging.insert(tab_id, (*run, true));
            }
        }
        cx.notify();
    }

    /// Rows were added below: everything on screen stays where it is. New columns (a page of sampled items or documents can
    /// bring some) go last.
    pub(in crate::app) fn land_more_rows(&mut self, tab_id: u64, columns_before: usize) {
        self.apply_time_display(tab_id);
        if self.grid(tab_id).column_count() == columns_before {
            return;
        }
        let Some(derived) = self.derived_columns(tab_id) else {
            return;
        };
        let view = self.view_mut(tab_id);
        view.grid_ui.visible_columns = derived.visible_columns;
        view.grid_ui.pinned = derived.pinned;
        view.grid_ui.layout = derived.layout;
    }

    /// The next page of documents, below the ones on screen.
    pub(in crate::app) fn add_mongo_rows(&mut self, tab_id: u64, page: engine_driver_api::QueryPage, payload: DriverMongoResult, mut guard: DriverPageGuard) -> bool {
        let DriverMongoResult::PageLease(lease) = payload else {
            return false;
        };
        let Some(runtime) = self.workspace.runtime_mut(tab_id) else {
            return false;
        };
        let GridContentSource::Bson(shown) = runtime.grid.source() else {
            return false;
        };
        let (start, columns_before) = (runtime.grid.loaded_row_count(), runtime.grid.column_count());
        let source = shown.with_more_rows(&BsonGridSource::new(lease, page.columns.clone(), page.row_count));
        runtime.mongo.observe_result_columns(page.columns.iter().map(|column| column.name.clone()));
        let offset = runtime.pagination.next_offset().max(0) as u64;
        let (total, exact) = runtime.mongo.window.clamp_page(offset, page.row_count, page.total_count, page.total_is_exact);
        runtime.pagination.set_page_result_count(page.row_count as usize, total, exact);
        runtime.more_driver_pages.push((page.page_id, start));
        runtime.grid = runtime.grid.with_more_rows(GridContentSource::Bson(source));
        if runtime.mongo.has_pending_mutations() {
            super::mongo::rebuild_mongo_pending_overlay(runtime);
        }
        guard.disarm();
        self.land_more_rows(tab_id, columns_before);
        true
    }
}
