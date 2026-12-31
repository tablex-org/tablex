//! What the text that Run would send reads, said in the editor's status line before anything runs, on a database that bills a
//! query by the bytes it reads (a driver with `query.sql_estimate`: BigQuery's dry run, which is free).
//!
//! A pause of the typing, or of the caret, asks. The question goes over a session of its own, kept for the connection, so it
//! neither waits for a query of the tab nor makes one wait. While it is out, and when the server refuses the text (half a
//! statement, a table that is not there), nothing is shown: the number is never one of another text.

use std::sync::{Arc, Mutex, PoisonError};

use engine_driver_api::Capability;
use gpui::Task;

use super::accounts::DriverCatalog;
use super::structure_edit::apply::SessionSpec;
use super::table_stats::format_bytes;
use super::*;
use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};

/// How long the editor rests before the server is asked.
const DEBOUNCE: Duration = Duration::from_millis(600);
/// An editor with more text than this is not read at every pause.
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// The most statements of a script that are asked about, one by one.
const MAX_STATEMENTS: usize = 10;
/// From here the number is written in the colour of a warning.
const MUCH_BYTES: u64 = 100 << 30;

/// How the number of bytes is to be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Accuracy {
    Exact,
    AtLeast,
    AtMost,
    About,
}

/// What a text would read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Estimate {
    pub(super) bytes: u64,
    pub(super) accuracy: Accuracy,
    /// It is a query: one that reads nothing is worth saying, a `CREATE TABLE` that reads nothing is not.
    pub(super) query: bool,
}

impl Estimate {
    /// Of two statements of a script.
    fn and(self, other: Self) -> Self {
        let accuracy = if self.accuracy == other.accuracy || other.accuracy == Accuracy::Exact {
            self.accuracy
        } else if self.accuracy == Accuracy::Exact {
            other.accuracy
        } else {
            Accuracy::About
        };
        Self { bytes: self.bytes.saturating_add(other.bytes), accuracy, query: self.query || other.query }
    }

    fn label(self) -> Option<String> {
        let size = format_bytes(self.bytes);
        (self.bytes > 0 || self.query).then(|| {
            match self.accuracy {
                Accuracy::Exact => t!("editor.reads", size = size),
                Accuracy::AtLeast => t!("editor.reads_at_least", size = size),
                Accuracy::AtMost => t!("editor.reads_at_most", size = size),
                Accuracy::About => t!("editor.reads_about", size = size),
            }
            .into_owned()
        })
    }
}

/// The session the questions of one connection go over, opened by the first.
type Session = Arc<Mutex<Option<DriverCatalog>>>;

/// Tests: what answers instead of a server.
#[cfg(test)]
pub(super) type Injected = Arc<dyn Fn(&str) -> Option<Estimate> + Send + Sync>;

/// Where a question goes.
enum Source {
    Driver(Session, Box<SessionSpec>),
    #[cfg(test)]
    Injected(Injected),
}

#[derive(Default)]
pub(super) struct Estimates {
    tabs: HashMap<u64, TabEstimate>,
    sessions: HashMap<String, Session>,
    #[cfg(test)]
    pub(super) injected: Option<Injected>,
}

#[derive(Default)]
struct TabEstimate {
    /// The pause, or the question, that is under way; replacing it drops the answer.
    pending: Option<Task<()>>,
    /// The editor when the pause began.
    resting: Option<Resting>,
    /// The text and the database last asked about.
    asked: Option<(String, String)>,
    answer: Option<Estimate>,
}

/// What the answer is about: the text (shared with the editor, not copied), the selection and the database.
struct Resting {
    text: gpui_component::input::Rope,
    selection: std::ops::Range<usize>,
    database: String,
}

impl Estimates {
    pub(super) fn remove_tab(&mut self, tab_id: u64) {
        self.tabs.remove(&tab_id);
    }

    /// The connection was closed: so is its session, off the UI thread.
    pub(super) fn forget_connection(&mut self, connection: &str, cx: &mut gpui::App) {
        if let Some(session) = self.sessions.remove(connection) {
            cx.background_executor().spawn(smol::unblock(move || drop(session))).detach();
        }
    }
}

