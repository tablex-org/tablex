//! The editor's Text tools: what the "Text" menu of the SQL editor and the command palette run on the
//! selection (or the statement, the word, the text, see `sql_text::Scope`), "Locate in Sidebar" for the
//! table under the caret and "Add Snippet from Selection". The functions that do the work are in
//! `crate::sql_text`, `crate::completion` and `crate::snippets`; this file picks the text, applies the
//! answer as one undo step and says what happened.

use super::assistant::is_sql_editor;
use super::completion::{flavor_of, kind_of_tab, navigator_catalog, object_path, sql_editor_for};
use super::*;
use crate::completion::sql_lex::{lex, statement_bounds, Tok};
use crate::completion::{expand_star_at, identifier_at, SqlFlavor, Star};
use crate::sql_text::{self, Scope, TextTool};
use std::borrow::Cow;
use std::ops::Range;

/// An action that runs `TextTool` on the active SQL editor (the menu's rows carry it).
#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = tablex, no_json)]
pub struct RunTextTool(pub TextTool);

impl TextTool {
    /// The key of the tool's name in the locale files.
    fn title_key(self) -> &'static str {
        match self {
            Self::ExpandStar => "editor.text_tool.expand_star.title",
            Self::PasteAsInList => "editor.text_tool.paste_in_list.title",
            Self::LinesToList => "editor.text_tool.lines_to_list.title",
            Self::LinesToQuotedList => "editor.text_tool.lines_to_quoted_list.title",
            Self::ListToLines => "editor.text_tool.list_to_lines.title",
            Self::CycleNaming => "editor.text_tool.cycle_naming.title",
            Self::Upper => "editor.text_tool.upper.title",
            Self::Lower => "editor.text_tool.lower.title",
            Self::Title => "editor.text_tool.title.title",
            Self::KeywordsUpper => "editor.text_tool.keywords_upper.title",
            Self::KeywordsLower => "editor.text_tool.keywords_lower.title",
            Self::CompressToOneLine => "editor.text_tool.compress.title",
            Self::CompressDroppingComments => "editor.text_tool.compress_no_comments.title",
            Self::DeleteEmptyLines => "editor.text_tool.delete_empty_lines.title",
        }
    }

    /// The key of the line that says what the tool does.
    fn detail_key(self) -> &'static str {
        match self {
            Self::ExpandStar => "editor.text_tool.expand_star.detail",
            Self::PasteAsInList => "editor.text_tool.paste_in_list.detail",
            Self::LinesToList => "editor.text_tool.lines_to_list.detail",
            Self::LinesToQuotedList => "editor.text_tool.lines_to_quoted_list.detail",
            Self::ListToLines => "editor.text_tool.list_to_lines.detail",
            Self::CycleNaming => "editor.text_tool.cycle_naming.detail",
            Self::Upper => "editor.text_tool.upper.detail",
            Self::Lower => "editor.text_tool.lower.detail",
            Self::Title => "editor.text_tool.title.detail",
            Self::KeywordsUpper => "editor.text_tool.keywords_upper.detail",
            Self::KeywordsLower => "editor.text_tool.keywords_lower.detail",
            Self::CompressToOneLine => "editor.text_tool.compress.detail",
            Self::CompressDroppingComments => "editor.text_tool.compress_no_comments.detail",
            Self::DeleteEmptyLines => "editor.text_tool.delete_empty_lines.detail",
        }
    }

    /// The name of the tool in `locale` (the palette title; the English one is searchable in every language).
    pub(super) fn title_in(self, locale: &str) -> Cow<'static, str> {
        crate::_rust_i18n_try_translate(locale, self.title_key()).unwrap_or(Cow::Borrowed(self.title_key()))
    }

    /// One line on what it does, for the palette.
    pub(super) fn detail_in(self, locale: &str) -> Cow<'static, str> {
        crate::_rust_i18n_try_translate(locale, self.detail_key()).unwrap_or(Cow::Borrowed(self.detail_key()))
    }

    /// The row of the editor's Text menu, in the language of the interface (made once for each language).
    pub(in crate::app) fn menu_title(self) -> &'static str {
        crate::i18n::lookup_static(self.title_key())
    }
}

