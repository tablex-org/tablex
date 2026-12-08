//! `get_agent_settings` and `update_agent_settings`: an agent reads, and with the user's approval
//! changes, how tablex asks about agent changes ("don't ask me anything for any query on testing").
//!
//! **The app owns `settings.json`, the sidebar file and the saved connections: this module never
//! writes them.** A change goes to the running app on its channel as a signed question
//! ([`ApprovalAsk::settings`]); the app works out for itself what changes and whether any of it
//! **loosens** protection (fewer questions, more access, a production database removed, a longer wait,
//! asking only in the client). What only tightens it applies at once. What loosens is put to the user
//! in the app, as a before → after list, and nowhere else: never through the MCP client, whatever
//! "Ask for agent approvals in" says (a client can answer its own questions). A mixed call is a
//! loosening one, and one call is one question. An app that is not running, a decline, a question
//! nobody answers within the wait limit: refused, and nothing changes.
//!
//! What this module does is validate the request exactly as the app's controls do (so a mistake is
//! told at once, with the names there are), refuse early when the app cannot be asked, and read the
//! answer. The app's own check is the one that counts.

use std::path::Path;
use std::time::Instant;

use engine_agent::tools::{UpdateAgentSettingsRequest, UpdateAgentSettingsResult};
use engine_agent::{AgentError, CancelToken};
use engine_connect::agent_settings::{assess, Change, State};
use engine_connect::app_channel::{new_request_id, AppClient, ApprovalAsk, ClientError, SETTINGS_TITLE};

use crate::approver::{refusal, REASON_APP_NOT_RUNNING_FOR_SETTINGS};

/// `get_agent_settings`.
pub fn read(settings: Option<&Path>) -> Result<serde_json::Value, AgentError> {
    State::read(settings)
        .map(|state| state.describe())
        .map_err(|error| AgentError::invalid(format!("the tablex settings could not be read: {error}")))
}

/// The request as the list of changes the channel carries.
pub fn changes_of(request: &UpdateAgentSettingsRequest) -> Vec<Change> {
    let mut changes = Vec::new();
    if let Some(global) = &request.global {
        if let Some(level) = &global.level {
            changes.push(Change::GlobalLevel { level: level.clone() });
        }
        if let Some(route) = &global.ask_in {
            changes.push(Change::AskIn { route: route.clone() });
        }
        if let Some(minutes) = global.approval_wait_minutes {
            changes.push(Change::ApprovalWait { minutes });
        }
    }
    for ty in &request.connection_types {
        if let Some(level) = &ty.level {
            changes.push(Change::TypeLevel { target: ty.connection_type.clone(), level: level.clone() });
        }
        if let Some(access) = &ty.agent_access {
            changes.push(Change::TypeAccess { target: ty.connection_type.clone(), access: access.clone() });
        }
    }
    for folder in &request.folders {
        if let Some(level) = &folder.level {
            changes.push(Change::FolderLevel { target: folder.folder.clone(), level: level.clone() });
        }
    }
    for connection in &request.connections {
        if let Some(level) = &connection.level {
            changes.push(Change::ConnectionLevel { target: connection.connection.clone(), level: level.clone() });
        }
        if let Some(access) = &connection.agent_access {
            changes.push(Change::ConnectionAccess { target: connection.connection.clone(), access: access.clone() });
        }
        if let Some(databases) = &connection.production_databases {
            changes.push(Change::ProductionDatabases {
                target: connection.connection.clone(),
                databases: databases.clone(),
            });
        }
    }
    changes
}

/// What the agent is told when the app cannot take the question.
fn app_refusal(error: &ClientError) -> AgentError {
    let why = match error {
        ClientError::NotRunning => "the tablex app is not running".to_owned(),
        other => format!("the tablex app could not be asked ({other})"),
    };
    AgentError::WriteRefused(refusal(&format!("{REASON_APP_NOT_RUNNING_FOR_SETTINGS}: {why}")))
}

/// `update_agent_settings`. `wait` is the user's "Longest wait for an approval".
pub fn update(
    settings: Option<&Path>,
    app: Option<&AppClient>,
    request: &UpdateAgentSettingsRequest,
    cancel: &CancelToken,
) -> Result<(UpdateAgentSettingsResult, String), AgentError> {
    let changes = changes_of(request);
    if changes.is_empty() {
        return Err(AgentError::invalid(
            "nothing to change: give `global`, `connection_types`, `folders` or `connections` with the values to set; get_agent_settings shows the names there are",
        ));
    }
    let before = State::read(settings)
        .map_err(|error| AgentError::invalid(format!("the tablex settings could not be read, so nothing was changed: {error}")))?;
    let (after, _) = before.plan(&changes).map_err(AgentError::invalid)?;
    let assessment = assess(&before, &after);
    let lines: Vec<String> = assessment.lines.iter().map(|line| line.english()).collect();
    if lines.is_empty() {
        return Ok((
            UpdateAgentSettingsResult { status: "unchanged".into(), approved_by_user: false, changes: Vec::new() },
            "unchanged: the settings already say this".to_owned(),
        ));
    }
    // The app applies the change, so there has to be one. (Nothing is written from here.)
    let client = app.ok_or_else(|| app_refusal(&ClientError::NotRunning))?;
    client.reachable().map_err(|error| app_refusal(&error))?;
    let json = serde_json::to_string(&changes).map_err(|error| AgentError::invalid(error.to_string()))?;
    let ask = ApprovalAsk {
        id: new_request_id(),
        title: SETTINGS_TITLE.to_owned(),
        click_only: assessment.loosens,
        notes: vec![if assessment.loosens {
            "This loosens protection, so it needs your approval.".to_owned()
        } else {
            "This only makes tablex ask more or allow less.".to_owned()
        }],
        statements: lines.clone(),
        settings: Some(json),
        ..ApprovalAsk::default()
    };
    // The user's "Longest wait for an approval" applies, as to every question.
    let limit = engine_connect::profile::read_approval_wait(settings);
    let started = Instant::now();
    let gave_up = || cancel.is_cancelled() || limit.is_some_and(|limit| started.elapsed() > limit);
    match client.ask_with_note(&ask, &gave_up) {
        Ok((true, note)) => {
            let how = note.unwrap_or_else(|| if assessment.loosens { "approved".into() } else { "tightened".into() });
            let by_user = how == "approved";
            Ok((
                UpdateAgentSettingsResult { status: "applied".into(), approved_by_user: by_user, changes: lines },
                if by_user { "approved in the tablex app".to_owned() } else { format!("auto ({how})") },
            ))
        }
        Ok((false, _)) => Err(AgentError::WriteRefused(
            "the user declined the change of the settings in the tablex app, so nothing changed; do not retry it or reword it to get around it, tell the user".into(),
        )),
        Err(ClientError::Cancelled) if !cancel.is_cancelled() => Err(AgentError::WriteRefused(
            "nobody answered the question in the tablex app within the user's longest wait for an approval, so it was withdrawn and nothing changed; ask the user to answer it in tablex and send the call again".into(),
        )),
        Err(ClientError::Cancelled) => Err(AgentError::Cancelled),
        Err(ClientError::Refused(reason)) => Err(AgentError::WriteRefused(refusal(&format!("tablex did not apply it: {reason}")))),
        Err(error) => Err(app_refusal(&error)),
    }
}