/// The one row of `sql_estimate`: `bytes`, `accuracy`, `statement_type`.
fn read_answer(batch: &arrow_array::RecordBatch) -> Option<Estimate> {
    let text = |name: &str| {
        let column = batch.schema().index_of(name).ok()?;
        let reader = ArrowCellReader::new(batch.column(column).as_ref(), BinaryDisplay::Hex);
        (batch.num_rows() > 0 && !reader.is_null(0)).then(|| reader.text(0, &mut String::new()).to_owned())
    };
    let accuracy = match text("accuracy")?.as_str() {
        "PRECISE" => Accuracy::Exact,
        "LOWER_BOUND" => Accuracy::AtLeast,
        "UPPER_BOUND" => Accuracy::AtMost,
        _ => Accuracy::About,
    };
    Some(Estimate { bytes: text("bytes")?.parse().ok()?, accuracy, query: text("statement_type").as_deref() == Some("SELECT") })
}

impl Source {
    /// What `statements` read together; `None` when the server refuses one of them. Blocking.
    fn ask(self, statements: &[String], database: Option<String>) -> Option<Estimate> {
        match self {
            Self::Driver(session, spec) => {
                let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
                let mut opened = match session.take() {
                    Some(opened) => opened,
                    None => DriverCatalog::open(*spec).ok()?,
                };
                let mut lost = false;
                let total = sum(statements, |sql| {
                    match opened.query_batch("sql_estimate", database.clone(), None, 1, serde_json::json!({ "sql": sql }), None) {
                        Ok(read) => read_answer(&read.batch),
                        Err(error) => {
                            lost = crate::sessions::is_connection_lost_error(&error.to_string());
                            None
                        }
                    }
                });
                if !lost {
                    *session = Some(opened);
                }
                total
            }
            #[cfg(test)]
            Self::Injected(answer) => sum(statements, |sql| answer(sql)),
        }
    }
}

fn sum(statements: &[String], mut ask: impl FnMut(&str) -> Option<Estimate>) -> Option<Estimate> {
    let mut total: Option<Estimate> = None;
    for sql in statements {
        let one = ask(sql)?;
        total = Some(total.map_or(one, |total| total.and(one)));
    }
    total
}

impl AppRoot {
    /// Whether the tab's driver says what a text would read: on such a database every read that nobody asked for is billed.
    pub(super) fn sql_estimates_for(&self, tab_id: u64) -> bool {
        self.workspace.tab(tab_id).zip(self.tab_connection_kind(tab_id)).is_some_and(|(tab, kind)| {
            self.driver_capabilities(&tab.connection_id, kind.driver_id()).is_some_and(|capabilities| capabilities.has(Capability::QuerySqlEstimate))
        })
    }

