// An agent's change of the settings that say how it is asked (`update_agent_settings` of tablex-mcp),
// as the app takes it: the app works out for itself what changes and whether anything loosens
// protection. What only tightens is applied at once, with no card. What loosens is shown as a
// before -> after list in the approval dialog and applied only on a click on Approve; Decline
// changes nothing. Either way the settings file, the open Settings page, the sidebar file and the
// saved connections follow. Nothing here is trusted from the sender: the question carries only the
// list of changes.

type SettingsChange = engine_connect::agent_settings::Change;
use engine_connect::app_channel::SETTINGS_TITLE;

fn agent_settings_ask(id: &str, changes: &[SettingsChange]) -> ApprovalAsk {
    ApprovalAsk {
        id: id.into(),
        title: SETTINGS_TITLE.into(),
        // What the sender says is not what is shown or applied.
        statements: vec!["whatever the sender wrote".into()],
        settings: Some(serde_json::to_string(changes).unwrap()),
        ..ApprovalAsk::default()
    }
}

fn agent_change(json: &str) -> SettingsChange {
    serde_json::from_str(json).unwrap()
}

/// The reply of the app to a settings question: ok, the answer, and the note.
fn agent_settings_reply(answers: &std::sync::mpsc::Receiver<Reply>) -> (bool, Option<String>) {
    let reply = answers.try_recv().expect("the question was answered");
    assert!(reply.ok, "{reply:?}");
    (reply.answer.expect("an answer").approve, reply.note)
}

fn agent_settings_app(
    cx: &mut TestAppContext,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, std::path::PathBuf) {
    cx.dispatcher.allow_parking();
    let (app, visual) = sidebar_test_app(cx);
    let path = std::env::temp_dir().join(format!("tablex-agent-settings-{}", uuid::Uuid::new_v4())).join("settings.json");
    app.update(visual, |this, _| this.settings_ui.path = Some(path.clone()));
    settle(visual);
    (app, visual, path)
}

