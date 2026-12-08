//! An agent's request to change the settings that say how it is asked (`update_agent_settings` of
//! `tablex-mcp`), done by the app, which owns `settings.json`, the sidebar file and the saved
//! connections. It arrives as an approval question whose `settings` is a list of
//! `engine_connect::agent_settings::Change` (see `approval_dialog` for the card itself).
//!
//! **The app decides, not the sender.** It works out from its own state what the change would be and
//! whether anything in it loosens protection (fewer questions, more access, a production database
//! removed, a longer wait, asking only in the client). What only tightens is applied at once, with no
//! card. What loosens is shown to the user as a before → after list and applied only when they click
//! Approve; nothing is written before. Either way the file is written here and the Settings page,
//! the sidebar and the connection list follow at once.

use super::*;
use engine_connect::agent_settings::{assess, Change, Line, Resolved, State};
use engine_connect::app_channel::{ApprovalAsk, Reply};
use std::sync::mpsc::Sender;
use engine_connect::profile::{ApprovalLevel, ApprovalRoute, Overrides, AGENT_ACCESS, AGENT_CHANGES, AGENT_PRODUCTION_DATABASES};
use engine_connect::sidebar_groups::{Folder, Layout};

/// One difference in the user's language: "Connection type Test: Ask before agent changes: Default →
/// Never".
pub(super) fn line_text(line: &Line) -> String {
    let value = |text: &str| -> String {
        match line.kind {
            "global_level" | "type_level" | "folder_level" | "connection_level" => {
                crate::agent_changes::level_label(ApprovalLevel::from_id(text)).into_owned()
            }
            "ask_in" => crate::i18n::lookup_or(
                &format!("settings.item.ai.approvals_in.options.{text}"),
                ApprovalRoute::from_id(text).map_or("", |route| route.id()),
            )
            .into_owned(),
            "approval_wait" => match text {
                "0" => crate::i18n::lookup("settings.item.ai.approval_wait_minutes.options.none").into_owned(),
                minutes => crate::i18n::lookup_or(&format!("settings.item.ai.approval_wait_minutes.options.{minutes}"), minutes)
                    .into_owned(),
            },
            "type_access" | "connection_access" => match text {
                "default" => t!("agent_changes.default").into_owned(),
                id => crate::i18n::lookup_or(&format!("settings.item.ai.agent_access.options.{id}"), id).into_owned(),
            },
            _ => match text {
                "none" => t!("agent_settings.none").into_owned(),
                names => names.to_owned(),
            },
        }
    };
    let (target, before, after) = (line.target.as_str(), value(&line.before), value(&line.after));
    match line.kind {
        "global_level" => t!("agent_settings.line.global_level", before = before, after = after),
        "ask_in" => t!("agent_settings.line.ask_in", before = before, after = after),
        "approval_wait" => t!("agent_settings.line.approval_wait", before = before, after = after),
        "type_level" => t!("agent_settings.line.type_level", target = target, before = before, after = after),
        "type_access" => t!("agent_settings.line.type_access", target = target, before = before, after = after),
        "folder_level" => t!("agent_settings.line.folder_level", target = target, before = before, after = after),
        "connection_level" => t!("agent_settings.line.connection_level", target = target, before = before, after = after),
        "connection_access" => t!("agent_settings.line.connection_access", target = target, before = before, after = after),
        _ => t!("agent_settings.line.production_databases", target = target, before = before, after = after),
    }
    .into_owned()
}

fn wait_of(minutes: Option<u32>) -> crate::settings::ApprovalWait {
    use crate::settings::ApprovalWait;
    match minutes {
        None => ApprovalWait::NoLimit,
        Some(5) => ApprovalWait::Five,
        Some(15) => ApprovalWait::Fifteen,
        Some(30) => ApprovalWait::Thirty,
        Some(_) => ApprovalWait::Ten,
    }
}

impl AppRoot {
    /// The agent settings as the app holds them now.
    pub(super) fn agent_settings_state(&self) -> State {
        let preferences = self.navigator.preferences();
        let layout = Layout {
            folders: preferences
                .groups
                .iter()
                .map(|group| Folder {
                    id: group.id.clone(),
                    name: group.name.clone(),
                    parent: group.parent.clone(),
                    level: group.agent_changes.clone(),
                })
                .collect(),
            placements: preferences
                .connections
                .iter()
                .filter_map(|display| Some((display.id.to_ascii_lowercase(), display.group.clone()?)))
                .collect(),
        };
        let records: Vec<(String, String, String, String)> = engine_storage::connection::list_connections()
            .unwrap_or_default()
            .into_iter()
            .map(|record| (record.id, record.name, record.connection_type, record.overrides_json))
            .collect();
        let ai = &self.settings.ai;
        let wait = engine_connect::profile::approval_wait_minutes(ai.approval_wait_minutes.as_ref());
        State::new(
            ai.agent_changes_level(),
            ai.approval_route(),
            wait,
            ai.agent_access,
            self.settings.connection_types.clone(),
            layout,
            &records,
        )
    }

