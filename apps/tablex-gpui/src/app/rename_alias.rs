//! Rename of the table alias or the CTE under the caret of a SQL editor: a dialog asks for the name, and every place of the statement that
//! means it changes in one undo step. What those places are is `completion::rename`.

use super::assistant::is_sql_editor;
use super::completion::{kind_of_tab, sql_editor_for};
use super::*;
use crate::completion::rename::{rename_at, written, Named, Rename};
use gpui_component::dialog::DialogFooter;

/// What the dialog was opened for.
struct Asked {
    tab_id: u64,
    text: String,
    cursor: usize,
    rename: Rename,
}

impl AppRoot {
    /// "Rename Alias or CTE…": asks for the new name of what the caret is on.
    pub(super) fn open_rename_alias_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((tab_id, tab)) = self.active_sql_tab().and_then(|id| Some((id, self.workspace.tab(id)?.clone()))).filter(|(_, tab)| is_sql_editor(tab)) else { return };
        let Some(editor) = self.query_editors.by_tab.get(&tab_id).cloned() else { return };
        let (text, cursor) = {
            let state = editor.read(cx);
            (state.value().to_string(), state.cursor())
        };
        let Some(rename) = rename_at(&sql_editor_for(self, &tab, kind_of_tab(self, &tab), false, None), &text, cursor) else {
            window.push_notification(t!("editor.rename_nothing_here"), cx);
            return;
        };
        let title = match rename.named {
            Named::Alias => t!("editor.rename_alias_title", name = rename.name),
            Named::Cte => t!("editor.rename_cte_title", name = rename.name),
        }
        .into_owned();
        let places = t!("editor.rename_places", count = rename.places.len()).into_owned();
        let input = cx.new(|cx| gpui_component::input::InputState::new(window, cx).default_value(rename.name.clone()));
        let focus = input.clone();
        let asked = std::rc::Rc::new(Asked { tab_id, text, cursor, rename });
        let root = cx.entity().downgrade();
        // `true` when it is done and the dialog can close.
        let submit = std::rc::Rc::new(move |input: &gpui::Entity<gpui_component::input::InputState>, window: &mut Window, cx: &mut gpui::App| {
            let name = input.read(cx).value().trim().to_owned();
            root.update(cx, |this, cx| this.rename_alias(&asked, &name, window, cx)).unwrap_or(true)
        });
        window.open_dialog(cx, move |dialog, _, _| {
            let (enter, enter_input) = (submit.clone(), input.clone());
            let (save, save_input) = (submit.clone(), input.clone());
            dialog
                .title(title.clone())
                .w(px(380.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(div().debug_selector(|| "rename-alias-name".into()).child(gpui_component::input::Input::new(&input)))
                        .child(div().text_size(px(12.0)).text_color(theme::text_muted()).child(places.clone())),
                )
                .on_ok(move |_, window, cx| enter(&enter_input, window, cx))
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("rename-alias-cancel")
                                .label(t!("common.cancel"))
                                .compact()
                                .ghost()
                                .debug_selector(|| "rename-alias-cancel".into())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("rename-alias-save")
                                .label(t!("app_dialogs.rename"))
                                .compact()
                                .primary()
                                .debug_selector(|| "rename-alias-save".into())
                                .on_click(move |_, window, cx| {
                                    if save(&save_input, window, cx) {
                                        window.close_dialog(cx);
                                    }
                                }),
                        ),
                )
        });
        focus.update(cx, |state, cx| {
            state.focus(window, cx);
            let all = 0..state.value().len();
            state.set_selected_range(all, cx);
        });
    }

    /// `false`: the name cannot be taken, and the notification says why.
    fn rename_alias(&mut self, asked: &Asked, name: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Asked { tab_id, text, cursor, rename } = asked;
        if name == rename.name {
            return true;
        }
        if name.is_empty() {
            window.push_notification(t!("editor.rename_empty"), cx);
            return false;
        }
        if rename.is_taken(name) {
            window.push_notification(t!("editor.rename_taken", name = name).into_owned(), cx);
            return false;
        }
        let (Some(tab), Some(editor)) = (self.workspace.tab(*tab_id).cloned(), self.query_editors.by_tab.get(tab_id).cloned()) else { return true };
        if editor.read(cx).value().as_ref() != text.as_str() {
            window.push_notification(t!("editor.rename_text_changed"), cx);
            return true;
        }
        let new = written(&sql_editor_for(self, &tab, kind_of_tab(self, &tab), false, None), name);
        let (Some(first), Some(last)) = (rename.places.first(), rename.places.last()) else { return true };
        let whole = first.start..last.end;
        // The caret stays on the name it was on.
        let (mut replaced, mut at, mut caret) = (String::with_capacity(whole.len()), whole.start, *cursor);
        for place in &rename.places {
            replaced.push_str(&text[at..place.start]);
            replaced.push_str(&new);
            if place.start <= *cursor {
                caret = whole.start + replaced.len();
            }
            at = place.end;
        }
        editor.update(cx, |state, cx| {
            // One undo step.
            state.set_selected_range(whole, cx);
            state.replace(replaced, window, cx);
            state.set_selected_range(caret..caret, cx);
            state.focus(window, cx);
        });
        true
    }
}
