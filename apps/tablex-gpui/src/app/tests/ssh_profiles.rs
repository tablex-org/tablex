// Reusable SSH tunnel profiles (B10), driven through the real UI: the Settings page (add, edit,
// duplicate, test, delete with and without connections that use the profile), and the Tunnel tab of
// the connection dialog (pick a profile, edit it from the dialog, detach, save a route as a profile).
// The bastion is the scripted fake opener; profiles and connection rows live in the test's temporary
// data dir (the app database), the secrets in the in-memory credential store.

use engine_connect::tunnel::profile::{self as ssh_profile_store, SshProfile};

fn profiles_db() -> std::path::PathBuf {
    engine_storage::app_db::default_path()
}

/// The ids (prefixes) of the connection rows these tests write straight into the app database.
const WRITTEN_CONNECTIONS: [&str; 2] = ["BBBBBBBB-0000-4000", "CCCCCCCC-0000-4000"];

/// The profiles table and the connection rows these tests write sit in the app database, which the engine reads
/// at its default path (the connect path and the secret lookup take no path of ours): under `cargo test` every
/// test of the binary shares it. So each of these tests holds this for its whole run, and starts and ends with
/// those rows gone.
struct ProfilesDb(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

static PROFILES_DB: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl ProfilesDb {
    fn take() -> Self {
        // A test that failed while holding it poisons the lock; the rows are scrubbed anyway.
        let guard = PROFILES_DB.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::scrub();
        Self(guard)
    }

    /// Never panics: it also runs while a failed test unwinds.
    fn scrub() {
        let db = profiles_db();
        for profile in ssh_profile_store::list(&db).unwrap_or_default() {
            let _ = ssh_profile_store::delete(&db, &profile.id);
        }
        let own_id = crate::ui_fixture::POSTGRES_ID;
        for record in engine_storage::connection::list_connections().unwrap_or_default() {
            if record.id.eq_ignore_ascii_case(own_id) || WRITTEN_CONNECTIONS.iter().any(|prefix| record.id.starts_with(prefix)) {
                let _ = engine_storage::connection::delete_connection(&record.id);
            }
        }
    }
}

impl Drop for ProfilesDb {
    fn drop(&mut self) {
        Self::scrub();
    }
}

fn profile_by_name(name: &str) -> Option<SshProfile> {
    ssh_profile_store::list(&profiles_db()).unwrap().into_iter().find(|profile| profile.name == name)
}

fn agent_route(host: &str) -> SshSettings {
    SshSettings {
        enabled: true,
        host: host.into(),
        user: "ops".into(),
        auth: SshAuthMethod::Agent,
        ..SshSettings::default()
    }
}

/// A profile in the app database, as if it had been made in Settings earlier.
fn stored_profile(name: &str, host: &str) -> SshProfile {
    let made = SshProfile::new(uuid::Uuid::new_v4().to_string(), name.into(), &agent_route(host), 1.0);
    ssh_profile_store::save(&profiles_db(), &made).unwrap();
    made
}

/// The fixture store forgets the connections it did not save once it saves one: save the two the test
/// uses first, so both stay.
fn keep_both_fixture_connections(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    app.update_in(visual, |this, _, _| {
        let saved: Vec<SavedConnection> = this
            .saved_connections
            .iter()
            .filter(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID) || saved.matches_id(crate::ui_fixture::MONGO_ID))
            .cloned()
            .collect();
        let service = this.scenario_ui.service.as_mut().expect("the fixture service");
        for saved in saved {
            let record = ConnectionFormState::from_saved(&saved).to_record(1.0, None).expect("a record");
            service.save(record);
        }
    });
}

fn profiles_page(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    click(visual, "open-settings".into());
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().map(|tab| tab.kind)), Some(TabKind::Settings));
    click(visual, "settings-nav-ssh-profiles".into());
    assert!(rendered(visual, "settings-ssh-profiles".into()), "the SSH Profiles page is open");
}

fn choose_agent_in_editor(visual: &mut gpui::VisualTestContext) {
    click(visual, "connection-config-ssh-auth-select".into());
    visual.simulate_keystrokes("down down enter");
    settle(visual);
}