    /// Takes an agent's request to change the settings (an approval question with `settings`).
    pub(super) fn enqueue_settings_change(&mut self, mut ask: ApprovalAsk, reply: Sender<Reply>, cx: &mut Context<Self>) {
        let refuse = |text: &str| {
            let _ = reply.send(Reply::error(text));
        };
        let changes: Vec<Change> = match serde_json::from_str(ask.settings.as_deref().unwrap_or_default()) {
            Ok(changes) => changes,
            Err(error) => return refuse(&format!("tablex did not understand the change of the settings: {error}")),
        };
        let before = self.agent_settings_state();
        let (after, resolved) = match before.plan(&changes) {
            Ok(planned) => planned,
            Err(error) => return refuse(&error),
        };
        let assessment = assess(&before, &after);
        let answer = |note: &str| Reply { note: Some(note.to_owned()), ..Reply::approval(true) };
        if assessment.lines.is_empty() {
            let _ = reply.send(answer("unchanged"));
            return;
        }
        if !assessment.loosens {
            // Only asks more or allows less: nothing the user would want to refuse.
            match self.apply_agent_settings(&resolved, cx) {
                Ok(()) => {
                    let _ = reply.send(answer("tightened"));
                }
                Err(error) => refuse(&error),
            }
            return;
        }
        // What is shown is what the app worked out, in the user's language: not what the sender wrote.
        ask.title = t!("agent_settings.title").into_owned();
        ask.notes = vec![t!("agent_settings.loosens").into_owned()];
        ask.statements = assessment.lines.iter().map(line_text).collect();
        ask.click_only = true;
        ask.danger = None;
        self.enqueue_settings_question(ask, reply, resolved, cx);
    }

    /// Applies what an agent asked and the app accepted, and saves it where each part lives: the
    /// settings file (written now, so `tablex-mcp` sees it at once), the sidebar file, the saved
    /// connections. Parts are applied in that order; the first that fails stops the rest.
    pub(super) fn apply_agent_settings(&mut self, resolved: &[Resolved], cx: &mut Context<Self>) -> Result<(), String> {
        let is_setting = |change: &Resolved| {
            matches!(
                change,
                Resolved::GlobalLevel(_)
                    | Resolved::AskIn(_)
                    | Resolved::ApprovalWait(_)
                    | Resolved::TypeLevel { .. }
                    | Resolved::TypeAccess { .. }
            )
        };
        if resolved.iter().any(is_setting) {
            let mut new = (**self.settings).clone();
            for change in resolved.iter().filter(|change| is_setting(change)) {
                match change {
                    Resolved::GlobalLevel(level) => new.ai.set_agent_changes_level(*level),
                    Resolved::AskIn(route) => new.ai.set_approval_route_only(*route),
                    Resolved::ApprovalWait(minutes) => new.ai.set_approval_wait(wait_of(*minutes)),
                    Resolved::TypeLevel { id, level } => {
                        if let Some(ty) = new.connection_types.iter_mut().find(|ty| ty.id == *id) {
                            ty.agent_changes = level.map(|level| level.id().to_owned());
                        }
                    }
                    Resolved::TypeAccess { id, access } => {
                        if let Some(ty) = new.connection_types.iter_mut().find(|ty| ty.id == *id) {
                            ty.agent_access = *access;
                        }
                    }
                    _ => {}
                }
            }
            self.apply_settings(new, None, cx);
            self.flush_settings_now(cx);
        }
        for change in resolved {
            if let Resolved::FolderLevel { id, level } = change {
                self.set_sidebar_group_agent_changes(id, *level, cx)?;
            }
        }
        let mut connections: Vec<&str> = Vec::new();
        for change in resolved {
            if let Resolved::ConnectionLevel { id, .. } | Resolved::ConnectionAccess { id, .. } | Resolved::ProductionDatabases { id, .. } = change {
                if !connections.contains(&id.as_str()) {
                    connections.push(id);
                }
            }
        }
        if !connections.is_empty() {
            let records = engine_storage::connection::list_connections().map_err(|error| format!("the saved connections could not be read: {error}"))?;
            for id in &connections {
                let mut record = records
                    .iter()
                    .find(|record| engine_connect::records::display_connection_id(&record.id) == *id)
                    .cloned()
                    .ok_or_else(|| format!("the connection `{id}` is no longer saved"))?;
                let mut overrides = Overrides::from_json(&record.overrides_json);
                for change in resolved {
                    match change {
                        Resolved::ConnectionLevel { id: target, level } if target == id => match level {
                            Some(level) => overrides.set(AGENT_CHANGES, engine_connect::profile::OverrideValue::Text(level.id().into())),
                            None => overrides.clear(AGENT_CHANGES),
                        },
                        Resolved::ConnectionAccess { id: target, access } if target == id => match access {
                            Some(access) => overrides.set(AGENT_ACCESS, engine_connect::profile::OverrideValue::Text(access.id().into())),
                            None => overrides.clear(AGENT_ACCESS),
                        },
                        Resolved::ProductionDatabases { id: target, names } if target == id => {
                            if names.is_empty() {
                                overrides.clear(AGENT_PRODUCTION_DATABASES);
                            } else {
                                overrides.set(AGENT_PRODUCTION_DATABASES, engine_connect::profile::OverrideValue::Text(names.join(", ")));
                            }
                        }
                        _ => {}
                    }
                }
                record.overrides_json = overrides.to_json();
                engine_storage::connection::upsert_connection(&record).map_err(|error| format!("the connection could not be saved: {error}"))?;
                // What the assistant holds open under the old setting is closed.
                self.revoke_agent_access(id);
            }
            self.refresh_saved_connections(cx);
        }
        Ok(())
    }

    /// Writes the settings file now, not after the debounce: `tablex-mcp` reads it for each call.
    fn flush_settings_now(&mut self, cx: &mut Context<Self>) {
        if self.settings_ui.path.is_none() {
            return;
        }
        match self.flush_settings_blocking() {
            Ok(()) => self.settings_ui.pending = None,
            Err(error) => self.settings_save_failed(&error, cx),
        }
    }
}