fn agent_settings_of(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Settings {
    app.read_with(visual, |this, _| (**this.settings()).clone())
}

#[gpui::test]
fn a_change_that_only_tightens_is_applied_at_once_with_no_card_and_reaches_the_file(cx: &mut TestAppContext) {
    use engine_connect::profile::{read_agent_changes, ApprovalLevel};
    let (app, visual, path) = agent_settings_app(cx);
    assert_eq!(agent_settings_of(&app, visual).ai.agent_changes_level(), ApprovalLevel::Dangerous);
    let answers = ask_the_app(&app, visual, agent_settings_ask("s1", &[agent_change(r#"{"set":"global_level","level":"every"}"#)]));
    assert!(!approval_open(visual), "nothing is asked: it only makes tablex ask more");
    assert_eq!(agent_settings_reply(&answers), (true, Some("tightened".into())));
    assert_eq!(agent_settings_of(&app, visual).ai.agent_changes_level(), ApprovalLevel::Every);
    // The file is written now, not after the debounce: tablex-mcp reads it for the next call.
    assert_eq!(read_agent_changes(Some(&path)), ApprovalLevel::Every);
    let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!((&written["ai"]["agent_changes"], &written["ai"]["ask_every_change"]), (&serde_json::json!("every"), &serde_json::json!(true)));
    // The same again: nothing to change.
    let answers = ask_the_app(&app, visual, agent_settings_ask("s2", &[agent_change(r#"{"set":"global_level","level":"every"}"#)]));
    assert_eq!(agent_settings_reply(&answers), (true, Some("unchanged".into())));
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn a_change_that_loosens_waits_for_a_click_on_approve_shows_before_and_after_and_updates_the_settings_page(
    cx: &mut TestAppContext,
) {
    use engine_connect::profile::approval_wait_minutes;
    let (app, visual, path) = agent_settings_app(cx);
    open_settings_page(&app, visual);
    assert_eq!(draft_of(&app, visual).ai.approval_wait(), crate::settings::ApprovalWait::Ten);
    let answers = ask_the_app(
        &app,
        visual,
        agent_settings_ask("s1", &[agent_change(r#"{"set":"approval_wait","minutes":30}"#)]),
    );
    wait_approval_open(visual);
    // What is shown is the app's own list, in its language, not what the sender wrote.
    let shown = app.read_with(visual, |this, _| this.approvals.shown_ask()).expect("a card");
    assert_eq!(shown.statements, ["Longest wait for an approval: 10 minutes \u{2192} 30 minutes"]);
    assert_eq!(shown.title, "Change the agent settings");
    assert!(shown.click_only, "a click, never the keyboard");
    assert!(answers.try_recv().is_err(), "nobody answered");
    assert_eq!(agent_settings_of(&app, visual).ai.approval_wait(), crate::settings::ApprovalWait::Ten, "nothing changed yet");
    assert!(!path.exists(), "and nothing was written");
    // Approve is for a click, after the quiet moment.
    visual.update(|window, _| window.activate_window());
    settle(visual);
    wait_until_armed(visual);
    focus_approve(&app, visual);
    wait_until_armed(visual);
    press(visual, "space");
    assert!(approval_open(visual) && answers.try_recv().is_err(), "the keyboard does nothing on Approve");
    wait_until_armed(visual);
    click_debug_button(visual, "approval-approve");
    wait_approval_closed(visual);
    assert_eq!(agent_settings_reply(&answers), (true, Some("approved".into())));
    assert_eq!(agent_settings_of(&app, visual).ai.approval_wait(), crate::settings::ApprovalWait::Thirty);
    // The Settings page follows at once, and the file is what tablex-mcp reads.
    assert_eq!(draft_of(&app, visual).ai.approval_wait(), crate::settings::ApprovalWait::Thirty);
    let written: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(approval_wait_minutes(written["ai"].get("approval_wait_minutes")), Some(30));
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn declining_changes_nothing_and_a_mixed_change_is_one_card_for_all(cx: &mut TestAppContext) {
    use engine_connect::profile::ApprovalLevel;
    let (app, visual, path) = agent_settings_app(cx);
    // A loosening change and a tightening one together: one card, both lines, nothing yet.
    let answers = ask_the_app(
        &app,
        visual,
        agent_settings_ask(
            "s1",
            &[
                agent_change(r#"{"set":"global_level","level":"every"}"#),
                agent_change(r#"{"set":"ask_in","route":"client_only"}"#),
            ],
        ),
    );
    wait_approval_open(visual);
    let shown = app.read_with(visual, |this, _| this.approvals.shown_ask()).expect("a card");
    assert_eq!(shown.statements.len(), 2, "{:?}", shown.statements);
    assert_eq!(agent_settings_of(&app, visual).ai.agent_changes_level(), ApprovalLevel::Dangerous);
    visual.update(|window, _| window.activate_window());
    settle(visual);
    click_debug_button(visual, "approval-decline");
    wait_approval_closed(visual);
    assert_eq!(agent_settings_reply(&answers), (false, None));
    assert_eq!(agent_settings_of(&app, visual).ai.agent_changes_level(), ApprovalLevel::Dangerous, "the tightening half did not run either");
    assert_eq!(agent_settings_of(&app, visual).ai.approval_route(), engine_connect::profile::ApprovalRoute::ClientThenApp);
    assert!(!path.exists());
}

#[gpui::test]
fn a_request_the_controls_would_refuse_is_refused_before_any_card(cx: &mut TestAppContext) {
    let (app, visual, path) = agent_settings_app(cx);
    for json in [
        r#"{"set":"global_level","level":"never"}"#,
        r#"{"set":"type_level","target":"production","level":"never"}"#,
        r#"{"set":"approval_wait","minutes":7}"#,
        r#"{"set":"type_level","target":"qa","level":"every"}"#,
    ] {
        let answers = ask_the_app(&app, visual, agent_settings_ask("s1", &[agent_change(json)]));
        assert!(!approval_open(visual), "{json}");
        let reply = answers.try_recv().expect("an answer");
        assert!(!reply.ok && reply.answer.is_none(), "{json}: {reply:?}");
    }
    // Not even JSON: the same.
    let answers = ask_the_app(&app, visual, ApprovalAsk { settings: Some("[{".into()), ..agent_settings_ask("s2", &[]) });
    assert!(!answers.try_recv().unwrap().ok);
    assert!(!path.exists());
}

#[gpui::test]
fn a_type_a_folder_and_a_connection_are_changed_where_they_live_after_one_approval(cx: &mut TestAppContext) {
    use engine_connect::profile::{ApprovalLevel, Overrides};
    let (app, visual, path) = agent_settings_app(cx);
    let sidebar = std::env::temp_dir().join(format!("tablex-agent-settings-sidebar-{}.json", uuid::Uuid::new_v4()));
    let folder = app.update(visual, |this, cx| {
        this.sidebar.path = Some(sidebar.clone());
        this.create_sidebar_group("Testing", None, cx).unwrap()
    });
    // A connection in the store, as the saved connections are.
    let id = uuid::Uuid::new_v4().to_string();
    engine_storage::connection::upsert_connection(&engine_storage::connection::SavedConnectionRecord {
        id: id.to_uppercase(),
        name: "Shop test".into(),
        uri: "postgresql://alice@db.example.com/shop".into(),
        db_type: crate::connections::DB_TYPE_POSTGRESQL.into(),
        color_hex: "#34C759".into(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: "{}".into(),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: "test".into(),
        overrides_json: r#"{"agent.production_databases":"shop"}"#.into(),
    })
    .unwrap();
    let answers = ask_the_app(
        &app,
        visual,
        agent_settings_ask(
            "s1",
            &[
                agent_change(r#"{"set":"type_level","target":"Test","level":"never"}"#),
                agent_change(&format!(r#"{{"set":"folder_level","target":"{folder}","level":"never"}}"#)),
                agent_change(&format!(r#"{{"set":"connection_access","target":"{id}","access":"read_write"}}"#)),
                agent_change(&format!(r#"{{"set":"production_databases","target":"{id}","databases":[]}}"#)),
            ],
        ),
    );
    wait_approval_open(visual);
    let shown = app.read_with(visual, |this, _| this.approvals.shown_ask()).expect("a card");
    assert_eq!(
        shown.statements,
        [
            "Connection type Test: Ask before agent changes: Default \u{2192} Never ask",
            "Folder Testing: Ask before agent changes: Default \u{2192} Never ask",
            "Connection Shop test: Agent access: Default \u{2192} Read and write",
            "Connection Shop test: Production databases: shop \u{2192} none",
        ]
    );
    visual.update(|window, _| window.activate_window());
    settle(visual);
    wait_until_armed(visual);
    click_debug_button(visual, "approval-approve");
    wait_approval_closed(visual);
    assert_eq!(agent_settings_reply(&answers), (true, Some("approved".into())));
    // The type, in the settings file.
    assert_eq!(agent_settings_of(&app, visual).connection_type("test").unwrap().agent_changes.as_deref(), Some("never"));
    let shared = engine_connect::profile::ProfileSettings::load(&path).unwrap();
    assert_eq!(shared.connection_types.iter().find(|ty| ty.id == "test").unwrap().approval(), Some(ApprovalLevel::Never));
    // The folder, in the sidebar file.
    let sidebar_file = crate::sidebar_preferences::SidebarPreferences::load(&sidebar).unwrap();
    assert_eq!(sidebar_file.groups[0].agent_changes.as_deref(), Some("never"));
    // The connection, in the store.
    let records = engine_storage::connection::list_connections().unwrap();
    let record = records.iter().find(|record| record.id.eq_ignore_ascii_case(&id)).expect("still saved");
    let overrides = Overrides::from_json(&record.overrides_json);
    assert_eq!(overrides.get(engine_connect::profile::AGENT_ACCESS), Some(&engine_connect::profile::OverrideValue::Text("read_write".into())));
    assert!(overrides.production_databases().is_empty(), "{}", record.overrides_json);
    let _ = std::fs::remove_file(sidebar);
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