/// Picks `name` in the profile select of the Tunnel tab with the keyboard, like a user.
fn pick_profile(visual: &mut gpui::VisualTestContext, name: &str) {
    let position = ssh_profile_store::list(&profiles_db()).unwrap().iter().position(|profile| profile.name == name).expect("a stored profile");
    reach(visual, "connection-config-ssh-profile-select");
    click(visual, "connection-config-ssh-profile-select".into());
    visual.simulate_keystrokes(&"down ".repeat(position + 1));
    visual.simulate_keystrokes("enter");
    settle(visual);
}

#[gpui::test]
fn ssh_profiles_the_settings_page_adds_edits_duplicates_tests_and_deletes_a_profile(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    profiles_page(&app, visual);

    // Add: the editor is the Tunnel tab without the switch and the remote host.
    click(visual, "ssh-profile-add".into());
    assert!(rendered(visual, "ssh-profile-name".into()));
    assert!(!rendered(visual, "connection-config-ssh-remote".into()), "the remote host stays with the connection");
    assert!(!rendered(visual, "connection-config-ssh-enable".into()), "a profile has no switch of its own");
    assert!(!rendered(visual, "ssh-profile-save-as".into()) && !rendered(visual, "connection-config-ssh-profile".into()));
    // An empty name is refused and the dialog stays.
    click(visual, "ssh-profile-save".into());
    assert!(rendered(visual, "ssh-profile-error".into()), "the name is required");
    fill_row(visual, "ssh-profile-name", "Prod bastion");
    fill_row(visual, "connection-config-ssh-host", "bastion.example.com");
    fill_row(visual, "connection-config-ssh-user", "ops");
    choose_agent_in_editor(visual);
    click(visual, "ssh-profile-save".into());
    assert!(!rendered(visual, "ssh-profile-name".into()), "the editor closed");
    let made = profile_by_name("Prod bastion").expect("the profile was stored");
    assert_eq!((made.settings.host.as_str(), made.settings.user.as_str(), made.settings.auth), ("bastion.example.com", "ops", SshAuthMethod::Agent));
    assert!(made.settings.enabled && made.settings.remote_host.is_empty() && made.settings.profile_id.is_none());
    assert!(rendered(visual, format!("ssh-profile-row-{}", made.id)), "the page lists it");
    assert!(!rendered(visual, "ssh-profiles-empty".into()));

    // A name is taken once (the select and an import find a profile by it).
    click(visual, "ssh-profile-add".into());
    fill_row(visual, "ssh-profile-name", "PROD bastion");
    fill_row(visual, "connection-config-ssh-host", "other.example.com");
    choose_agent_in_editor(visual);
    click(visual, "ssh-profile-save".into());
    assert!(rendered(visual, "ssh-profile-error".into()), "the second profile of that name is refused");
    click(visual, "ssh-profile-cancel".into());
    assert!(!rendered(visual, "ssh-profile-name".into()));
    assert_eq!(ssh_profile_store::list(&profiles_db()).unwrap().len(), 1);

    // Duplicate: a copy under a new id, named after its source, opens in the editor.
    click(visual, format!("ssh-profile-duplicate-{}", made.id));
    assert!(rendered(visual, "ssh-profile-name".into()));
    click(visual, "ssh-profile-save".into());
    let copy = profile_by_name("Prod bastion copy").expect("the copy was stored");
    assert_ne!(copy.id, made.id);
    assert_eq!(copy.settings.host, "bastion.example.com");

    // Edit: the saved route is in the fields; a new host replaces it.
    click(visual, format!("ssh-profile-edit-{}", made.id));
    fill_row(visual, "connection-config-ssh-host", "moved.example.com");
    click(visual, "ssh-profile-save".into());
    assert_eq!(ssh_profile_store::get(&profiles_db(), &made.id).unwrap().unwrap().settings.host, "moved.example.com");
    assert_eq!(ssh_profile_store::get(&profiles_db(), &copy.id).unwrap().unwrap().settings.host, "bastion.example.com", "the copy is its own");

    // Test: opens the route through the (fake) bastion and shows the result on the row.
    click(visual, format!("ssh-profile-test-{}", made.id));
    let (watched, id) = (app.clone(), made.id.clone());
    wait_until(visual, "the profile test", |visual| {
        watched.read_with(visual, |this, _| {
            this.settings_ui.ssh_profiles.tests.get(&id).is_some_and(|status| !matches!(*status.borrow(), crate::connection_dialog::TestStatus::Running | crate::connection_dialog::TestStatus::Idle))
        })
    });
    settle(visual);
    assert!(rendered(visual, format!("ssh-profile-test-status-{}", made.id)), "the result is on the row");

    // Delete an unused profile: one confirmation, then it is gone with its saved secrets.
    app.read_with(visual, |this, _| {
        this.connection_ui.credentials.save(crate::credentials::SecretKind::SshPassword, &format!("sshprofile:{}", copy.id), "profile-secret").unwrap();
    });
    click(visual, format!("ssh-profile-delete-{}", copy.id));
    assert!(rendered(visual, "ssh-profile-delete-text".into()));
    click(visual, "ssh-profile-delete-confirm".into());
    assert!(profile_by_name("Prod bastion copy").is_none());
    assert!(!rendered(visual, format!("ssh-profile-row-{}", copy.id)));
    let kept = app.read_with(visual, |this, _| {
        this.connection_ui.credentials.load(crate::credentials::SecretKind::SshPassword, &format!("sshprofile:{}", copy.id)).unwrap()
    });
    assert_eq!(kept, None, "deleting a profile removes its secrets");
    // Cancel keeps a profile.
    click(visual, format!("ssh-profile-delete-{}", made.id));
    click(visual, "ssh-profile-delete-cancel".into());
    assert!(profile_by_name("Prod bastion").is_some());
}