/// `range` without the blanks at its ends.
fn trimmed(text: &str, range: Range<usize>) -> Range<usize> {
    let slice = &text[range.clone()];
    let start = range.start + (slice.len() - slice.trim_start().len());
    let end = range.start + slice.trim_end().len();
    start..end.max(start)
}

/// The word of identifier characters around `cursor`.
fn word_range(text: &str, cursor: usize) -> Range<usize> {
    let is_word = |c: char| c == '_' || c.is_alphanumeric();
    let start = text[..cursor].char_indices().rev().take_while(|(_, c)| is_word(*c)).last().map_or(cursor, |(at, _)| at);
    let end = cursor + text[cursor..].char_indices().find(|(_, c)| !is_word(*c)).map_or(text.len() - cursor, |(at, _)| at);
    start..end
}

/// What a tool works on: the selection, else what its scope says. `None`: there is nothing there.
fn target_of(scope: Scope, text: &str, selection: Range<usize>, cursor: usize, flavor: SqlFlavor) -> Option<Range<usize>> {
    if !selection.is_empty() && scope != Scope::Clipboard {
        return Some(selection);
    }
    let range = match scope {
        Scope::Statement => trimmed(text, statement_bounds(text, cursor, flavor)),
        Scope::Word => word_range(text, cursor),
        Scope::All => 0..text.len(),
        Scope::Clipboard => selection,
    };
    (!range.is_empty() || scope == Scope::Clipboard).then_some(range)
}

impl AppRoot {
    // ---- the tools -----------------------------------------------------------------------------

    /// Runs `tool` on the active SQL editor.
    pub(super) fn run_text_tool(&mut self, tool: TextTool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_sql_tab() else { return };
        let Some(editor) = self.query_editors.by_tab.get(&tab_id).cloned() else { return };
        let Some(tab) = self.workspace.tab(tab_id).cloned() else { return };
        let flavor = flavor_of(kind_of_tab(self, &tab));
        let (text, selection, cursor) = {
            let state = editor.read(cx);
            (state.value().to_string(), state.selected_range(), state.cursor())
        };
        let Some(target) = target_of(tool.scope(), &text, selection.clone(), cursor, flavor) else {
            window.push_notification(t!("editor.text_tool_nothing_here"), cx);
            return;
        };
        let mut target = target;
        let replacement = if tool == TextTool::ExpandStar {
            match self.expand_stars(&tab, &text, target.clone()) {
                StarOutcome::Done(range, replacement) => {
                    target = range;
                    Some(replacement)
                }
                StarOutcome::NoStar => {
                    window.push_notification(t!("editor.text_tool_no_star"), cx);
                    return;
                }
                StarOutcome::Loading(end) => {
                    // The columns are asked for by the completion that is also run by hand after a `*`: it loads
                    // them, and puts them in when they arrive.
                    window.push_notification(t!("editor.text_tool_loading_columns"), cx);
                    editor.update(cx, |state, cx| {
                        state.set_selected_range(end..end, cx);
                        state.show_completions(window, cx);
                    });
                    return;
                }
            }
        } else {
            let input = if tool == TextTool::PasteAsInList {
                cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default()
            } else {
                text[target.clone()].to_owned()
            };
            sql_text::apply(tool, &input, flavor)
        };
        let Some(replacement) = replacement else {
            window.push_notification(t!("editor.text_tool_no_change"), cx);
            return;
        };
        let keep_selected = !selection.is_empty() && tool != TextTool::PasteAsInList;
        let end = target.start + replacement.len();
        editor.update(cx, |state, cx| {
            // One undo step; the new text stays selected when there was a selection.
            state.set_selected_range(target.clone(), cx);
            state.replace(replacement, window, cx);
            if keep_selected {
                state.set_selected_range(target.start..end, cx);
            }
        });
    }

