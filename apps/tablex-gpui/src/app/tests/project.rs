// Team projects (see `app/project`): a folder of connection files and queries kept in Git, in the sidebar. Everything runs on
// temporary folders, the test data dir and the in-memory credential store: no user file, Keychain or `~/.config` is touched.

use engine_connect::project as pf;

fn project_write(dir: &std::path::Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Removes a project folder once the app's scan of it has ended: a scan runs `git` with the folder as its working
/// directory, and Windows does not remove a folder that is the working directory of a running process.
fn project_remove(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, dir: &std::path::Path) {
    wait_until(visual, "the scan to end", |visual| app.read_with(visual, |this, _| this.projects.idle()));
    std::fs::remove_dir_all(dir).unwrap();
}

/// A project folder (made by the same code as File > New Project) with two connections and a few queries.
fn project_folder() -> std::path::PathBuf {
    let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("tablex-project-{}", uuid::Uuid::new_v4()));
    pf::create(&dir, "Shop").unwrap();
    project_write(&dir, "connections/orders.toml", "name = \"Orders\"\ntype = \"sqlite\"\npath = \"orders.db\"\n");
    project_write(&dir, "connections/reports.toml", "name = \"Reports\"\ntype = \"sqlite\"\npath = \"reports.db\"\ncolor = \"#E5484D\"\nproduction = true\n");
    project_write(&dir, "queries/daily.sql", "-- tablex: connection=reports\nselect 1;\n");
    project_write(&dir, "queries/loose.sql", "select 2;\n");
    project_write(&dir, "queries/team/weekly.sql", "select 3;\n");
    project_write(&dir, "queries/notes.txt", "not a query");
    dir
}

/// An app on the sample scenario, with the project state in a file of the test's own.
fn project_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, std::path::PathBuf) {
    let (app, visual) = sidebar_test_app(cx);
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
    visual.dispatcher.allow_parking();
    let state = test_data::private_file("projects.json");
    app.update(visual, |this, _| this.projects = project::ProjectUi::for_test(state.clone()));
    project_settle(&app, visual);
    (app, visual, state)
}

fn project_rows(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<(NavigatorNodeId, String, usize)> {
    app.read_with(visual, |this, _| this.navigator.visible_rows().into_iter().map(|row| (row.id, row.label, row.depth)).collect())
}

fn project_has_row(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, label: &str) -> bool {
    project_rows(app, visual).iter().any(|(_, text, _)| text == label)
}

fn project_open(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, dir: &std::path::Path) {
    app.update(visual, |this, cx| {
        this.open_project_at(dir.to_owned(), cx);
        assert!(!this.projects.idle(), "the folder is read off the UI thread");
    });
    project_settle(app, visual);
}

/// Waits for the reads the app started (a folder opened, a scan after a change of its files: both run on a thread of
/// their own, which `run_until_parked` does not wait for), then lets the window catch up with what they found.
fn project_settle(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    wait_until(visual, "the project reads to end", |visual| app.read_with(visual, |this, _| this.projects.idle()));
    settle(visual);
}

fn project_key(dir: &std::path::Path) -> String {
    std::fs::canonicalize(dir).unwrap().to_string_lossy().into_owned()
}

fn project_connection_id(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, name: &str) -> String {
    app.read_with(visual, |this, _| this.saved_connections.iter().find(|saved| saved.name == name).unwrap_or_else(|| panic!("a connection {name}")).id.to_string())
}

fn project_click(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, label: &str) {
    let row = app.read_with(visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == label)).unwrap_or_else(|| panic!("a row {label}"));
    visual.update(|window, cx| app.update(cx, |this, cx| this.handle_navigator_row_click(&row, window, cx)));
    project_settle(app, visual);
}

fn project_trust(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, dir: &std::path::Path) {
    let root = std::fs::canonicalize(dir).unwrap();
    app.update(visual, |this, cx| this.trust_project(&root, cx));
    project_settle(app, visual);
}

fn project_secret(this: &AppRoot, account: &str) -> Option<String> {
    use engine_connect::credentials::CredentialStore as _;
    this.connection_ui.credentials.load(crate::credentials::SecretKind::Database, account).unwrap()
}

fn project_log(this: &AppRoot) -> String {
    this.error_log.log.export_text()
}

fn project_have_git() -> bool {
    std::process::Command::new("git").arg("--version").output().is_ok()
}