#[gpui::test]
fn ssh_profiles_a_profile_in_use_is_detached_into_its_connections_before_it_is_deleted(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    let shared = stored_profile("Shared in use", "shared.example.com");
    // Two connections of the app database link to it, one more has a route of its own.
    let route = SshSettings { remote_host: "10.0.0.5".into(), ..agent_route("stale.example.com") }.linked_to(&shared);
    let record = |id: &str, name: &str, network: String| engine_storage::connection::SavedConnectionRecord {
        id: id.into(),
        name: name.into(),
        uri: "postgresql://alice@db.example.com:5432/app".into(),
        db_type: "postgresql".into(),
        color_hex: String::new(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: network,
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: String::new(),
        overrides_json: String::new(),
    };
    let own = agent_route("own.example.com");
    for (id, name, settings) in [
        ("BBBBBBBB-0000-4000-8000-000000000001", "Orders db", &route),
        ("BBBBBBBB-0000-4000-8000-000000000002", "Billing db", &route),
        ("BBBBBBBB-0000-4000-8000-000000000003", "Own route", &own),
    ] {
        engine_storage::connection::upsert_connection(&record(id, name, settings.write_into("{}"))).unwrap();
    }
    profiles_page(&app, visual);
    // The page says how many use it.
    let used = |visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| this.settings_ui.ssh_profiles.rows.iter().find(|row| row.profile.id == shared.id).map(|row| row.used_by))
    };
    app.update_in(visual, |this, _, _| this.reload_ssh_profiles());
    assert_eq!(used(visual), Some(2));

    // The confirmation names them and says what happens.
    click(visual, format!("ssh-profile-delete-{}", shared.id));
    assert!(rendered(visual, "ssh-profile-delete-text".into()));
    click(visual, "ssh-profile-delete-confirm".into());
    assert!(profile_by_name("Shared in use").is_none());
    for id in ["BBBBBBBB-0000-4000-8000-000000000001", "BBBBBBBB-0000-4000-8000-000000000002"] {
        let stored = engine_storage::connection::get_connection(id).unwrap().unwrap();
        let settings = SshSettings::parse(&stored.network_settings_json).unwrap();
        assert_eq!(settings.profile_id, None, "{id} is detached");
        assert_eq!((settings.host.as_str(), settings.remote_host.as_str()), ("shared.example.com", "10.0.0.5"), "{id} keeps the route and its remote host");
    }
    let untouched = engine_storage::connection::get_connection("BBBBBBBB-0000-4000-8000-000000000003").unwrap().unwrap();
    assert_eq!(SshSettings::parse(&untouched.network_settings_json).unwrap(), own);
}

