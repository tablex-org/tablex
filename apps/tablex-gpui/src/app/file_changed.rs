//! A `.sql` file that changed on disk while a tab is bound to it.
//!
//! No polling and no watcher thread. Activating the window marks every file tab stale (a flag); a stale tab
//! is checked the next time it is drawn, so only the tabs on screen are touched, and a hidden one when you
//! switch to it. A restored tab starts stale too. A check is one `stat` off the UI thread (`sql_file::check`);
//! the file is read only when its modification time or size moved, and compared with the text the tab last
//! read or wrote. Saving checks again first, because the check may be old by then.
//!
//! A tab without edits is reloaded without a question (with a notification); a tab with edits gets a banner
//! above the editor (Reload, Keep Mine, Compare), and a save onto a changed file asks (Overwrite, Compare,
//! Cancel). A deleted or moved file gets a banner too (Save recreates it, Close).

use super::sql_editor::{file_name, AfterSave};
use super::*;
use crate::sql_file::{self, DiskState, DiskStamp};
use gpui::Subscription;
use std::path::{Path, PathBuf};

/// What the banner of a file tab says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FileChange {
    /// The file holds other text than the tab last read, and the tab has edits of its own.
    Changed { disk: Arc<str>, stamp: DiskStamp },
    /// Deleted or moved.
    Missing,
    /// Changed, but it cannot be loaded: too large, not UTF-8, unreadable.
    Unreadable { message: String, stamp: Option<DiskStamp> },
}

#[derive(Default)]
pub(super) struct FileChanges {
    pub(super) banners: HashMap<u64, FileChange>,
    /// The check each tab has running; a newer one replaces (and so stops) it.
    checks: HashMap<u64, Task<()>>,
    /// The window's activation, watched once the first file tab is drawn.
    watch: Option<Subscription>,
}

impl FileChanges {
    pub(super) fn tab_removed(&mut self, tab_id: u64) {
        self.banners.remove(&tab_id);
        self.checks.remove(&tab_id);
    }

    /// The tab was saved: what the banner said no longer holds.
    pub(super) fn forget_banner(&mut self, tab_id: u64) {
        self.banners.remove(&tab_id);
    }
}

