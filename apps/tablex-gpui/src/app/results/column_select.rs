//! Whole-column selection from the grid header: a click picks the column, Shift-click extends to a range of
//! columns, Cmd-click (Ctrl on Linux and Windows) adds or removes one.
//!
//! The picked columns are spans in `GridSelection::columns` (see `grid.rs`), never cells: every loaded row is
//! in them, also the rows a page gains later, and picking costs the same for ten rows and for a million.
//! Copy, export, the footer's sums, the screenshot and the edits read them as one rectangle per span
//! (`AppRoot::selection_blocks`).

use super::super::*;
use crate::grid::ColumnPickMode;

/// What a header click does, from the keys held: Cmd (Ctrl) adds or removes the column, Shift extends from
/// the anchor, no key picks just this column.
pub(in crate::app) fn pick_mode(modifiers: &gpui::Modifiers, cx: &gpui::App) -> ColumnPickMode {
    if modifiers.secondary(cx) {
        ColumnPickMode::Toggle
    } else if modifiers.shift {
        ColumnPickMode::Extend
    } else {
        ColumnPickMode::Replace
    }
}

impl AppRoot {
    /// A click on the header of display column `column`. A result without rows has nothing to pick.
    pub(in crate::app) fn click_header_column(
        &mut self,
        tab_id: u64,
        column: usize,
        mode: ColumnPickMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = self.grid(tab_id).row_count();
        if rows == 0 || column >= self.display_column_count(tab_id) {
            return;
        }
        self.view(tab_id).grid_ui.selection.borrow_mut().pick_column(column, rows, mode);
        self.view_mut(tab_id).grid_focus(cx).focus(window, cx);
        self.after_header_pick(tab_id, cx);
    }

    /// A right-click on a header: picks the column unless it is in the picked ones already (the menu then acts
    /// on all of them).
    pub(in crate::app) fn context_click_header_column(&mut self, tab_id: u64, column: usize, cx: &mut Context<Self>) {
        let rows = self.grid(tab_id).row_count();
        if rows == 0 || column >= self.display_column_count(tab_id) {
            return;
        }
        let picked = self.view(tab_id).grid_ui.selection.borrow().columns.as_ref().is_some_and(|pick| pick.contains(column));
        if !picked {
            self.view(tab_id).grid_ui.selection.borrow_mut().pick_column(column, rows, ColumnPickMode::Replace);
            self.after_header_pick(tab_id, cx);
        }
    }

    /// The panels that follow the selection catch up with the cursor cell (the first of the column).
    fn after_header_pick(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let cursor = self.view(tab_id).grid_ui.selection.borrow().range.map(|range| range.end);
        if let Some(cursor) = cursor {
            self.refresh_cell_detail_target(tab_id, cursor);
        }
        self.follow_panel_compare(tab_id, cx);
        self.notify_tab(tab_id, cx);
    }
}