#[gpui::test]
fn ssh_profiles_a_delete_that_cannot_copy_the_secrets_stops_and_says_so(cx: &mut TestAppContext) {
    use crate::credentials::{CredentialStore as _, SecretKind};
    cx.dispatcher.allow_parking();
    let kit = VaultKit::new();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    let store = kit.for_app();
    app.update(visual, |this, _| this.connection_ui.credentials = store);
    // A profile with a saved key passphrase, linked from one connection, and the vault locked.
    let route = SshSettings { auth: SshAuthMethod::KeyFile, key_path: "/keys/id".into(), save_secrets: true, ..agent_route("locked.example.com") };
    let made = SshProfile::new(uuid::Uuid::new_v4().to_string(), "Locked one".into(), &route, 1.0);
    ssh_profile_store::save(&profiles_db(), &made).unwrap();
    let connection = "CCCCCCCC-0000-4000-8000-000000000001";
    engine_storage::connection::upsert_connection(&engine_storage::connection::SavedConnectionRecord {
        id: connection.into(),
        name: "Orders db".into(),
        uri: "postgresql://alice@db.example.com:5432/app".into(),
        db_type: "postgresql".into(),
        color_hex: String::new(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: route.linked_to(&made).write_into("{}"),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: String::new(),
        overrides_json: String::new(),
    })
    .unwrap();
    kit.store.save(SecretKind::SshPassphrase, &format!("sshprofile:{}", made.id), "profile-passphrase").unwrap();
    kit.store.vault_enable(MASTER).unwrap();
    kit.store.vault_lock();
    profiles_page(&app, visual);
    app.update_in(visual, |this, _, _| this.reload_ssh_profiles());

    click(visual, format!("ssh-profile-delete-{}", made.id));
    click(visual, "ssh-profile-delete-confirm".into());
    assert!(profile_by_name("Locked one").is_some(), "the profile stays while its secrets cannot be copied");
    let said = app.read_with(visual, |this, _| this.settings_ui.ssh_profiles.error.clone());
    assert!(said.is_some_and(|text| text.contains("was not deleted") && text.contains("master password")), "the user is told why");

    // Unlocked, the same delete copies the secret to the connection and goes through.
    kit.store.vault_unlock(MASTER).unwrap();
    click(visual, format!("ssh-profile-delete-{}", made.id));
    click(visual, "ssh-profile-delete-confirm".into());
    assert!(profile_by_name("Locked one").is_none());
    assert_eq!(kit.store.load(SecretKind::SshPassphrase, connection).unwrap().as_deref(), Some("profile-passphrase"));
}

#[gpui::test]
fn ssh_profiles_a_profile_whose_settings_cannot_be_read_can_still_be_deleted(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    let record = engine_storage::ssh_profiles::SshProfileRecord { id: "broken-profile".into(), name: "Broken one".into(), settings_json: "not json".into(), created_at: 1.0, updated_at: 1.0 };
    engine_storage::ssh_profiles::upsert(&profiles_db(), &record, &|_, _| None).unwrap();
    assert!(ssh_profile_store::get(&profiles_db(), "broken-profile").is_err(), "the row cannot be read");
    profiles_page(&app, visual);
    app.update_in(visual, |this, _, _| this.reload_ssh_profiles());
    click(visual, "ssh-profile-delete-broken-profile".into());
    click(visual, "ssh-profile-delete-confirm".into());
    assert!(profile_by_name("Broken one").is_none());
}

#[gpui::test]
fn ssh_profiles_two_connections_use_one_profile_and_an_edit_shows_in_both_dialogs(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    let shared = stored_profile("Shared route", "first.example.com");
    keep_both_fixture_connections(&app, visual);
    let (pg, redis) = (crate::ui_fixture::POSTGRES_ID, crate::ui_fixture::MONGO_ID);
    let mut remote_hosts = Vec::new();
    for connection in [pg, redis] {
        let inputs = open_fixture_dialog(&app, visual, connection);
        click(visual, "connection-config-tab-tunnel".into());
        assert!(rendered(visual, "connection-config-ssh-profile".into()), "the Tunnel tab offers the profiles");
        assert!(rendered(visual, "ssh-profile-save-as".into()), "a route of its own can become a profile");
        pick_profile(visual, "Shared route");
        let linked = inputs.ssh.linked_profile().expect("the profile is linked");
        assert_eq!((linked.id.as_str(), linked.name.as_str()), (shared.id.as_str(), "Shared route"));
        let read = visual.update(|_, cx| inputs.ssh.read(cx));
        assert!(read.enabled, "picking a profile turns the tunnel on");
        assert_eq!((read.host.as_str(), read.user.as_str()), ("first.example.com", "ops"));
        // The route is shown, not editable: no secret fields, Edit and Detach instead.
        for selector in ["ssh-profile-edit", "ssh-profile-detach", "connection-config-ssh-profile-note"] {
            assert!(rendered(visual, selector.into()), "{selector}");
        }
        assert!(!rendered(visual, "ssh-profile-save-as".into()));
        assert!(!rendered(visual, "connection-config-ssh-password".into()));
        // The remote host and port stay the connection's own.
        let remote = format!("db-of-{}.internal", &connection[..2]);
        fill_in_tab(visual, "connection-config-ssh-remote", &remote);
        remote_hosts.push(remote);
        click(visual, "connection-save".into());
        let json = ssh_record(&app, visual);
        assert_eq!(json["ssh"]["profileId"], shared.id, "the record links to the profile");
        assert_eq!(json["ssh"]["profileName"], "Shared route");
        assert_eq!(json["ssh"]["host"], "first.example.com", "and keeps a snapshot an older build connects with");
        assert_eq!(json["ssh"]["isEnabled"], true);
    }
    assert_ne!(remote_hosts[0], remote_hosts[1]);

    // Edit the profile from the first dialog: the tab shows the new host at once.
    let inputs = open_fixture_dialog(&app, visual, pg);
    click(visual, "connection-config-tab-tunnel".into());
    assert_eq!(visual.update(|_, cx| inputs.ssh.read(cx)).remote_host, remote_hosts[0], "the connection's own remote host came back");
    click_in_tab(visual, "ssh-profile-edit");
    assert!(rendered(visual, "ssh-profile-name".into()), "the profile editor opened over the dialog");
    fill_row(visual, "connection-config-ssh-host", "second.example.com");
    click(visual, "ssh-profile-save".into());
    assert_eq!(visual.update(|_, cx| inputs.ssh.read(cx)).host, "second.example.com", "the dialog follows the profile");
    assert_eq!(ssh_profile_store::get(&profiles_db(), &shared.id).unwrap().unwrap().settings.host, "second.example.com");
    // The other connection's dialog shows the new route too.
    let other = open_fixture_dialog(&app, visual, redis);
    click(visual, "connection-config-tab-tunnel".into());
    let read = visual.update(|_, cx| other.ssh.read(cx));
    assert_eq!((read.host.as_str(), read.profile_id.as_deref()), ("second.example.com", Some(shared.id.as_str())));
    assert_eq!(read.remote_host, remote_hosts[1]);
}

#[gpui::test]
fn ssh_profiles_detach_keeps_the_route_as_the_connections_own_and_editable(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    stored_profile("Detach me", "detach.example.com");
    let pg = crate::ui_fixture::POSTGRES_ID;
    let inputs = open_fixture_dialog(&app, visual, pg);
    click(visual, "connection-config-tab-tunnel".into());
    pick_profile(visual, "Detach me");
    assert!(inputs.ssh.linked_profile().is_some());
    click_in_tab(visual, "ssh-profile-detach");
    assert!(inputs.ssh.linked_profile().is_none(), "no link after Detach");
    assert!(rendered(visual, "ssh-profile-save-as".into()), "the route is the connection's own again");
    assert!(rendered(visual, "connection-config-ssh-password".into()) || rendered(visual, "connection-config-ssh-agent-note".into()));
    // The copied route is editable.
    fill_in_tab(visual, "connection-config-ssh-user", "me");
    click(visual, "connection-save".into());
    let json = ssh_record(&app, visual);
    assert!(json["ssh"].get("profileId").is_none() && json["ssh"].get("profileName").is_none(), "{json}");
    assert_eq!((json["ssh"]["host"].as_str(), json["ssh"]["user"].as_str()), (Some("detach.example.com"), Some("me")));
    // Choosing Custom in the select does the same.
    let again = open_fixture_dialog(&app, visual, pg);
    click(visual, "connection-config-tab-tunnel".into());
    assert!(again.ssh.linked_profile().is_none());
    pick_profile(visual, "Detach me");
    assert!(again.ssh.linked_profile().is_some());
    // This list opens on the checked row: one arrow reaches the row above.
    pick(visual, "connection-config-ssh-profile-select", "up enter");
    assert!(again.ssh.linked_profile().is_none(), "Custom detaches");
}

#[gpui::test]
fn ssh_profiles_save_as_profile_turns_a_route_into_a_profile_and_links_it_only_on_that_click(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    let pg = crate::ui_fixture::POSTGRES_ID;
    let inputs = open_fixture_dialog(&app, visual, pg);
    click(visual, "connection-config-tab-tunnel".into());
    // Nothing links until the click: a connection with a route of its own keeps it.
    assert!(inputs.ssh.linked_profile().is_none());
    click(visual, "ssh-enable-switch".into());
    fill_in_tab(visual, "connection-config-ssh-host", "mine.example.com");
    fill_in_tab(visual, "connection-config-ssh-user", "deploy");
    pick(visual, "connection-config-ssh-auth-select", "down down enter");
    assert!(profile_by_name("deploy@mine.example.com").is_none());
    click_in_tab(visual, "ssh-profile-save-as");
    assert!(rendered(visual, "ssh-profile-save-as-name".into()), "the name is asked, with a suggestion");
    click(visual, "ssh-profile-save-as-ok".into());
    let made = profile_by_name("deploy@mine.example.com").expect("the profile was made from the route");
    assert_eq!((made.settings.host.as_str(), made.settings.user.as_str(), made.settings.auth), ("mine.example.com", "deploy", SshAuthMethod::Agent));
    assert_eq!(inputs.ssh.linked_profile().map(|link| link.id), Some(made.id.clone()), "the tab is linked to it now");
    click(visual, "connection-save".into());
    let json = ssh_record(&app, visual);
    assert_eq!(json["ssh"]["profileId"], made.id);
    assert_eq!(json["ssh"]["host"], "mine.example.com");
}

#[gpui::test]
fn ssh_profiles_a_connection_whose_profile_was_deleted_says_so_and_a_save_as_profile_keeps_typed_secrets_with_the_profile(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    // A link to a profile that is not there: the tab says so and the route stays the snapshot.
    let gone = SshProfile::new("gone-profile".into(), "Old bastion".into(), &agent_route("old.example.com"), 1.0);
    keep_both_fixture_connections(&app, visual);
    let pg = crate::ui_fixture::POSTGRES_ID;
    app.update_in(visual, |this, _, _| {
        let linked = agent_route("old.example.com").linked_to(&gone);
        this.tunnel_ui.settings_override.insert(pg.to_string(), linked);
    });
    let inputs = open_fixture_dialog(&app, visual, pg);
    click(visual, "connection-config-tab-tunnel".into());
    assert!(rendered(visual, "connection-config-ssh-profile-missing".into()));
    assert_eq!(visual.update(|_, cx| inputs.ssh.read(cx)).host, "old.example.com");
    click(visual, "connection-save".into());

    // A password typed with the route goes to the profile's account, not the connection's.
    let sqlite_free = crate::ui_fixture::MONGO_ID;
    let inputs = open_fixture_dialog(&app, visual, sqlite_free);
    click(visual, "connection-config-tab-tunnel".into());
    click(visual, "ssh-enable-switch".into());
    fill_in_tab(visual, "connection-config-ssh-host", "typed.example.com");
    fill_in_tab(visual, "connection-config-ssh-user", "root");
    fill_in_tab(visual, "connection-config-ssh-password", "typed-secret");
    click_in_tab(visual, "ssh-profile-save-as");
    click(visual, "ssh-profile-save-as-ok".into());
    let made = profile_by_name("root@typed.example.com").expect("the profile exists");
    let account = format!("sshprofile:{}", made.id);
    let stored = app.read_with(visual, |this, _| this.connection_ui.credentials.load(crate::credentials::SecretKind::SshPassword, &account).unwrap());
    assert_eq!(stored.as_deref(), Some("typed-secret"));
    let left = visual.update(|_, cx| inputs.ssh.read_secrets(cx));
    assert!(left.is_empty(), "the typed text does not stay in the fields");
    let own = app.read_with(visual, |this, _| this.connection_ui.credentials.load(crate::credentials::SecretKind::SshPassword, crate::ui_fixture::MONGO_ID).unwrap());
    assert_eq!(own, None, "nothing was written under the connection");
}

#[gpui::test]
fn ssh_profiles_editing_a_profile_offers_to_reconnect_the_open_connections_that_use_it(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    let shared = stored_profile("Reconnect me", "r1.example.com");
    let pg = crate::ui_fixture::POSTGRES_ID;
    let linked = agent_route("r1.example.com").linked_to(&shared);
    // The connection is in the app database (under the upper-case spelling the store uses) and open.
    engine_storage::connection::upsert_connection(&engine_storage::connection::SavedConnectionRecord {
        id: pg.to_uppercase(),
        name: "Open one".into(),
        uri: "postgresql://alice@db.example.com:5432/app".into(),
        db_type: "postgresql".into(),
        color_hex: String::new(),
        save_password: false,
        save_proxy_password: false,
        network_settings_json: linked.write_into("{}"),
        is_pinned: false,
        last_connected: None,
        created_at: 1.0,
        updated_at: 1.0,
        connection_type: String::new(),
        overrides_json: String::new(),
    })
    .unwrap();
    app.update_in(visual, |this, _, _| this.seed_tunnel(pg.to_string(), &linked));
    profiles_page(&app, visual);
    click(visual, format!("ssh-profile-edit-{}", shared.id));
    fill_row(visual, "connection-config-ssh-host", "r2.example.com");
    click(visual, "ssh-profile-save".into());
    // The record's snapshot moved in the same write; the live tunnel keeps running and a toast offers the reconnect.
    let snapshot = engine_storage::connection::get_connection(&pg.to_uppercase()).unwrap().unwrap();
    assert_eq!(SshSettings::parse(&snapshot.network_settings_json).unwrap().host, "r2.example.com");
    let toasts = app.read_with(visual, |this, _| this.settings_ui.ssh_profiles.toasts.clone());
    assert_eq!(toasts, ["Reconnect 1 connection"]);
    assert!(app.read_with(visual, |this, _| this.tunnel_ui.live.contains_key(pg)), "the open tunnel was not closed");
    settle(visual);
    assert!(rendered(visual, "ssh-profile-reconnect".into()), "the toast has the button");
}

#[gpui::test]
fn ssh_profiles_the_secret_asked_for_a_profile_serves_every_connection_that_uses_it(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let _profiles = ProfilesDb::take();
    let (app, visual) = dialog_app(cx);
    let shared = stored_profile("Asked once", "asked.example.com");
    let (pg, redis) = (crate::ui_fixture::POSTGRES_ID, crate::ui_fixture::MONGO_ID);
    let linked = agent_route("asked.example.com").linked_to(&shared);
    app.update_in(visual, |this, _, _| {
        for connection in [pg, redis] {
            this.tunnel_ui.settings_override.insert(connection.to_string(), linked.clone());
        }
        // The prompt of the first connection was answered: the secret is kept for the profile.
        let typed = crate::ssh_tunnel::SshSecrets::only(
            crate::ssh_tunnel::SecretHop::Bastion,
            crate::ssh_tunnel::SecretNeed::Password,
            engine_net::Secret::new("asked-once"),
        );
        this.tunnel_ui.profile_secrets.insert(shared.id.clone(), typed);
    });
    let saved_of = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &str| {
        app.read_with(visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(id)).cloned().unwrap())
    };
    for connection in [pg, redis] {
        let saved = saved_of(&app, visual, connection);
        // A connect carries the profile's secret even though nothing was typed for this connection.
        let key = saved.id.to_string();
        let secrets = app.read_with(visual, |this, _| this.typed_secrets(&key));
        assert_eq!(
            secrets.get(crate::ssh_tunnel::SecretHop::Bastion, crate::ssh_tunnel::SecretNeed::Password).map(|secret| secret.expose().to_owned()),
            Some("asked-once".to_owned()),
            "{connection}"
        );
    }
}