    /// `*` of the select lists in `range`, replaced by the columns of the tables of their statement (qualified by the
    /// alias where there are several tables). All or nothing: when a table's columns are not cached the
    /// first such star is where the load is asked for.
    fn expand_stars(&self, tab: &Tab, text: &str, range: Range<usize>) -> StarOutcome {
        let kind = kind_of_tab(self, tab);
        let editor = sql_editor_for(self, tab, kind, false, None);
        let catalog = navigator_catalog(self, tab, kind, false);
        let stars: Vec<usize> = lex(text, range.clone(), editor.flavor)
            .iter()
            .filter(|token| token.kind == Tok::Op && token.text(text) == "*")
            .map(|token| token.end)
            .collect();
        let mut edits: Vec<(Range<usize>, String)> = Vec::new();
        for end in stars {
            match expand_star_at(&editor, text, end, &catalog) {
                Some(Star::Expanded { replace, text }) => edits.push((replace, text)),
                Some(Star::Unknown { end }) => return StarOutcome::Loading(end),
                None => {}
            }
        }
        if edits.is_empty() {
            return StarOutcome::NoStar;
        }
        // A star of a selection that starts inside `t.*` takes the qualifier along.
        let from = edits.iter().map(|(replace, _)| replace.start).min().map_or(range.start, |start| start.min(range.start));
        let mut out = text[from..range.end].to_owned();
        for (replace, columns) in edits.into_iter().rev() {
            out.replace_range(replace.start - from..replace.end - from, &columns);
        }
        StarOutcome::Done(from..range.end, out)
    }

    // ---- locate in the sidebar ---------------------------------------------------------------------

