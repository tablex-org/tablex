//! A MongoDB script that is one aggregation call: `db.<coll>.aggregate([...])` can be opened in the
//! aggregation builder, with its pipeline (comments included), or saved as a pipeline.
//!
//! Whether the statement under the caret is such a call is worked out off the UI thread, once the
//! script has not changed and the caret has not moved for [`DEBOUNCE`]: the editor's render only
//! compares two numbers (the edit counter and the caret) against what was last asked for, so a
//! frame or a keystroke never parses. The toolbar button, the editor's right-click menu and the
//! command palette show their entries while a call is found; using one detects again on the text as
//! it is at that moment, so a stale answer can never open the wrong pipeline.
use super::*;
use std::time::Duration;

const DEBOUNCE: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct ScriptAggregateState {
    /// Bumped by every edit of the script.
    revision: u64,
    /// `(revision, caret)` the detection was last asked for.
    asked: Option<(u64, usize)>,
    /// The call under the caret, as of `asked`.
    found: Option<engine_agent::ScriptAggregate>,
    pending: Option<Task<()>>,
}

/// The aggregation call of the statement of `text` the caret is in (`None` when it is not exactly one).
pub(super) fn aggregate_under_caret(text: &str, caret: usize) -> Option<engine_agent::ScriptAggregate> {
    if text.len() > crate::mongo_sql_highlight::MAX_SCRIPT_BYTES {
        return None;
    }
    let range = crate::mongo_script::statement_at(text, caret)?;
    engine_agent::single_aggregate(&text[range])
}

impl AppRoot {
    /// A script tab's text changed.
    pub(super) fn note_script_edit(&mut self, tab_id: u64) {
        if self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_script()) {
            self.query_editors.script_aggregate.entry(tab_id).or_default().revision += 1;
        }
    }

    /// Whether the statement under the caret of the tab's script is one aggregation call (as last worked out).
    pub(super) fn script_has_aggregate(&self, tab_id: u64) -> bool {
        self.query_editors
            .script_aggregate
            .get(&tab_id)
            .is_some_and(|state| state.found.is_some())
    }

    /// Called as the script toolbar renders: asks for a detection when the text or the caret is not
    /// what the last one was for.
    pub(super) fn sync_script_aggregate(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(editor) = self.query_editors.by_tab.get(&tab_id) else {
            return;
        };
        let caret = editor.read(cx).cursor();
        let state = self.query_editors.script_aggregate.entry(tab_id).or_default();
        let wanted = (state.revision, caret);
        if state.asked == Some(wanted) {
            return;
        }
        state.asked = Some(wanted);
        state.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.detect_script_aggregate(tab_id, wanted, cx));
        }));
    }

    fn detect_script_aggregate(&mut self, tab_id: u64, wanted: (u64, usize), cx: &mut Context<Self>) {
        let Some(editor) = self.query_editors.by_tab.get(&tab_id) else {
            return;
        };
        // O(1): the rope is shared, the copy happens on the background thread.
        let rope = editor.read(cx).text().clone();
        let caret = wanted.1;
        let found = cx
            .background_executor()
            .spawn(async move { aggregate_under_caret(&rope.to_string(), caret) });
        let Some(state) = self.query_editors.script_aggregate.get_mut(&tab_id) else {
            return;
        };
        state.pending = Some(cx.spawn(async move |this, cx| {
            let found = found.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(state) = this.query_editors.script_aggregate.get_mut(&tab_id) {
                    // An answer for text or a caret that has moved on is dropped: the next one is on its way.
                    if state.asked == Some(wanted) && state.found != found {
                        state.found = found;
                        cx.notify();
                    }
                }
            });
        }));
    }

    /// The call under the caret, detected now on the editor's text (the user's own click).
    fn script_aggregate_now(&mut self, tab_id: u64, cx: &mut Context<Self>) -> Option<engine_agent::ScriptAggregate> {
        let editor = self.query_editors.by_tab.get(&tab_id)?.clone();
        let (text, caret) = editor.read_with(cx, |state, _| (state.value().to_string(), state.cursor()));
        let found = aggregate_under_caret(&text, caret);
        if found.is_none() {
            self.script_toolbar.set_notice(tab_id, t!("aggregate.script_not_one").into_owned());
            cx.notify();
        }
        found
    }

    /// Opens an Aggregate tab on the call's collection with its pipeline loaded (Text mode, comments kept).
    fn open_script_aggregate_tab(
        &mut self,
        tab_id: u64,
        aggregate: &engine_agent::ScriptAggregate,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let (connection, database) = self.workspace.tab(tab_id).map(|tab| (tab.connection_id.clone(), tab.database.clone()))?;
        let database = aggregate.database.clone().unwrap_or(database);
        if database.is_empty() {
            self.script_toolbar.set_notice(tab_id, t!("aggregate.script_no_database").into_owned());
            cx.notify();
            return None;
        }
        let mut draft = crate::aggregate::AggregateDraft::new();
        // The text is kept whether or not it parses: the tab shows the error.
        let _ = draft.apply_text(&aggregate.pipeline);
        Some(self.open_aggregate_tab(&connection, &database, &aggregate.collection, draft, cx))
    }

    /// "Open in Aggregation Builder": the statement under the caret becomes an Aggregate tab.
    pub(super) fn open_script_in_aggregation_builder(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(aggregate) = self.script_aggregate_now(tab_id, cx) {
            self.open_script_aggregate_tab(tab_id, &aggregate, cx);
        }
    }

    /// "Save as Pipeline…": the same tab, with the Save dialog of a pipeline open on it.
    pub(super) fn save_script_as_pipeline(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(aggregate) = self.script_aggregate_now(tab_id, cx) {
            if let Some(opened) = self.open_script_aggregate_tab(tab_id, &aggregate, cx) {
                self.open_aggregate_save_dialog(opened, false, window, cx);
            }
        }
    }

    /// The tab the action was asked in: the active one, when it is a MongoDB script.
    pub(super) fn active_script_tab(&self) -> Option<u64> {
        self.workspace
            .active_tab()
            .filter(|tab| tab.query_mode.is_mongo_script())
            .map(|tab| tab.id)
    }
}