    /// The tab's editor has something new to draw. That is also a blink of its caret, twice a second: only another text, selection
    /// or database begins the pause again. The text is compared too: one that is set, not typed, comes without an event.
    pub(super) fn sql_estimate_editor_notified(&mut self, tab_id: u64, editor: &gpui::Entity<EditorState>, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id) else { return };
        let resting = self.sql_estimates.tabs.get(&tab_id).and_then(|state| state.resting.as_ref());
        let same = resting.is_some_and(|resting| {
            let state = editor.read(cx);
            let text = state.text();
            resting.selection == state.selected_range()
                && resting.database == tab.database
                && resting.text.len() == text.len()
                && (text.len() > MAX_TEXT_BYTES || resting.text == *text)
        });
        if !same {
            self.schedule_sql_estimate(tab_id, cx);
        }
    }

    /// The text, the selection or the database of the tab's editor changed: asks once it rests.
    pub(super) fn schedule_sql_estimate(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let (Some(tab), Some(editor)) = (self.workspace.tab(tab_id), self.query_editors.by_tab.get(&tab_id)) else { return };
        #[cfg(test)]
        let open = self.sql_estimates.injected.is_some() || self.driver_runtime.sessions.contains_key(&tab.connection_id);
        #[cfg(not(test))]
        let open = self.driver_runtime.sessions.contains_key(&tab.connection_id);
        // Lookups only: every other database stops here.
        let estimates = open && self.sql_estimates_for(tab_id);
        if !estimates || !super::assistant::is_sql_editor(tab) {
            self.sql_estimates.remove_tab(tab_id);
            return;
        }
        let resting = {
            let state = editor.read(cx);
            Resting { text: state.text().clone(), selection: state.selected_range(), database: tab.database.clone() }
        };
        let state = self.sql_estimates.tabs.entry(tab_id).or_default();
        state.resting = Some(resting);
        state.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.ask_sql_estimate(tab_id, cx));
        }));
    }

    fn ask_sql_estimate(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let (Some(editor), Some(tab)) = (self.query_editors.by_tab.get(&tab_id), self.workspace.tab(tab_id)) else { return };
        let (connection, database) = (tab.connection_id.clone(), tab.database.clone());
        let script = {
            let state = editor.read(cx);
            (state.text().len() <= MAX_TEXT_BYTES).then(|| state.value().to_string())
        };
        // What Run sends: the selection, the statement at the caret or the whole script, as the setting says.
        let text = script.map(|script| self.sql_in_run_scope(tab_id, script, None, cx)).unwrap_or_default();
        let asked = (text, database);
        let state = self.sql_estimates.tabs.entry(tab_id).or_default();
        if state.asked.as_ref() == Some(&asked) {
            return;
        }
        if state.answer.take().is_some() {
            cx.notify();
        }
        state.asked = None;
        let lex = self.sql_lex(tab_id);
        let statements: Vec<String> = crate::sql_script::statement_ranges(&asked.0, &lex).into_iter().map(|range| asked.0[range].to_owned()).collect();
        if statements.is_empty() || statements.len() > MAX_STATEMENTS {
            return;
        }
        let Some(source) = self.sql_estimate_source(&connection) else { return };
        let database = (!asked.1.is_empty()).then(|| asked.1.clone());
        let job = cx.background_executor().spawn(smol::unblock(move || source.ask(&statements, database)));
        let task = cx.spawn(async move |this, cx| {
            let answer = job.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(state) = this.sql_estimates.tabs.get_mut(&tab_id) {
                    (state.asked, state.answer) = (Some(asked), answer);
                    cx.notify();
                }
            });
        });
        self.sql_estimates.tabs.entry(tab_id).or_default().pending = Some(task);
    }

    fn sql_estimate_source(&mut self, connection: &str) -> Option<Source> {
        #[cfg(test)]
        if let Some(answer) = &self.sql_estimates.injected {
            return Some(Source::Injected(Arc::clone(answer)));
        }
        let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection))?;
        let spec = self.secondary_session_spec_needing(saved, connection, Capability::QuerySqlEstimate, "").ok()?;
        let session = self.sql_estimates.sessions.entry(connection.to_owned()).or_default();
        Some(Source::Driver(Arc::clone(session), Box::new(spec)))
    }

    /// The text whose answer has come (tests read it).
    #[cfg(test)]
    pub(super) fn sql_estimate_asked(&self, tab_id: u64) -> Option<String> {
        self.sql_estimates.tabs.get(&tab_id)?.asked.as_ref().map(|(text, _)| text.clone())
    }

    /// What the status line says the tab's text reads, and whether that is much.
    pub(super) fn sql_estimate_label(&self, tab_id: u64) -> Option<(String, bool)> {
        let estimate = self.sql_estimates.tabs.get(&tab_id)?.answer?;
        Some((estimate.label()?, estimate.bytes >= MUCH_BYTES))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_reads_what_its_statements_read_and_is_as_sure_as_the_least_sure() {
        let one = |bytes, accuracy| Estimate { bytes, accuracy, query: true };
        for (a, b, sum) in [
            (Accuracy::Exact, Accuracy::Exact, Accuracy::Exact),
            (Accuracy::Exact, Accuracy::AtMost, Accuracy::AtMost),
            (Accuracy::AtLeast, Accuracy::Exact, Accuracy::AtLeast),
            (Accuracy::AtLeast, Accuracy::AtMost, Accuracy::About),
        ] {
            assert_eq!(one(1, a).and(one(2, b)), one(3, sum));
        }
        assert_eq!(Estimate { bytes: 0, accuracy: Accuracy::Exact, query: false }.label(), None);
        assert!(one(0, Accuracy::Exact).label().is_some());
    }
}