    /// Reveals and selects, in the navigator, the table or view the caret is on (or the table an alias stands for).
    pub(super) fn locate_identifier_in_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_sql_tab() else { return };
        let Some(editor) = self.query_editors.by_tab.get(&tab_id).cloned() else { return };
        let Some(tab) = self.workspace.tab(tab_id).cloned() else { return };
        let (text, cursor) = {
            let state = editor.read(cx);
            (state.value().to_string(), state.cursor())
        };
        let kind = kind_of_tab(self, &tab);
        let named = identifier_at(&sql_editor_for(self, &tab, kind, false, None), &text, cursor);
        let Some(named) = named else {
            window.push_notification(t!("editor.locate_no_name"), cx);
            return;
        };
        if tab.connection_id.is_empty() {
            window.push_notification(t!("sidebar.locate_no_connection"), cx);
            return;
        }
        let path = object_path(self, &tab, named.namespace.as_deref(), &named.name).or_else(|| {
            // Not cached yet: the path down the tree is walked (and loaded) as the sidebar does for a tab's table.
            let schema = named.namespace.clone().or_else(|| tab.schema.clone()).filter(|schema| !schema.is_empty())?;
            (!tab.database.is_empty() && !matches!(kind, Some(ConnectionKind::Mysql | ConnectionKind::Mariadb | ConnectionKind::Clickhouse))).then(|| {
                let connection = tab.connection_id.clone();
                vec![
                    NavigatorNodeId::Connection { connection: connection.clone() },
                    NavigatorNodeId::Database { connection: connection.clone(), database: tab.database.clone() },
                    NavigatorNodeId::Schema { connection: connection.clone(), database: tab.database.clone(), schema: schema.clone() },
                    NavigatorNodeId::ObjectGroup {
                        connection: connection.clone(),
                        database: tab.database.clone(),
                        schema: schema.clone(),
                        group: ObjectGroup::Tables,
                    },
                    NavigatorNodeId::Object { connection, database: tab.database.clone(), schema, object: named.name.clone() },
                ]
            })
        });
        let Some(path) = path else {
            window.push_notification(t!("editor.locate_not_found", name = named.name.clone()).into_owned(), cx);
            return;
        };
        self.shell.sidebar_collapsed = false;
        self.reveal_path_in_sidebar(path, cx);
        if let Some(error) = self.sidebar.locate_error.clone() {
            window.push_notification(error, cx);
        }
        cx.notify();
    }

    // ---- snippets --------------------------------------------------------------------------------

    /// "Add Snippet from Selection": the dialog of a new snippet whose body is the selected text.
    pub(super) fn add_snippet_from_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_sql_tab() else { return };
        let Some(editor) = self.query_editors.by_tab.get(&tab_id).cloned() else { return };
        let selected = {
            let state = editor.read(cx);
            state.value().get(state.selected_range()).unwrap_or_default().to_owned()
        };
        if selected.trim().is_empty() {
            window.push_notification(t!("editor.snippet_select_first"), cx);
            return;
        }
        self.open_snippet_dialog(None, crate::snippets::escape_dollars(&selected), window, cx);
    }

    /// Opens Settings on the Snippets page.
    pub(super) fn open_snippets_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
        self.settings_go_to_page(super::settings_view::Page::Snippets, cx);
    }

    // ---- keywords on Space -------------------------------------------------------------------------

    /// A Space was typed (the edit is that one space): when the word before it is a keyword, it takes the
    /// case of Settings > Editor > Format SQL > Keyword case. Names, strings and comments are left alone
    /// (the lexer tells), and so is a word after a `.`.
    pub(super) fn recase_keyword_before_space(
        &mut self,
        tab_id: u64,
        editor: &gpui::Entity<EditorState>,
        event: &gpui_component::input::InputEditsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::settings::KeywordCase;
        // An edit before the tab's safe point changes what it says about the text after it.
        if let Some(&safe) = self.query_editors.lex_safe.get(&tab_id) {
            if event.edits().iter().any(|(edit, _)| edit.start_byte < safe) {
                self.query_editors.lex_safe.remove(&tab_id);
            }
        }
        let case = self.settings.editor.format_keyword_case;
        if !self.settings.editor.recase_keywords_on_space || case == KeywordCase::Keep {
            return;
        }
        let [(edit, after)] = event.edits() else { return };
        let at = edit.start_byte;
        if edit.old_end_byte != at || edit.new_end_byte != at + 1 || after.slice(at..at + 1) != " " {
            return;
        }
        let Some(tab) = self.workspace.tab(tab_id).filter(|tab| is_sql_editor(tab)) else { return };
        let word_len: usize = after.chars_at(at).reversed().take_while(|c| *c == '_' || c.is_alphanumeric()).map(char::len_utf8).sum();
        if word_len == 0 {
            return;
        }
        let start = at - word_len;
        if start > 0 && after.chars_at(start).reversed().next() == Some('.') {
            return;
        }
        let flavor = flavor_of(kind_of_tab(self, tab));
        let word = after.slice(start..at).to_string();
        let recased = if case == KeywordCase::Upper { word.to_uppercase() } else { word.to_lowercase() };
        if recased == word || !crate::completion::is_keyword(&word, flavor) {
            return;
        }
        // A keyword only where the lexer reads a word: not in a string, a comment or a quoted name. The
        // lexer reads forward only, so it starts at the safe point the last read left (a line start
        // outside every string and comment, the text before it not edited since), else at the top.
        let from = self.query_editors.lex_safe.get(&tab_id).copied().filter(|&safe| safe <= start).unwrap_or(0);
        let since = after.slice(from..at).to_string();
        let (is_word, safe) = sql_text::word_is_code(&since, start - from, flavor);
        let safe = from + safe.unwrap_or(0);
        if safe > 0 {
            self.query_editors.lex_safe.insert(tab_id, safe);
        }
        if !is_word {
            return;
        }
        editor.update(cx, |state, cx| {
            let cursor = state.cursor();
            state.set_selected_range(start..at, cx);
            state.replace(recased, window, cx);
            state.set_selected_range(cursor..cursor, cx);
        });
    }
}

/// What expanding the stars of a text came to.
enum StarOutcome {
    /// The range of the text that was read, and it with every star expanded.
    Done(Range<usize>, String),
    /// No select-star there.
    NoStar,
    /// A table's columns are not cached: the star that ends here waits for them.
    Loading(usize),
}
