//! A run that took long and ended while no window of tablex is in front: the operating system's notification says so, and a click on it
//! brings the tab up. Every way a tab runs something ends here ([`AppRoot::note_run_ended`]): a statement, a command, a find or an
//! aggregation, a script, a run over several targets, and the jobs with a tab of their own (SQL files, imports, transfers, backups,
//! test data). A run the user cancelled says nothing, and neither does a run of a window that is in front.

use super::AppRoot;
use gpui::{App, Context, SharedString, SystemNotification, SystemNotificationResponse};
use std::time::Duration;

/// What Windows and Linux know the app by in their notification center.
const APP_IDENTITY: (&str, &str) = ("org.tablex.TableX", "tablex");
const TAG_PREFIX: &str = "run-";

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunEnd {
    /// `rows`: what it returned, when that is worth telling.
    Done { rows: Option<u64> },
    Failed,
    Cancelled,
}

impl RunEnd {
    pub(super) fn of(failed: bool) -> Self {
        if failed { Self::Failed } else { Self::Done { rows: None } }
    }
}

/// Called once, before the first window opens.
pub(super) fn init(cx: &mut App) {
    cx.set_app_identity(APP_IDENTITY.0, APP_IDENTITY.1);
}

impl AppRoot {
    /// A click on a notification brings the window and the tab of the run up.
    pub(super) fn listen_for_run_notices(&self, cx: &mut Context<Self>) {
        let root = cx.weak_entity();
        cx.on_system_notification_response(move |response: SystemNotificationResponse, cx| {
            let Some(tab_id) = response.tag.strip_prefix(TAG_PREFIX).and_then(|id| id.parse::<u64>().ok()) else { return };
            cx.activate(true);
            let _ = root.update(cx, |this, cx| {
                this.activate_tab_ui(tab_id, cx);
                this.with_ui_window(cx, |window, _| window.activate_window());
            });
        });
    }

    /// The run of `tab_id` that took `took` is over.
    pub(super) fn note_run_ended(&self, tab_id: u64, took: Duration, end: RunEnd, cx: &mut Context<Self>) {
        let after = self.settings.query.notify_after_secs;
        if after == 0 || took < Duration::from_secs(after.into()) || end == RunEnd::Cancelled || cx.active_window().is_some() {
            return;
        }
        let Some(tab) = self.workspace.tab(tab_id) else { return };
        let took = crate::transaction::elapsed_label(took);
        // The title of the tab and nothing of the statement or the error: a notification also shows on a locked screen.
        let body = match end {
            RunEnd::Failed => t!("editor.run_notice_failed", took = took),
            RunEnd::Done { rows: Some(rows) } => t!("editor.run_notice_done_rows", took = took, rows = super::quick_facts::grouped(rows)),
            _ => t!("editor.run_notice_done", took = took),
        };
        cx.show_system_notification(SystemNotification {
            tag: SharedString::from(format!("{TAG_PREFIX}{tab_id}")),
            title: SharedString::from(tab.title.clone()),
            body: SharedString::from(body.into_owned()),
            actions: Vec::new(),
        });
    }
}