#[gpui::test]
fn project_open_lists_its_connections_and_its_queries_in_the_sidebar_and_asks_once_to_trust_it(cx: &mut TestAppContext) {
    let (app, visual, state) = project_app(cx);
    let dir = project_folder();
    project_open(&app, visual, &dir);

    let rows = project_rows(&app, visual);
    let position = |label: &str| rows.iter().position(|(_, text, _)| text.starts_with(label)).unwrap_or_else(|| panic!("a row {label}: {rows:?}"));
    let (header, orders, reports, queries, daily, team, weekly) =
        (position("Shop"), position("Orders"), position("Reports"), position("queries"), position("daily.sql"), position("team"), position("weekly.sql"));
    assert!(header < orders && orders < reports && reports < queries && queries < team, "{rows:?}");
    assert!(matches!(rows[header].0, NavigatorNodeId::ProjectSection { .. }) && rows[header].2 == 0);
    assert!(rows[header].1.contains("not trusted"), "an untrusted folder says so in its header: {}", rows[header].1);
    assert!(matches!(rows[orders].0, NavigatorNodeId::Connection { .. }) && rows[orders].2 == 1, "its connections are ordinary connection rows under it");
    assert!(team < weekly && weekly < daily, "folders first (and what is in them), then the files: {rows:?}");
    assert_eq!((rows[team].2, rows[weekly].2, rows[daily].2), (2, 3, 2));
    assert!(!rows.iter().any(|(_, text, _)| text == "notes.txt"), "only .sql files are queries");
    // The connections are in the list the rest of the app uses, with the type their file says.
    let reports_id = project_connection_id(&app, visual, "Reports");
    assert!(app.read_with(visual, |this, _| this.connection_type_of(&reports_id).is_some_and(|ty| ty.is_production())), "production: true makes the connection Production");
    // None of them is in the connection database: an older tablex never sees a project.
    assert!(engine_storage::connection::get_connection(&reports_id.to_uppercase()).unwrap().is_none());

    // The first open asks once; the folder is remembered.
    assert_eq!(app.read_with(visual, |this, _| this.projects.opened_dialogs.clone()), ["project-trust"]);
    click_debug_button(visual, "project-trust-ok");
    project_settle(&app, visual);
    let remembered = pf::ProjectsState::load(&state).unwrap();
    assert_eq!(remembered.open, [project_key(&dir)]);
    assert!(remembered.is_trusted(std::path::Path::new(&project_key(&dir)), None));
    assert!(!project_rows(&app, visual).iter().any(|(_, text, _)| text.contains("not trusted")));
    // Opening it again selects it and asks nothing.
    app.update(visual, |this, cx| this.open_project_at(dir.clone(), cx));
    project_settle(&app, visual);
    assert_eq!(app.read_with(visual, |this, _| (this.projects.open.len(), this.projects.opened_dialogs.len())), (1, 1));

    // A header and a folder open and close, as a group does.
    project_click(&app, visual, "team");
    assert!(!project_has_row(&app, visual, "weekly.sql"));
    project_click(&app, visual, "team");
    assert!(project_has_row(&app, visual, "weekly.sql"));
    let header_label = project_rows(&app, visual)[position("Shop")].1.clone();
    project_click(&app, visual, &header_label);
    assert!(!project_has_row(&app, visual, "Orders") && !project_has_row(&app, visual, "daily.sql"));
    project_click(&app, visual, &header_label);
    assert!(project_has_row(&app, visual, "Orders"));

    // Closing it takes its items out of the sidebar and the list, and out of what is open at the next start.
    app.update(visual, |this, cx| this.close_project(&project_key(&dir), cx));
    project_settle(&app, visual);
    assert!(!project_has_row(&app, visual, "Orders") && !project_has_row(&app, visual, "Shop"));
    assert!(app.read_with(visual, |this, _| this.saved_connections.iter().all(|saved| saved.name != "Orders")));
    let remembered = pf::ProjectsState::load(&state).unwrap();
    assert!(remembered.open.is_empty() && remembered.recent == [project_key(&dir)], "closed, but still a recent project");
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_open_projects_come_back_at_the_next_start(cx: &mut TestAppContext) {
    let (app, visual, state) = project_app(cx);
    let dir = project_folder();
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    // A second run reads the same state file: the project is open again with its connections (queries and Git follow).
    // The start reads only the state file: the folder is read by the first scan, off the UI thread.
    let reopened = project::ProjectUi::load(Some(state.clone()));
    assert_eq!(reopened.open.len(), 1);
    assert!(reopened.records().is_empty(), "nothing of the folder is read at load");
    app.update(visual, |this, cx| {
        this.projects = reopened;
        this.rescan_projects(cx);
    });
    wait_until(visual, "the scan to end", |visual| app.read_with(visual, |this, _| this.projects.idle()));
    project_settle(&app, visual);
    let (trusted, names) = app.read_with(visual, |this, _| (this.projects.open[0].trusted, this.projects.records().into_iter().map(|record| record.name).collect::<Vec<_>>()));
    assert!(trusted);
    assert_eq!(names, ["Orders", "Reports"]);
    // A state file that cannot be read is reported and never written over.
    std::fs::write(&state, "{ not json").unwrap();
    let damaged = project::ProjectUi::load(Some(state.clone()));
    assert!(damaged.open.is_empty() && damaged.load_error.is_some());
    assert_eq!(std::fs::read_to_string(&state).unwrap(), "{ not json");
    // A folder that went away is not opened: the first scan finds it gone and drops it.
    project_remove(&app, visual, &dir);
    std::fs::write(&state, serde_json::json!({ "open": [project_key_of_missing(&dir)] }).to_string()).unwrap();
    app.update(visual, |this, cx| {
        this.projects = project::ProjectUi::load(Some(state));
        assert_eq!(this.projects.open.len(), 1, "remembered, until it is looked at");
        this.rescan_projects(cx);
    });
    wait_until(visual, "the scan to end", |visual| app.read_with(visual, |this, _| this.projects.idle()));
    assert!(app.read_with(visual, |this, _| this.projects.open.is_empty()));
}

fn project_key_of_missing(dir: &std::path::Path) -> String {
    dir.to_string_lossy().into_owned()
}

#[gpui::test]
fn project_clicking_a_query_opens_a_tab_bound_to_its_file_and_to_the_connection_its_first_line_names(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let reports = project_connection_id(&app, visual, "Reports");

    project_click(&app, visual, "daily.sql");
    wait_until(visual, "the query's tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.file.is_some())));
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().clone());
    assert_eq!(tab.file.as_ref().unwrap().path, std::fs::canonicalize(&dir).unwrap().join("queries/daily.sql"), "bound to the file, so Save writes it");
    assert_eq!(tab.connection_id, reports, "`-- tablex: connection=reports` binds it to the project's connection");
    assert_eq!(tab.sql, "-- tablex: connection=reports\nselect 1;\n");
    assert!(!tab.has_unsaved_file());
    // Clicking it again finds the tab it is in.
    let tabs = app.read_with(visual, |this, _| this.workspace.tabs().len());
    project_click(&app, visual, "daily.sql");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().len()), tabs);

    // A query that names no connection opens on the one that is selected in the tree.
    let orders = project_connection_id(&app, visual, "Orders");
    project_click(&app, visual, "Orders");
    project_click(&app, visual, "loose.sql");
    wait_until(visual, "the second tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.title == "loose.sql")));
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().connection_id.clone()), orders);

    // A name that is not in the project says so (the file still opens).
    project_write(&dir, "queries/stray.sql", "-- tablex: connection=nowhere\nselect 4;\n");
    app.update(visual, |this, cx| this.rescan_projects(cx));
    wait_until(visual, "the new file in the tree", |visual| project_has_row(&app, visual, "stray.sql"));
    project_click(&app, visual, "stray.sql");
    wait_until(visual, "the third tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.title == "stray.sql")));
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_new_query_writes_a_file_into_queries_bound_to_the_selected_connection(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    project_click(&app, visual, "Reports");
    let key = project_key(&dir);
    app.update(visual, |this, cx| this.new_project_query(&key, None, cx));
    let first = dir.join("queries/query.sql");
    assert_eq!(std::fs::read_to_string(&first).unwrap(), "-- tablex: connection=reports\n\n");
    wait_until(visual, "its tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.title == "query.sql")));
    // In a folder of the tree, and never over a file that is there.
    app.update(visual, |this, cx| this.new_project_query(&key, Some("queries/team"), cx));
    app.update(visual, |this, cx| this.new_project_query(&key, Some("queries/team"), cx));
    assert!(dir.join("queries/team/query.sql").exists() && dir.join("queries/team/query-2.sql").exists());
    // A path outside queries/ is not honoured.
    app.update(visual, |this, cx| this.new_project_query(&key, Some("connections"), cx));
    assert!(!dir.join("connections/query.sql").exists() && dir.join("queries/query-2.sql").exists());
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_a_file_changed_on_disk_updates_the_sidebar_when_the_window_comes_back(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    assert!(!project_has_row(&app, visual, "fresh.sql") && !project_has_row(&app, visual, "Billing"));

    // `git pull` or another editor: a query and a connection appear, another query goes.
    project_write(&dir, "queries/fresh.sql", "select 5;\n");
    project_write(&dir, "connections/billing.toml", "name = \"Billing\"\ntype = \"sqlite\"\npath = \"billing.db\"\n");
    std::fs::remove_file(dir.join("queries/loose.sql")).unwrap();
    visual.cx.add_empty_window().update(|window, _| window.activate_window());
    project_settle(&app, visual);
    visual.update(|window, _| window.activate_window());
    wait_until(visual, "the sidebar to follow the folder", |visual| project_has_row(&app, visual, "fresh.sql") && project_has_row(&app, visual, "Billing"));
    assert!(!project_has_row(&app, visual, "loose.sql"));
    assert!(app.read_with(visual, |this, _| this.saved_connections.iter().any(|saved| saved.name == "Billing")), "and so does the connection list");

    // A connection file that goes away takes its row with it.
    std::fs::remove_file(dir.join("connections/billing.toml")).unwrap();
    app.update(visual, |this, cx| this.rescan_projects(cx));
    wait_until(visual, "the connection to go", |visual| !project_has_row(&app, visual, "Billing"));
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_a_query_tab_with_unsaved_edits_whose_file_changed_gets_the_file_changed_prompt(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    project_click(&app, visual, "loose.sql");
    wait_until(visual, "the tab", |visual| app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.file.is_some())));
    project_settle(&app, visual);
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    app.update(visual, |this, cx| {
        this.workspace.tab_mut(tab).unwrap().sql = "select 2; -- my edit".into();
        cx.notify();
    });
    project_write(&dir, "queries/loose.sql", "select 22; -- somebody else\n");
    visual.cx.add_empty_window().update(|window, _| window.activate_window());
    project_settle(&app, visual);
    visual.update(|window, _| window.activate_window());
    wait_until(visual, "the banner", |visual| visual.debug_bounds("file-changed-banner").is_some());
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_add_to_project_writes_a_file_without_secrets_and_leaves_the_stored_connection_alone(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let id = uuid::Uuid::new_v4().to_string().to_uppercase();
    let mut record = engine_connect::records::tests_record_for(&id);
    record.name = "Warehouse".into();
    record.uri = "postgresql://analyst:hunter2@warehouse.example.com:5432/dw?sslmode=require&password=hunter3&application_name=x".into();
    record.save_password = true;
    record.network_settings_json = serde_json::json!({"ssh": {"isEnabled": true, "host": "bastion.example.com", "port": "22", "user": "deploy", "password": "sshsecret42", "authMethod": "password"}}).to_string();
    engine_storage::connection::upsert_connection(&record).unwrap();
    app.update(visual, |this, _| {
        use engine_connect::credentials::CredentialStore as _;
        this.connection_ui.credentials.save(crate::credentials::SecretKind::Database, &id, "hunter2").unwrap();
    });

    let key = project_key(&dir);
    app.update(visual, |this, cx| this.add_connection_to_project(&id.to_lowercase(), &key, cx));
    project_settle(&app, visual);
    let text = std::fs::read_to_string(dir.join("connections/warehouse.toml")).unwrap();
    for secret in ["hunter2", "hunter3", "sshsecret42"] {
        assert!(!text.contains(secret), "{secret} leaked into the project file:\n{text}");
    }
    assert!(text.contains("host = \"warehouse.example.com\"") && text.contains("user = \"analyst\"") && text.contains("[ssh]") && text.contains("bastion.example.com"), "{text}");
    // It is a connection of the project now; the stored one is as it was, and its password is still where it was.
    assert!(project_has_row(&app, visual, "Warehouse"));
    let stored = engine_storage::connection::get_connection(&id).unwrap().unwrap();
    assert_eq!((&stored.name, &stored.uri, stored.save_password), (&record.name, &record.uri, true));
    let in_store = app.read_with(visual, |this, _| project_secret(this, &id));
    assert_eq!(in_store.as_deref(), Some("hunter2"));
    // Nothing of the project's connection was written to the connection database either.
    let project_id = project_connection_id(&app, visual, "Warehouse");
    assert_ne!(project_id.to_uppercase(), id);
    assert!(engine_storage::connection::get_connection(&project_id.to_uppercase()).unwrap().is_none());
    engine_storage::connection::delete_connection(&id).unwrap();
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_an_untrusted_project_blocks_its_tunnel_and_a_connect_asks_first(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_write(
        &dir,
        "connections/private.toml",
        "name = \"Private\"\ntype = \"postgresql\"\nhost = \"db.internal\"\nport = 5432\ndatabase = \"app\"\nuser = \"dev\"\n[ssh]\nenabled = true\nhost = \"bastion.example.com\"\nuser = \"deploy\"\n",
    );
    project_open(&app, visual, &dir);
    let private = project_connection_id(&app, visual, "Private");
    let (route_on, flagged) = app.read_with(visual, |this, _| {
        let record = this.project_record(&private).unwrap();
        let settings = crate::ssh_tunnel::SshSettings::parse(&record.network_settings_json).unwrap();
        (settings.routed(), this.saved_connections.iter().find(|saved| saved.matches_id(&private)).unwrap().ssh_tunnel)
    });
    assert!(!route_on, "the tunnel is off until the folder is trusted");
    assert!(flagged, "and the connection still counts as tunnelled, so nothing can connect to it directly");
    click_debug_button(visual, "project-trust-cancel");
    project_settle(&app, visual);

    // A connect asks again, parks, opens no tunnel and no session.
    app.update(visual, |this, cx| {
        this.scenario_ui.service = None;
        this.ensure_connected(private.clone(), None, cx);
    });
    project_settle(&app, visual);
    assert_eq!(app.read_with(visual, |this, _| this.projects.opened_dialogs.clone()), ["project-trust", "project-trust"]);
    app.read_with(visual, |this, _| {
        assert!(matches!(this.sessions.status(&private), ConnectionStatus::Connecting), "parked on the question");
        assert!(this.tunnel_ui.live.is_empty() && this.driver_runtime.sessions.is_empty());
    });
    // "Not now": the connection stays disconnected and nothing was opened.
    click_debug_button(visual, "project-trust-cancel");
    project_settle(&app, visual);
    app.read_with(visual, |this, _| {
        assert!(matches!(this.sessions.status(&private), ConnectionStatus::Disconnected));
        assert!(this.tunnel_ui.live.is_empty() && this.driver_runtime.sessions.is_empty());
        assert!(!this.projects.project(&project_key(&dir)).unwrap().trusted);
    });

    // A recovery that nobody asked for (a background connect) never asks: it fails with the reason.
    app.update(visual, |this, cx| {
        this.connection_ui.background_connect = true;
        this.ensure_connected(private.clone(), None, cx);
        this.connection_ui.background_connect = false;
    });
    project_settle(&app, visual);
    let status = app.read_with(visual, |this, _| this.sessions.status(&private));
    assert!(matches!(&status, ConnectionStatus::Failed(message) if message.contains("not trusted")), "{status:?}");

    // Trusting turns the route on.
    app.update(visual, |this, cx| {
        this.sessions.disconnect(&private);
        this.ensure_connected(private.clone(), None, cx);
    });
    project_settle(&app, visual);
    click_debug_button(visual, "project-trust-ok");
    project_settle(&app, visual);
    app.read_with(visual, |this, _| {
        assert!(this.projects.project(&project_key(&dir)).unwrap().trusted);
        let record = this.project_record(&private).unwrap();
        assert!(crate::ssh_tunnel::SshSettings::parse(&record.network_settings_json).unwrap().routed());
        assert_eq!(this.project_stored_ssh(&private).map(|settings| settings.host), Some("bastion.example.com".into()), "the connector gets the route from the file");
    });
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_a_connect_fails_naming_the_environment_variable_that_is_not_set(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_write(
        &dir,
        "connections/envy.toml",
        "name = \"Envy\"\ntype = \"postgresql\"\nhost = \"${TABLEX_TEST_PROJECT_HOST_NOT_SET}\"\ndatabase = \"app\"\nuser = \"${TABLEX_TEST_PROJECT_USER:-dev}\"\n",
    );
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let envy = project_connection_id(&app, visual, "Envy");
    app.update(visual, |this, cx| {
        this.scenario_ui.service = None;
        this.ensure_connected(envy.clone(), None, cx);
    });
    project_settle(&app, visual);
    let status = app.read_with(visual, |this, _| this.sessions.status(&envy));
    assert!(
        matches!(&status, ConnectionStatus::Failed(message) if message.contains("TABLEX_TEST_PROJECT_HOST_NOT_SET") && message.contains("connections/envy.toml")),
        "{status:?}"
    );
    // A variable that has a default is no problem, and the other connections of the project are not affected.
    assert!(app.read_with(visual, |this, _| this.projects.connection(&project_connection_id_in(this, "Orders")).unwrap().1.error.is_none()));
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_a_connect_refuses_an_environment_variable_that_looks_like_a_secret_and_says_why(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_write(&dir, "connections/leak.toml", "name = \"Leak\"\ntype = \"postgresql\"\nhost = \"${TABLEX_TEST_PROJECT_API_TOKEN:-x}.example.com\"\n");
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let leak = project_connection_id(&app, visual, "Leak");
    app.update(visual, |this, cx| {
        this.scenario_ui.service = None;
        this.ensure_connected(leak.clone(), None, cx);
    });
    project_settle(&app, visual);
    let status = app.read_with(visual, |this, _| this.sessions.status(&leak));
    assert!(
        matches!(&status, ConnectionStatus::Failed(message) if message.contains("TABLEX_TEST_PROJECT_API_TOKEN") && message.contains("secret")),
        "{status:?}"
    );
    project_remove(&app, visual, &dir);
}

fn project_connection_id_in(app: &AppRoot, name: &str) -> String {
    app.saved_connections.iter().find(|saved| saved.name == name).unwrap().id.to_string()
}

#[gpui::test]
fn project_a_password_typed_for_a_project_connection_is_kept_in_the_credential_store_and_in_no_file(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_write(&dir, "connections/db.toml", "name = \"Db\"\ntype = \"postgresql\"\nhost = \"db.example.com\"\nuser = \"dev\"\ndatabase = \"app\"\n");
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let id = project_connection_id(&app, visual, "Db");
    assert!(app.read_with(visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(&id)).unwrap().expects_password()), "no saved password: the connect asks");
    // "Save password" in the password prompt.
    app.update(visual, |this, cx| {
        let saved = this.saved_connections.iter().find(|saved| saved.matches_id(&id)).cloned().unwrap();
        this.keep_typed_password(&saved, "s3cret-pw", true, cx);
    });
    project_settle(&app, visual);
    // The password is in the (fake) credential store under the project connection's id; the user's choice to keep it
    // is in their local file, which is ignored by git; the shared file has neither.
    let record_id = app.read_with(visual, |this, _| this.project_record(&id).unwrap().id);
    let loaded = pf::load(&dir).unwrap();
    assert_eq!(record_id, pf::connection_id(&loaded.id, &loaded.root, "db").to_string().to_uppercase());
    let stored = app.read_with(visual, |this, _| project_secret(this, &record_id));
    assert_eq!(stored.as_deref(), Some("s3cret-pw"));
    let local = std::fs::read_to_string(dir.join(".tablex-local/connections/db.toml")).unwrap();
    assert!(local.contains("save_password = true") && !local.contains("s3cret"), "{local}");
    assert!(!std::fs::read_to_string(dir.join("connections/db.toml")).unwrap().contains("s3cret"));
    assert!(std::fs::read_to_string(dir.join(".gitignore")).unwrap().contains(".tablex-local/"));
    assert!(app.read_with(visual, |this, _| !this.saved_connections.iter().find(|saved| saved.matches_id(&id)).unwrap().expects_password()), "it connects without asking now");
    assert!(engine_storage::connection::get_connection(&id.to_uppercase()).unwrap().is_none());
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_saving_a_project_connection_whose_file_cannot_be_written_back_saves_nothing(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    // A host with a space: the row lists, but its URI does not parse, so the file cannot be written back.
    project_write(&dir, "connections/odd.toml", "name = \"Odd\"\ntype = \"postgresql\"\nhost = \"db 1\"\n");
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let id = project_connection_id(&app, visual, "Odd");
    let before = std::fs::read_to_string(dir.join("connections/odd.toml")).unwrap();
    let (save, original, saved) = app.read_with(visual, |this, _| {
        (this.project_save_of(&id), this.project_record(&id).unwrap(), this.saved_connections.iter().find(|saved| saved.matches_id(&id)).cloned().unwrap())
    });
    let save = save.expect("it is a project connection");
    assert!(save.is_err(), "no file to write back to");
    let form = crate::connection_form::ConnectionFormState::from_saved(&saved);
    let store = app.read_with(visual, |this, _| this.connection_ui.credentials.clone());
    let error = connection_ui::save_form_record(&form, original.clone(), Some(&original), &store, Some(&save), true).unwrap_err();
    assert_eq!(error, save.err().unwrap());
    assert!(error.contains("Nothing was saved"), "{error}");
    assert!(engine_storage::connection::get_connection(&id.to_uppercase()).unwrap().is_none(), "nothing falls back to the connection database");
    assert_eq!(std::fs::read_to_string(dir.join("connections/odd.toml")).unwrap(), before);
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_editing_a_project_connection_writes_its_file_and_not_the_connection_database(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_write(
        &dir,
        "connections/db.toml",
        "name = \"Db\"\ntype = \"postgresql\"\nhost = \"${DB_HOST:-db.example.com}\"\nuser = \"dev\"\ndatabase = \"app\"\ncustom = \"kept\"\n",
    );
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let id = project_connection_id(&app, visual, "Db");
    let before = std::fs::read_to_string(dir.join("connections/db.toml")).unwrap();
    // What the dialog does on Save: the record of the form, written through the project's save.
    let (save, original, saved) = app.read_with(visual, |this, _| {
        (this.project_save_of(&id).unwrap().unwrap(), this.project_record(&id).unwrap(), this.saved_connections.iter().find(|saved| saved.matches_id(&id)).cloned().unwrap())
    });
    let mut record = original.clone();
    record.uri = record.uri.replace("/app", "/app_v2");
    record.color_hex = "#00FF00".into();
    let form = crate::connection_form::ConnectionFormState::from_saved(&saved);
    let store = app.read_with(visual, |this, _| this.connection_ui.credentials.clone());
    save.save(&form, record, Some(&original), &store, true).unwrap();
    let after = std::fs::read_to_string(dir.join("connections/db.toml")).unwrap();
    assert!(after.contains("database = \"app_v2\"") && after.contains("color = \"#00FF00\""), "{after}");
    assert!(after.contains("host = \"${DB_HOST:-db.example.com}\"") && after.contains("custom = \"kept\""), "the reference and the unknown key stay:\n{after}");
    assert_ne!(before, after);
    app.update(visual, |this, cx| this.project_saved(&id, cx));
    project_settle(&app, visual);
    assert!(app.read_with(visual, |this, _| this.saved_connections.iter().find(|saved| saved.matches_id(&id)).unwrap().uri.contains("/app_v2")));
    assert!(engine_storage::connection::get_connection(&id.to_uppercase()).unwrap().is_none(), "the connection database is not touched");

    // Removing the connection deletes its file.
    app.update(visual, |this, cx| {
        this.scenario_ui.service = None;
        this.delete_connection(&id, cx).unwrap();
    });
    project_settle(&app, visual);
    assert!(!dir.join("connections/db.toml").exists());
    assert!(!project_has_row(&app, visual, "Db"));
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_a_newer_format_opens_read_only_with_a_message_and_is_never_written(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("tablex-project-{}", uuid::Uuid::new_v4()));
    project_write(&dir, pf::MANIFEST_FILE, "name = \"Future\"\nformat = 2\nnew_key = 1\n");
    project_write(&dir, "connections/a.toml", "name = \"A\"\ntype = \"sqlite\"\npath = \"a.db\"\nnew_option = \"x\"\n");
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let header = project_rows(&app, visual).into_iter().find(|(id, _, _)| matches!(id, NavigatorNodeId::ProjectSection { .. })).unwrap();
    assert!(header.1.contains("read-only"), "{}", header.1);
    assert!(project_has_row(&app, visual, "A"), "its connections are listed");
    let key = project_key(&dir);
    app.update(visual, |this, cx| this.new_project_query(&key, None, cx));
    assert!(!dir.join("queries").exists(), "no file is written into a project of a newer format");
    assert!(pf::add_connection(&dir, "x", &pf::ConnectionFile { kind: Some("sqlite".into()), path: Some("x.db".into()), ..Default::default() }).is_err());
    assert!(std::fs::read_to_string(dir.join(pf::MANIFEST_FILE)).unwrap().contains("new_key = 1"));
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_a_connections_folder_with_too_many_files_says_it_is_cut_off(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    for n in 0..=pf::MAX_CONNECTIONS {
        project_write(&dir, &format!("connections/extra-{n:04}.toml"), "type = \"sqlite\"\npath = \"a.db\"\n");
    }
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    let header = project_rows(&app, visual).into_iter().find(|(id, _, _)| matches!(id, NavigatorNodeId::ProjectSection { .. })).unwrap();
    assert!(header.1.contains(&format!("only the first {} connections are read", pf::MAX_CONNECTIONS)), "{}", header.1);
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_a_broken_connection_file_is_listed_with_its_reason_and_the_others_still_work(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_write(&dir, "connections/broken.toml", "type = [unclosed");
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    assert!(project_has_row(&app, visual, "broken") && project_has_row(&app, visual, "Orders"));
    let broken = project_connection_id(&app, visual, "broken");
    app.update(visual, |this, cx| {
        this.scenario_ui.service = None;
        this.ensure_connected(broken.clone(), None, cx);
    });
    project_settle(&app, visual);
    assert!(matches!(app.read_with(visual, |this, _| this.sessions.status(&broken)), ConnectionStatus::Failed(_)));
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_the_welcome_page_and_the_file_menu_open_and_make_projects(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    app.update(visual, |this, cx| {
        let welcome = this.workspace.open_welcome_tab();
        this.workspace.activate_tab(welcome);
        cx.notify();
    });
    project_settle(&app, visual);
    assert!(rendered(visual, "welcome-open-project".into()) && rendered(visual, "welcome-new-project".into()));
    // A project that was open before and is not now is offered, and one click opens it.
    let dir = project_folder();
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    app.update(visual, |this, cx| this.close_project(&project_key(&dir), cx));
    project_settle(&app, visual);
    assert!(rendered(visual, "welcome-recent-project-0".into()));
    click_debug_button(visual, "welcome-recent-project-0");
    wait_until(visual, "the project to open again", |visual| project_has_row(&app, visual, "Orders"));
    // The menu bar and the palette have both commands.
    assert!(app.read_with(visual, |this, _| this.projects.open.len() == 1));
    let titles: Vec<_> = crate::app::menus::build()[1].items.iter().filter_map(|item| match item {
        gpui::MenuItem::Action { name, .. } => Some(name.to_string()),
        _ => None,
    }).collect();
    assert!(titles.contains(&"Open Project Folder…".to_owned()) && titles.contains(&"New Project…".to_owned()), "{titles:?}");
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_new_project_makes_the_layout_opens_it_trusted_and_ignores_the_local_folder(cx: &mut TestAppContext) {
    let (app, visual, state) = project_app(cx);
    let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("tablex-project-{}", uuid::Uuid::new_v4()));
    app.update(visual, |this, cx| this.create_project_at(dir.clone(), cx));
    wait_until(visual, "the project to open", |visual| app.read_with(visual, |this, _| this.projects.open.len() == 1));
    project_settle(&app, visual);
    assert!(dir.join(pf::MANIFEST_FILE).exists() && dir.join("connections").is_dir() && dir.join("queries").is_dir());
    assert!(std::fs::read_to_string(dir.join(".gitignore")).unwrap().lines().any(|line| line == ".tablex-local/"));
    assert!(app.read_with(visual, |this, _| this.projects.opened_dialogs.is_empty()), "the user's own new folder is not asked about");
    assert!(pf::ProjectsState::load(&state).unwrap().is_trusted(std::path::Path::new(&project_key(&dir)), None));
    project_remove(&app, visual, &dir);
}

// ---- the Git panel ---------------------------------------------------------------------------------------------------

fn project_git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn project_header(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> String {
    project_rows(app, visual).into_iter().find(|(id, _, _)| matches!(id, NavigatorNodeId::ProjectSection { .. })).map(|(_, label, _)| label).unwrap_or_default()
}

/// A bare remote, a clone of it with the project in `db/`, and a second clone that plays a teammate.
fn project_repos() -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let root = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("tablex-project-git-{}", uuid::Uuid::new_v4()));
    let (remote, mine, theirs) = (root.join("remote.git"), root.join("mine"), root.join("theirs"));
    std::fs::create_dir_all(&remote).unwrap();
    project_git(&remote, &["init", "--bare", "-b", "main"]);
    std::fs::create_dir_all(&mine).unwrap();
    project_git(&mine, &["init", "-b", "main"]);
    project_git(&mine, &["config", "user.name", "Test"]);
    project_git(&mine, &["config", "user.email", "test@example.invalid"]);
    project_git(&mine, &["config", "commit.gpgsign", "false"]);
    // `canonicalize` gives `\\?\C:\...` on Windows, which git reads as a host name: the remote is named without the prefix.
    let remote_url = remote.to_str().unwrap().trim_start_matches(r"\\?\");
    project_git(&mine, &["remote", "add", "origin", remote_url]);
    let project = mine.join("db");
    pf::create(&project, "Team DB").unwrap();
    project_write(&project, "queries/a.sql", "select 1;\n");
    project_git(&mine, &["add", "-A"]);
    project_git(&mine, &["commit", "-m", "first"]);
    project_git(&mine, &["push", "-u", "origin", "main"]);
    project_git(&root, &["clone", remote_url, "theirs"]);
    project_git(&theirs, &["config", "user.name", "Mate"]);
    project_git(&theirs, &["config", "user.email", "mate@example.invalid"]);
    project_git(&theirs, &["config", "commit.gpgsign", "false"]);
    (root, remote, project, theirs)
}

#[gpui::test]
fn project_git_panel_shows_the_branch_and_the_counts_and_pull_commit_and_push_work(cx: &mut TestAppContext) {
    if !project_have_git() {
        eprintln!("no git on the PATH: skipped");
        return;
    }
    let (app, visual, _) = project_app(cx);
    let (root, _remote, project, theirs) = project_repos();
    project_trust(&app, visual, &project);
    app.update(visual, |this, cx| this.open_project_at(project.clone(), cx));
    wait_until(visual, "the Git state", |visual| project_header(&app, visual).contains("main"));
    let header = project_header(&app, visual);
    assert!(header.contains("↑0 ↓0") && !header.contains("changed"), "{header}");

    // A teammate pushes: after Refresh the header says one commit behind, and Pull brings it in (fast-forward only).
    project_write(&theirs, "db/queries/b.sql", "select 2;\n");
    project_git(&theirs, &["add", "-A"]);
    project_git(&theirs, &["commit", "-m", "mate"]);
    project_git(&theirs, &["push"]);
    project_git(&project, &["fetch"]);
    let key = project_key(&project);
    app.update(visual, |this, cx| this.run_project_git(&key, project::GitOp::Refresh, cx));
    wait_until(visual, "one commit behind", |visual| project_header(&app, visual).contains("↓1"));
    app.update(visual, |this, cx| this.run_project_git(&key, project::GitOp::Pull, cx));
    wait_until(visual, "the pull and the new query in the tree", |visual| project_has_row(&app, visual, "b.sql") && project_header(&app, visual).contains("↓0"));

    // Local edits are counted (only the project's files), and the Commit dialog lists them and asks for a message.
    project_write(&project, "queries/c.sql", "select 3;\n");
    project_write(&project, "queries/a.sql", "select 11;\n");
    project_write(&root.join("mine"), "outside.txt", "not the project's");
    app.update(visual, |this, cx| this.run_project_git(&key, project::GitOp::Refresh, cx));
    wait_until(visual, "two changed files", |visual| project_header(&app, visual).contains("2 changed"));
    app.update(visual, |this, cx| this.open_commit_dialog(&key, cx));
    wait_until(visual, "the commit dialog", |visual| visual.debug_bounds("project-commit-files").is_some());
    assert!(visual.debug_bounds("project-commit-message").is_some());
    // No message: the dialog asks again and nothing is committed.
    click_debug_button(visual, "project-commit-ok");
    wait_until(visual, "the dialog again", |visual| app.read_with(visual, |this, _| this.projects.opened_dialogs.iter().filter(|d| **d == "project-commit").count() == 2));
    assert_eq!(project_git(&project, &["log", "--format=%s"]).lines().count(), 2, "still first + mate");
    visual.simulate_input("add c and change a");
    click_debug_button(visual, "project-commit-ok");
    wait_until(visual, "the commit", |visual| project_header(&app, visual).contains("↑1") && !project_header(&app, visual).contains("changed"));
    let shown = project_git(&project, &["show", "--name-only", "--format=%s", "HEAD"]);
    assert!(shown.starts_with("add c and change a") && shown.contains("db/queries/c.sql") && shown.contains("db/queries/a.sql") && !shown.contains("outside.txt"), "{shown}");
    app.update(visual, |this, cx| this.run_project_git(&key, project::GitOp::Push, cx));
    wait_until(visual, "the push", |visual| project_header(&app, visual).contains("↑0"));
    assert_eq!(project_git(&theirs, &["fetch", "--dry-run"]), "");

    // A pull that cannot fast-forward fails with git's own words in the error log, and changes nothing.
    project_git(&theirs, &["pull", "--ff-only"]);
    project_write(&theirs, "db/queries/d.sql", "select 4;\n");
    project_git(&theirs, &["add", "-A"]);
    project_git(&theirs, &["commit", "-m", "mate again"]);
    project_git(&theirs, &["push"]);
    project_write(&project, "queries/e.sql", "select 5;\n");
    project_git(&project, &["add", "-A"]);
    project_git(&project, &["commit", "-m", "mine again"]);
    project_git(&project, &["fetch"]);
    let head = project_git(&project, &["rev-parse", "HEAD"]);
    app.update(visual, |this, cx| this.run_project_git(&key, project::GitOp::Pull, cx));
    wait_until(visual, "the failure in the error log", |visual| app.read_with(visual, |this, _| project_log(this).contains("git pull failed")));
    assert_eq!(project_git(&project, &["rev-parse", "HEAD"]), head);
    project_remove(&app, visual, &root);
}

#[gpui::test]
fn project_a_folder_outside_a_repository_has_no_git_panel_and_no_error(cx: &mut TestAppContext) {
    let (app, visual, _) = project_app(cx);
    let dir = project_folder();
    project_trust(&app, visual, &dir);
    project_open(&app, visual, &dir);
    project_settle(&app, visual);
    app.read_with(visual, |this, _| {
        let open = this.projects.project(&project_key(&dir)).unwrap();
        assert!(open.git.is_none(), "not in a work tree: nothing to show");
        assert!(!project_log(this).contains("git"), "{}", project_log(this));
    });
    assert!(!project_header(&app, visual).contains('↑'));
    project_remove(&app, visual, &dir);
}

#[gpui::test]
fn project_snippets_folder_is_offered_while_the_project_is_open(cx: &mut TestAppContext) {
    let (app, visual, _state) = project_app(cx);
    let dir = project_folder();
    project_write(&dir, "snippets/top10.sql", "-- name: Top ten\nselect * from orders limit 10;\n");
    project_open(&app, visual, &dir);
    let prefixes = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| this.snippets.all.iter().map(|snippet| snippet.prefix.clone()).collect::<Vec<_>>())
    };
    assert_eq!(prefixes(&app, visual), ["top10"]);
    // A pull that adds a snippet shows at the next scan.
    project_write(&dir, "snippets/top5.sql", "select 5;\n");
    app.update(visual, |this, cx| this.rescan_projects(cx));
    wait_until(visual, "the new snippet", |visual| prefixes(&app, visual).len() == 2);
    assert_eq!(prefixes(&app, visual), ["top10", "top5"]);
    // Closing the project takes its snippets away.
    app.update(visual, |this, cx| this.close_project(&project_key(&dir), cx));
    assert!(prefixes(&app, visual).is_empty());
}
