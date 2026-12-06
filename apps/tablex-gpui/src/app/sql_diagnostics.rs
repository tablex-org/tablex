//! Live diagnostics of the SQL editor: while typing pauses, the statement under the caret is checked
//! against the metadata the completion already caches, and the unknown tables and columns are underlined
//! (the editor's own diagnostics: a squiggle, and the message when the pointer rests on it).
//!
//! A keystroke costs one timer. When it fires (`DEBOUNCE` after the last edit), the background executor
//! lexes the script (the statement under the caret, and what the script says about created tables and
//! schema changes); the UI thread then checks that one statement against the cached catalog, which is
//! cost in proportion to the statement, not to the script. Nothing here asks a server for anything.
//! The editor drops its diagnostics at every edit, so a result for text that has changed since it was
//! asked for is dropped as well (`generation`).

use super::completion::{flavor_of, kind_of_tab, navigator_catalog, sql_editor_for};
use super::*;
use crate::completion::diagnose::{diagnose, Problem, Script};
use crate::completion::sql_lex::statement_bounds;
use gpui::Task;
use gpui_component::highlighter::{Diagnostic, DiagnosticSeverity};
use gpui_component::input::{Position, RopeExt};
use std::ops::Range;

/// How long the typing pauses before the statement is checked.
const DEBOUNCE: Duration = Duration::from_millis(300);

/// One tab's check in flight.
#[derive(Default)]
pub(super) struct DiagnosticsRun {
    /// Bumped by every edit and every settings change: a result is applied only while it is the latest.
    pub(super) generation: u64,
    /// The check waiting for the pause; replacing it cancels the previous one.
    pending: Option<Task<()>>,
    /// Checks that ran (tests read it).
    #[cfg(test)]
    pub(super) ran: usize,
    /// How long the last check took on the UI thread (tests read it).
    #[cfg(test)]
    pub(super) last_check: Duration,
}

/// What the background lexing found.
struct Located {
    text: Arc<str>,
    statement: Range<usize>,
    script: Script,
}

/// The editor's diagnostics replaced by `found` (byte ranges of `text` with their messages).
pub(super) fn set_editor_diagnostics(
    editor: &gpui::Entity<EditorState>,
    found: &[(Range<usize>, String, DiagnosticSeverity)],
    cx: &mut gpui::App,
) {
    editor.update(cx, |state, cx| {
        let rope = state.text().clone();
        let Some(set) = state.diagnostics_mut() else { return };
        set.reset(&rope);
        for (range, message, severity) in found {
            let (start, end): (Position, Position) =
                (rope.offset_to_position(range.start.min(rope.len())), rope.offset_to_position(range.end.min(rope.len())));
            set.push(Diagnostic::new(start..end, message.clone()).with_severity(*severity));
        }
        cx.notify();
    });
}

impl AppRoot {
    /// An edit of the tab's editor: checks the statement once the typing pauses.
    pub(super) fn schedule_sql_diagnostics(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if !self.is_sql_tab(tab_id) {
            return;
        }
        let run = self.query_editors.diagnostics.entry(tab_id).or_default();
        run.generation += 1;
        if !self.settings.editor.live_diagnostics {
            run.pending = None;
            return;
        }
        let generation = run.generation;
        run.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.locate_for_diagnostics(tab_id, generation, cx));
        }));
    }

    /// The settings changed: the checks that were waiting stop, and the underlines of a switched-off check go.
    pub(super) fn sql_diagnostics_setting_changed(&mut self, cx: &mut Context<Self>) {
        let tabs: Vec<u64> = self.query_editors.by_tab.keys().copied().collect();
        let live = self.settings.editor.live_diagnostics;
        for tab_id in tabs {
            if !self.is_sql_tab(tab_id) {
                continue;
            }
            if live {
                self.schedule_sql_diagnostics(tab_id, cx);
            } else {
                let run = self.query_editors.diagnostics.entry(tab_id).or_default();
                run.generation += 1;
                run.pending = None;
                if let Some(editor) = self.query_editors.by_tab.get(&tab_id) {
                    set_editor_diagnostics(editor, &[], cx);
                }
            }
        }
    }

    fn is_sql_tab(&self, tab_id: u64) -> bool {
        self.workspace.tab(tab_id).is_some_and(super::assistant::is_sql_editor)
    }

    /// Off the UI thread: the statement under the caret and what the script says (the whole script is lexed).
    fn locate_for_diagnostics(&mut self, tab_id: u64, generation: u64, cx: &mut Context<Self>) {
        let (Some(editor), Some(tab)) = (self.query_editors.by_tab.get(&tab_id), self.workspace.tab(tab_id)) else {
            return;
        };
        if !super::assistant::is_sql_editor(tab) || !self.settings.editor.live_diagnostics {
            return;
        }
        let flavor = flavor_of(kind_of_tab(self, tab));
        let (rope, cursor) = {
            let state = editor.read(cx);
            // The rope is shared, not copied.
            (state.text().clone(), state.cursor())
        };
        let job = cx.background_executor().spawn(async move {
            let text: Arc<str> = Arc::from(rope.to_string());
            let statement = statement_bounds(&text, cursor.min(text.len()), flavor);
            let script = Script::of(&text, flavor);
            Located { text, statement, script }
        });
        if let Some(run) = self.query_editors.diagnostics.get_mut(&tab_id) {
            run.pending = Some(cx.spawn(async move |this, cx| {
                let located = job.await;
                let _ = this.update(cx, |this, cx| this.check_statement(tab_id, generation, located, cx));
            }));
        }
    }

    /// On the UI thread, over the statement only: the cached catalog is asked, nothing is loaded.
    fn check_statement(&mut self, tab_id: u64, generation: u64, located: Located, cx: &mut Context<Self>) {
        if self.query_editors.diagnostics.get(&tab_id).is_none_or(|run| run.generation != generation) {
            return;
        }
        let (Some(editor), Some(tab)) = (self.query_editors.by_tab.get(&tab_id).cloned(), self.workspace.tab(tab_id)) else {
            return;
        };
        let kind = kind_of_tab(self, tab);
        #[cfg(test)]
        let started = Instant::now();
        let found = {
            let config = sql_editor_for(self, tab, kind, false, None);
            let catalog = navigator_catalog(self, tab, kind, false);
            diagnose(&config, &located.text, located.statement.clone(), &catalog, &located.script)
        };
        #[cfg(test)]
        if let Some(run) = self.query_editors.diagnostics.get_mut(&tab_id) {
            run.ran += 1;
            run.last_check = started.elapsed();
        }
        let messages: Vec<(Range<usize>, String, DiagnosticSeverity)> = found
            .into_iter()
            .map(|diagnosis| {
                let message = match &diagnosis.problem {
                    Problem::UnknownTable { name } => t!("editor.unknown_table", name = name.clone()).into_owned(),
                    Problem::UnknownColumn { column, table } => {
                        t!("editor.unknown_column", column = column.clone(), table = table.clone()).into_owned()
                    }
                };
                (diagnosis.range, message, DiagnosticSeverity::Warning)
            })
            .collect();
        // Only for the text that was checked (the generation says no edit came since).
        set_editor_diagnostics(&editor, &messages, cx);
    }
}