impl AppRoot {
    /// Called as a tab is drawn: a file tab starts watching the window's activation, and a stale one is checked.
    pub(super) fn file_tab_drawn(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(stale) = self.workspace.tab(tab_id).and_then(|tab| tab.file.as_ref()).map(|file| file.stale) else {
            return;
        };
        if self.file_changes.watch.is_none() {
            self.file_changes.watch = Some(cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.mark_files_stale(cx);
                }
            }));
        }
        if stale {
            self.check_file_on_disk(tab_id, window, cx);
        }
    }

    /// The window came to the front: every file tab is to be looked at when it is next drawn.
    pub(super) fn mark_files_stale(&mut self, cx: &mut Context<Self>) {
        let bound: Vec<u64> = self.workspace.tabs().iter().filter(|tab| tab.file.is_some()).map(|tab| tab.id).collect();
        if bound.is_empty() {
            return;
        }
        for id in bound {
            if let Some(file) = self.workspace.tab_mut(id).and_then(|tab| tab.file.as_mut()) {
                file.stale = true;
            }
        }
        cx.notify();
    }

    fn check_file_on_disk(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.workspace.tab_mut(tab_id).and_then(|tab| tab.file.as_mut()) else {
            return;
        };
        file.stale = false;
        let (path, stamp, saved) = (file.path.clone(), file.stamp, file.saved.clone());
        let (check_path, check_saved) = (path.clone(), saved.clone());
        let job = cx
            .background_executor()
            .spawn(async move { smol::unblock(move || sql_file::check(&check_path, stamp, &check_saved)).await });
        let task = cx.spawn_in(window, async move |this, cx| {
            let state = job.await;
            let _ = this.update_in(cx, |this, window, cx| this.file_checked(tab_id, &path, &saved, state, window, cx));
        });
        self.file_changes.checks.insert(tab_id, task);
    }

    /// The answer of a check. It is dropped when the tab was saved, rebound or closed meanwhile (the next
    /// activation checks again).
    fn file_checked(&mut self, tab_id: u64, path: &Path, asked: &Arc<str>, state: DiskState, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        if !tab.file.as_ref().is_some_and(|file| file.path == path && Arc::ptr_eq(&file.saved, asked)) {
            return;
        }
        let dirty = tab.has_unsaved_file();
        let change = match state {
            DiskState::Same => None,
            DiskState::Touched(stamp) => {
                self.set_file_stamp(tab_id, Some(stamp));
                None
            }
            DiskState::Changed(text, stamp) if !dirty => {
                self.reload_file(tab_id, Arc::from(text), Some(stamp), window, cx);
                window.push_notification(t!("editor.reloaded", file = file_name(path)).into_owned(), cx);
                None
            }
            DiskState::Changed(text, stamp) => Some(FileChange::Changed { disk: Arc::from(text), stamp }),
            DiskState::Missing => Some(FileChange::Missing),
            DiskState::Unreadable(error, stamp) => Some(FileChange::Unreadable { message: error.to_string(), stamp }),
        };
        if self.file_changes.banners.get(&tab_id) != change.as_ref() {
            match change {
                Some(change) => self.file_changes.banners.insert(tab_id, change),
                None => self.file_changes.banners.remove(&tab_id),
            };
            cx.notify();
        }
    }

    fn set_file_stamp(&mut self, tab_id: u64, stamp: Option<DiskStamp>) {
        if let Some(file) = self.workspace.tab_mut(tab_id).and_then(|tab| tab.file.as_mut()) {
            file.stamp = stamp;
        }
    }

    /// Puts the disk's `text` in the tab as what it last read. The editor takes it as one edit (Undo brings the
    /// old text back) and the caret keeps its offset, moved back into the text when that is shorter.
    fn reload_file(&mut self, tab_id: u64, text: Arc<str>, stamp: Option<DiskStamp>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.query_editors.by_tab.get(&tab_id).cloned() {
            let shown = text.to_string();
            editor.update(cx, |state, cx| {
                let cursor = state.cursor();
                let end = state.value().len();
                state.set_selected_range(0..end, cx);
                state.replace(shown, window, cx);
                let mut at = cursor.min(text.len());
                while !text.is_char_boundary(at) {
                    at -= 1;
                }
                state.set_selected_range(at..at, cx);
            });
        }
        if let Some(tab) = self.workspace.tab_mut(tab_id) {
            tab.sql = text.to_string();
            if let Some(file) = tab.file.as_mut() {
                file.saved = text;
                file.stamp = stamp;
            }
        }
        self.file_changes.banners.remove(&tab_id);
        cx.notify();
    }

    /// Reload: the disk's text replaces the editor's.
    fn reload_changed_file(&mut self, tab_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(FileChange::Changed { disk, stamp }) = self.file_changes.banners.get(&tab_id).cloned() {
            self.reload_file(tab_id, disk, Some(stamp), window, cx);
        }
    }

    /// Keep Mine: the disk's state is taken as seen, so a save does not ask about it again.
    fn keep_my_file(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let seen = match self.file_changes.banners.remove(&tab_id) {
            Some(FileChange::Changed { stamp, .. }) => Some(stamp),
            Some(FileChange::Unreadable { stamp, .. }) => stamp,
            _ => None,
        };
        if seen.is_some() {
            self.set_file_stamp(tab_id, seen);
        }
        cx.notify();
    }

    /// Compare: a read-only diff tab, the disk's text against the editor's.
    fn compare_with_disk(&mut self, tab_id: u64, disk: &str, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id) else {
            return;
        };
        let Some(path) = tab.file.as_ref().map(|file| file.path.clone()) else {
            return;
        };
        let name = file_name(&path);
        let connection = tab.connection_id.clone();
        let editor = match self.query_editors.by_tab.get(&tab_id) {
            Some(editor) => editor.read(cx).value().to_string(),
            None => tab.sql.clone(),
        };
        let title = t!("editor.compare_title", file = name).into_owned();
        let (disk_label, editor_label) = (t!("editor.compare_disk", file = name), t!("editor.compare_editor", file = name));
        self.open_text_compare(&connection, &title, (disk.to_owned(), &disk_label), (editor, &editor_label), cx);
    }

    /// The banner above the editor of a file tab whose file changed or went away.
    pub(super) fn render_file_banner(&self, tab_id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let change = self.file_changes.banners.get(&tab_id)?;
        let name = file_name(&self.workspace.tab(tab_id)?.file.as_ref()?.path);
        let button = |id: &'static str, label: std::borrow::Cow<'static, str>| {
            Button::new((id, tab_id)).debug_selector(move || id.into()).label(label).compact().ghost()
        };
        let mut actions = div().flex().items_center().gap(px(4.0)).flex_shrink_0();
        let text = match change {
            FileChange::Changed { disk, .. } => {
                let disk = disk.clone();
                actions = actions
                    .child(button("file-changed-reload", t!("editor.reload")).on_click(cx.listener(move |this, _, window, cx| this.reload_changed_file(tab_id, window, cx))))
                    .child(button("file-changed-keep", t!("editor.keep_mine")).on_click(cx.listener(move |this, _, _, cx| this.keep_my_file(tab_id, cx))))
                    .child(button("file-changed-compare", t!("editor.compare")).on_click(cx.listener(move |this, _, _, cx| this.compare_with_disk(tab_id, &disk, cx))));
                t!("editor.file_changed_on_disk", file = name).into_owned()
            }
            FileChange::Unreadable { message, stamp } => {
                actions = actions
                    .child(button("file-changed-reload", t!("editor.reload")).disabled(true))
                    .child(button("file-changed-keep", t!("editor.keep_mine")).disabled(stamp.is_none()).on_click(cx.listener(move |this, _, _, cx| this.keep_my_file(tab_id, cx))));
                message.clone()
            }
            FileChange::Missing => {
                actions = actions
                    .child(button("file-changed-save", t!("editor.save")).on_click(cx.listener(move |this, _, window, cx| this.save_sql_file(tab_id, AfterSave::Nothing, window, cx))))
                    .child(button("file-changed-close", t!("common.close")).on_click(cx.listener(move |this, _, window, cx| this.close_tabs_confirmed(vec![tab_id], None, window, cx))));
                t!("editor.file_missing", file = name).into_owned()
            }
        };
        Some(
            div()
                .debug_selector(|| "file-changed-banner".into())
                .flex_shrink_0()
                .h(px(32.0))
                .px(px(12.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .bg(theme::chrome())
                .border_b_1()
                .border_color(theme::border())
                .text_size(px(12.0))
                .text_color(theme::text_muted())
                .child(Icon::empty().path("icons/triangle-alert.svg").size(px(13.0)).text_color(theme::warning()))
                .child(div().debug_selector(|| "file-changed-text".into()).flex_1().min_w_0().truncate().child(text))
                .child(actions)
                .into_any_element(),
        )
    }

    /// "The file changed on disk": a save found the file other than the tab last saw it. Overwrite writes anyway;
    /// Cancel is the default (Enter and Escape keep things as they are) and Compare opens the diff and saves nothing.
    pub(super) fn open_save_conflict_dialog(&mut self, tab_id: u64, path: PathBuf, after: AfterSave, disk: Option<Arc<str>>, window: &mut Window, cx: &mut Context<Self>) {
        let root = cx.entity().downgrade();
        let name = file_name(&path);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let (root_overwrite, root_compare) = (root.clone(), root.clone());
            let (path, disk) = (path.clone(), disk.clone());
            dialog
                .width(px(460.0))
                .title(t!("editor.save_conflict_title").into_owned())
                .child(
                    div()
                        .debug_selector(|| "save-conflict-body".into())
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(t!("editor.file_changed_on_disk", file = name).into_owned())
                        .child(t!("editor.save_conflict_body")),
                )
                .confirm()
                .footer(
                    gpui_component::dialog::DialogFooter::new()
                        .child(
                            div()
                                .debug_selector(|| "save-conflict-cancel".into())
                                .child(gpui_component::dialog::DialogClose::new().trigger(|button| button.label(t!("common.cancel")).primary())),
                        )
                        .children(disk.map(|disk| {
                            div().debug_selector(|| "save-conflict-compare".into()).child(Button::new("save-conflict-compare").label(t!("editor.compare")).on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                let _ = root_compare.update(cx, |this, cx| this.compare_with_disk(tab_id, &disk, cx));
                            }))
                        }))
                        .child(div().debug_selector(|| "save-conflict-overwrite".into()).child(
                            Button::new("save-conflict-overwrite").label(t!("editor.overwrite")).danger().on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                let path = path.clone();
                                let _ = root_overwrite.update(cx, |this, cx| this.write_sql_file(tab_id, path, after, true, window, cx));
                            }),
                        )),
                )
                // Enter is the dialog's confirm action: here it keeps the file as it is, like Cancel.
                .on_ok(|_, _, _| true)
        });
    }
}
