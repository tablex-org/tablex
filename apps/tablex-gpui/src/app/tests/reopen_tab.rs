// Reopen Closed Tab (Cmd+Shift+T, the palette): closed tabs come back newest first with their text,
// data tabs reload, a bounded history, tabs of a deleted connection are skipped, and an empty
// history does nothing. Driven by real keystrokes on the production theme and `Root`.

fn ro_chord() -> String {
    sql_chord("workspace.reopen_closed_tab")
}

/// Keyboard focus on the app root, as it is after a tab went away: the chord is an app action.
fn ro_focus_root(rig: &mut ExplainRig<'_>) {
    rig.visual.update(|window, cx| {
        rig.app.update(cx, |this, cx| this.sidebar.focus.focus(window, cx));
    });
    settle(rig.visual);
}

fn ro_press(rig: &mut ExplainRig<'_>, keys: &str) {
    ro_focus_root(rig);
    rig.visual.simulate_keystrokes(keys);
    settle(rig.visual);
}

fn ro_titles(rig: &ExplainRig<'_>) -> Vec<String> {
    rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().map(|tab| tab.title.clone()).collect())
}

fn ro_active(rig: &ExplainRig<'_>) -> (u64, String, String) {
    rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().expect("an active tab");
        (tab.id, tab.title.clone(), tab.sql.clone())
    })
}

fn ro_closed(rig: &ExplainRig<'_>) -> usize {
    rig.app.read_with(rig.visual, |this, _| this.shell.closed_tabs.len())
}

fn ro_open(rig: &mut ExplainRig<'_>, title: &str, connection: &str) -> u64 {
    let (title, connection) = (title.to_owned(), connection.to_owned());
    let tab = rig.app.update(rig.visual, |this, cx| {
        let tab = this
            .workspace
            .open_query_tab_with_metadata(title, TabMetadata { connection_id: connection, ..Default::default() });
        cx.notify();
        tab
    });
    settle(rig.visual);
    tab
}

#[gpui::test]
fn the_chord_brings_back_a_closed_sql_tab_with_the_text_typed_in_it(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let other = rig.tab(ConnectionKind::Postgres, "");
    let tab = rig.tab(ConnectionKind::Postgres, "");
    sql_select(&mut rig, tab, 0..0);
    rig.visual.simulate_input("SELECT 42 -- typed, never saved");
    settle(rig.visual);
    assert_eq!(sql_tab_text(&rig, tab), "SELECT 42 -- typed, never saved");
    let before = ro_titles(&rig).len();

    rig.visual.simulate_keystrokes(&sql_primary("w"));
    settle(rig.visual);
    assert_eq!(ro_titles(&rig).len(), before - 1, "the tab closed");
    assert_eq!(ro_active(&rig).0, other, "its neighbour took over");

    ro_press(&mut rig, &ro_chord());
    let (reopened, title, sql) = ro_active(&rig);
    assert_ne!(reopened, other);
    assert_eq!(title, "SQL");
    assert_eq!(sql, "SELECT 42 -- typed, never saved", "the text is back as it was");
    assert_eq!(ro_titles(&rig).len(), before, "one tab again");
    assert_eq!(sql_text(&rig, reopened), "SELECT 42 -- typed, never saved", "and so is the editor");
    assert_eq!(ro_closed(&rig), 0);
}

#[gpui::test]
fn repeated_presses_walk_back_through_the_closed_tabs(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let first = rig.tab(ConnectionKind::Postgres, "select 1");
    let second = rig.tab(ConnectionKind::Postgres, "select 2");
    for (tab, title) in [(first, "First"), (second, "Second")] {
        rig.app.update(rig.visual, |this, cx| {
            this.workspace.rename_tab(tab, title);
            this.activate_tab_ui(tab, cx);
        });
        settle(rig.visual);
        ro_press(&mut rig, &sql_primary("w"));
    }
    assert!(!ro_titles(&rig).iter().any(|title| title == "First" || title == "Second"));

    ro_press(&mut rig, &ro_chord());
    let (_, title, sql) = ro_active(&rig);
    assert_eq!((title.as_str(), sql.as_str()), ("Second", "select 2"), "the last closed comes first");
    ro_press(&mut rig, &ro_chord());
    let (_, title, sql) = ro_active(&rig);
    assert_eq!((title.as_str(), sql.as_str()), ("First", "select 1"), "then the one before");
}

#[gpui::test]
fn closing_others_and_closing_all_are_remembered_too(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tabs: Vec<u64> = (0..3).map(|n| ro_open(&mut rig, &format!("T{n}"), "")).collect();
    rig.app.update(rig.visual, |this, cx| this.close_tabs_now(&tabs, None, cx));
    settle(rig.visual);
    assert_eq!(ro_closed(&rig), 3);
    for title in ["T2", "T1", "T0"] {
        ro_press(&mut rig, &ro_chord());
        assert_eq!(ro_active(&rig).1, title);
    }
}

#[gpui::test]
fn only_twenty_closed_tabs_are_kept(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tabs: Vec<u64> = (0..25).map(|n| ro_open(&mut rig, &format!("T{n}"), "")).collect();
    rig.app.update(rig.visual, |this, cx| this.close_tabs_now(&tabs, None, cx));
    settle(rig.visual);
    assert_eq!(ro_closed(&rig), 20, "the oldest five were dropped");
    for n in (5..25).rev() {
        ro_press(&mut rig, &ro_chord());
        assert_eq!(ro_active(&rig).1, format!("T{n}"));
    }
    let open = ro_titles(&rig);
    ro_press(&mut rig, &ro_chord());
    assert_eq!(ro_titles(&rig), open, "T0 to T4 are gone for good");
}

#[gpui::test]
fn a_tab_of_a_deleted_connection_is_skipped(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let kept = rig.tab(ConnectionKind::Postgres, "select 'kept'");
    let gone = rig.tab(ConnectionKind::Mysql, "select 'gone'");
    for tab in [kept, gone] {
        rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(tab, cx));
        settle(rig.visual);
        ro_press(&mut rig, &sql_primary("w"));
    }
    // The newest closed tab's connection is deleted.
    rig.app.update(rig.visual, |this, _| {
        this.saved_connections.pop();
    });

    ro_press(&mut rig, &ro_chord());
    assert_eq!(ro_active(&rig).2, "select 'kept'", "the tab of the deleted connection was passed over");
    assert_eq!(ro_closed(&rig), 0, "and dropped");
    let open = ro_titles(&rig);
    ro_press(&mut rig, &ro_chord());
    assert_eq!(ro_titles(&rig), open);
}

#[gpui::test]
fn the_palette_entry_reopens_the_last_closed_tab(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "select 'from the palette'");
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.rename_tab(tab, "Palette tab");
        cx.notify();
    });
    ro_press(&mut rig, &sql_primary("w"));
    assert!(!ro_titles(&rig).iter().any(|title| title == "Palette tab"));

    palette_open(rig.visual);
    palette_type(rig.visual, "reopen closed");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    let (_, title, sql) = ro_active(&rig);
    assert_eq!((title.as_str(), sql.as_str()), ("Palette tab", "select 'from the palette'"));
    assert!(!palette_is_open(rig.visual), "the palette closed");
}

#[gpui::test]
fn the_chord_with_nothing_closed_does_nothing(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    rig.tab(ConnectionKind::Postgres, "select 1");
    let (open, active) = (ro_titles(&rig), ro_active(&rig));
    let errors = rig.app.read_with(rig.visual, |this, _| this.error_log.log.len());

    ro_press(&mut rig, &ro_chord());
    assert_eq!(ro_titles(&rig), open);
    assert_eq!(ro_active(&rig), active);
    assert!(!rig.visual.update(|window, cx| window.has_active_dialog(cx)), "no dialog");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.error_log.log.len()), errors, "no error");
}

#[gpui::test]
fn a_table_tab_reloads_its_rows_and_a_file_tab_keeps_its_unsaved_text(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let connection = rig.app.read_with(rig.visual, |this, _| this.saved_connections.len());
    rig.tab(ConnectionKind::Postgres, "");
    let connection_id = rig.app.read_with(rig.visual, |this, _| this.saved_connections[connection].id.to_string());
    let table = rig.app.update(rig.visual, |this, cx| {
        let tab = this.workspace.open_query_tab_with_metadata(
            "orders",
            TabMetadata {
                connection_id: connection_id.clone(),
                database: "warehouse".into(),
                schema: Some("public".into()),
                collection: "orders".into(),
                query_mode: Some(QueryMode::SqlTable),
                ..Default::default()
            },
        );
        this.workspace.tab_mut(tab).unwrap().applied_where = "id > 3".into();
        this.workspace.tab_mut(tab).unwrap().table_where = "id > 3".into();
        cx.notify();
        tab
    });
    let file = rig.app.update(rig.visual, |this, cx| {
        let tab = this
            .workspace
            .open_query_tab_with_metadata("report.sql", TabMetadata { connection_id: connection_id.clone(), ..Default::default() });
        let entry = this.workspace.tab_mut(tab).unwrap();
        entry.sql = "select edited".into();
        entry.file = Some(crate::workspace::SqlFile::new("/tmp/report.sql".into(), "select on_disk".into()));
        cx.notify();
        tab
    });
    settle(rig.visual);
    rig.app.update(rig.visual, |this, cx| {
        this.close_tab(file, cx);
        this.close_tab(table, cx);
    });

    ro_press(&mut rig, &ro_chord());
    let (reopened, title, _) = ro_active(&rig);
    assert_eq!(title, "orders");
    rig.wait_failed(reopened);
    let sql = rig.failed_sql(reopened).expect("the table was read again");
    assert!(sql.contains("orders") && sql.contains("id > 3"), "{sql}");

    ro_press(&mut rig, &ro_chord());
    rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        assert_eq!(tab.title, "report.sql");
        assert_eq!(tab.sql, "select edited");
        assert!(tab.has_unsaved_file(), "still unsaved against the file");
    });
}

#[gpui::test]
fn wizard_and_utility_tabs_are_remembered_too(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    rig.tab(ConnectionKind::Postgres, "");
    let id = rig.app.read_with(rig.visual, |this, _| this.saved_connections.last().unwrap().id.to_string());
    let tabs = rig.app.update(rig.visual, |this, _| {
        vec![
            this.workspace.open_import_tab(&id, "db", Some("public"), "Import"),
            this.workspace.open_transfer_tab(&id, "db", Some("public"), "Transfer"),
            this.workspace.open_file_run_tab(&id, "db", Some("public"), "Run file"),
            this.workspace.open_backup_tab(false, &id, "db", Some("public"), "Backup"),
            this.workspace.open_backup_tab(true, &id, "db", Some("public"), "Restore"),
            this.workspace.open_accounts_tab(&id, "Users"),
            this.workspace.open_process_list_tab(&id, "Process List"),
            this.workspace.open_driver_manager_tab(),
            this.workspace.open_settings_tab(),
        ]
    });
    rig.app.update(rig.visual, |this, cx| {
        for tab in tabs {
            this.close_tab(tab, cx);
        }
    });
    assert_eq!(ro_closed(&rig), 9, "each of them can come back");
}

/// The chord after the app closed tabs on its own: nothing comes back, and nothing was remembered.
fn ro_nothing_reopens(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    let titles = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| -> Vec<String> {
        app.read_with(visual, |this, _| this.workspace.tabs().iter().map(|tab| tab.title.clone()).collect())
    };
    assert_eq!(app.read_with(visual, |this, _| this.shell.closed_tabs.len()), 0, "the app's own closes are not remembered");
    let open = titles(app, visual);
    // What the chord runs (the chord itself is driven by the tests above).
    visual.update(|window, cx| app.update(cx, |this, cx| this.reopen_closed_tab(window, cx)));
    settle(visual);
    assert_eq!(titles(app, visual), open, "reopening brings nothing back");
}

/// Opens the table-data tab `name` of a Postgres connection (what the navigator's double click does).
fn ro_table_tab(rig: &mut ExplainRig<'_>, connection: &str, name: &str) -> u64 {
    let (connection, name) = (connection.to_owned(), name.to_owned());
    let tab = rig.app.update(rig.visual, |this, cx| {
        let (tab, _) = this.open_sql_table_tab(&name, &connection, "warehouse", "public", &name);
        cx.notify();
        tab
    });
    settle(rig.visual);
    tab
}

#[gpui::test]
fn a_closed_file_tab_whose_file_is_open_in_another_tab_shows_that_tab_and_opens_no_second_one(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    rig.tab(ConnectionKind::Postgres, "");
    let connection = rig.app.read_with(rig.visual, |this, _| this.saved_connections.last().unwrap().id.to_string());
    let file_tab = |rig: &mut ExplainRig<'_>, text: &str| {
        let text = text.to_owned();
        let connection = connection.clone();
        rig.app.update(rig.visual, |this, cx| {
            let tab = this.workspace.open_query_tab_with_metadata("report.sql", TabMetadata { connection_id: connection, ..Default::default() });
            let entry = this.workspace.tab_mut(tab).unwrap();
            entry.sql = text;
            entry.file = Some(crate::workspace::SqlFile::new("/tmp/one-tab-per-file.sql".into(), "select on_disk".into()));
            cx.notify();
            tab
        })
    };
    let closed = file_tab(&mut rig, "select first");
    rig.app.update(rig.visual, |this, cx| this.close_tab(closed, cx));
    // The same file is opened again, in a tab of its own, and another tab is in front.
    let open = file_tab(&mut rig, "select second");
    let other = rig.tab(ConnectionKind::Postgres, "select 'other'");
    assert_eq!(ro_active(&rig).0, other);
    let tabs = ro_titles(&rig).len();

    ro_press(&mut rig, &ro_chord());
    assert_eq!(ro_active(&rig), (open, "report.sql".to_owned(), "select second".to_owned()), "the tab that has the file is shown");
    assert_eq!(ro_titles(&rig).len(), tabs, "no second tab on the file");
    assert_eq!(ro_closed(&rig), 0, "and the closed one is spent");
}

#[gpui::test]
fn a_closed_welcome_or_table_tab_that_is_open_again_shows_the_open_one(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    rig.tab(ConnectionKind::Postgres, "");
    let connection = rig.app.read_with(rig.visual, |this, _| this.saved_connections.last().unwrap().id.to_string());

    // A singleton Welcome.
    rig.app.update(rig.visual, |this, cx| {
        let welcomes: Vec<u64> = this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::Welcome).map(|tab| tab.id).collect();
        for welcome in welcomes {
            this.close_tab(welcome, cx);
        }
    });
    let welcome = rig.app.update(rig.visual, |this, _| this.workspace.open_welcome_tab());
    let other = rig.tab(ConnectionKind::Postgres, "select 'other'");
    assert_eq!(ro_active(&rig).0, other);
    let tabs = ro_titles(&rig).len();
    ro_press(&mut rig, &ro_chord());
    assert_eq!(ro_active(&rig).0, welcome, "the open Welcome is shown");
    assert_eq!(ro_titles(&rig).len(), tabs, "not a second Welcome");
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::Welcome).count()), 1);

    // A table tab: same connection, database, schema and object.
    let first = ro_table_tab(&mut rig, &connection, "orders");
    rig.app.update(rig.visual, |this, cx| this.close_tab(first, cx));
    let again = ro_table_tab(&mut rig, &connection, "orders");
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(other, cx));
    settle(rig.visual);
    let tabs = ro_titles(&rig).len();
    ro_press(&mut rig, &ro_chord());
    assert_eq!(ro_active(&rig).0, again, "the open table tab is shown");
    assert_eq!(ro_titles(&rig).len(), tabs, "not a second tab on the table");
    let tables = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.collection == "orders" && tab.query_mode.is_table_data()).count());
    assert_eq!(tables, 1);
}

/// What a user does: the tab closed by its x (or the close chord) while its editor had the focus, and
/// the chord pressed right away, with the focus wherever closing left it.
#[gpui::test]
fn the_chord_works_right_after_a_tab_was_closed_by_its_x_or_the_close_chord(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let other = rig.tab(ConnectionKind::Postgres, "select 1");
    let tab = rig.tab(ConnectionKind::Postgres, "select 2");
    sql_select(&mut rig, tab, 0..0);
    let close = Box::leak(format!("tab-close-{tab}").into_boxed_str());
    click_debug_button(rig.visual, close);
    settle(rig.visual);
    assert_eq!(ro_active(&rig).0, other, "closed by its x");
    // The app takes back a focus that went nowhere a moment after.
    rig.visual.executor().advance_clock(super::shell::IDLE_FOCUS_DELAY * 2);
    settle(rig.visual);
    rig.visual.simulate_keystrokes(&ro_chord());
    settle(rig.visual);
    assert_eq!(ro_active(&rig).2, "select 2", "back after the x");

    let (back, _, _) = ro_active(&rig);
    sql_select(&mut rig, back, 0..0);
    rig.visual.simulate_keystrokes(&sql_primary("w"));
    settle(rig.visual);
    assert_eq!(ro_active(&rig).0, other, "closed by the chord");
    rig.visual.executor().advance_clock(super::shell::IDLE_FOCUS_DELAY * 2);
    settle(rig.visual);
    rig.visual.simulate_keystrokes(&ro_chord());
    settle(rig.visual);
    assert_eq!(ro_active(&rig).2, "select 2", "back after the close chord");
}

/// User report: with the tabs grouped by connection, picking a tab by a click (no focus anywhere) and
/// closing it, the last of its group, by its x, the chord brought nothing back.
#[gpui::test]
fn the_chord_brings_back_the_last_tab_of_a_group_closed_by_its_x(cx: &mut TestAppContext) {
    use crate::sidebar_preferences::TabGroupBy;
    for rows in [false, true] {
        let (app, visual) = tb_app(cx);
        let sqlite = tb_open(&app, visual, "sq", crate::ui_fixture::SQLITE_ID, "main");
        let pg = tb_open(&app, visual, "pg", crate::ui_fixture::POSTGRES_ID, "warehouse");
        tb_set_group_by(&app, visual, TabGroupBy::Connection);
        if rows {
            app.update(visual, |this, cx| this.toggle_tab_rows(cx));
            tb_settle(visual);
        }
        app.update(visual, |this, cx| this.activate_tab_ui(pg, cx));
        tb_settle(visual);
        let close = Box::leak(format!("tab-close-{pg}").into_boxed_str());
        click_debug_button(visual, close);
        tb_settle(visual);
        let alive = app.read_with(visual, |this, _| this.workspace.tab(pg).is_some());
        assert!(!alive, "closed by its x (rows: {rows})");
        visual.executor().advance_clock(super::shell::IDLE_FOCUS_DELAY * 2);
        tb_settle(visual);
        visual.simulate_keystrokes(&ro_chord());
        tb_settle(visual);
        let active = app.read_with(visual, |this, _| this.workspace.active_tab().map(|tab| (tab.title.clone(), tab.connection_id.clone())));
        assert_eq!(active, Some(("pg".to_string(), crate::ui_fixture::POSTGRES_ID.to_string())), "the group's tab is back (rows: {rows})");
        let _ = sqlite;
    }
}

// ---- the tabs the session leaves out: reopened through their own openers ------------------------------

/// Closes `tab` by its x and lets the app take back the keyboard focus a close left nowhere.
fn ro_x_close(visual: &mut gpui::VisualTestContext, tab: u64) {
    let close: &'static str = Box::leak(format!("tab-close-{tab}").into_boxed_str());
    click_debug_button(visual, close);
    settle(visual);
    visual.executor().advance_clock(super::shell::IDLE_FOCUS_DELAY * 2);
    settle(visual);
}

/// The app's key bindings and an active window: what `ExplainRig` gives, for the apps that are not one.
fn ro_keys(visual: &mut gpui::VisualTestContext) {
    visual.update(|window, cx| {
        actions::bind_keys(cx);
        window.activate_window();
    });
}

fn ro_chord_pressed(visual: &mut gpui::VisualTestContext) {
    visual.simulate_keystrokes(&ro_chord());
    settle(visual);
}

fn ro_active_kind(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> (u64, TabKind) {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("an active tab");
        (tab.id, tab.kind)
    })
}

fn ro_count(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext, kind: TabKind) -> usize {
    app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == kind).count())
}

#[gpui::test]
fn a_closed_settings_tab_comes_back_and_an_open_one_is_shown_instead_of_a_second(cx: &mut TestAppContext) {
    let (app, visual) = layout_app(cx);
    ro_keys(visual);
    let other = active_tab(&app, visual);
    click_debug_button(visual, "open-settings");
    settle(visual);
    let (settings, kind) = ro_active_kind(&app, visual);
    assert_eq!(kind, TabKind::Settings);

    ro_x_close(visual, settings);
    assert_eq!(ro_count(&app, visual, TabKind::Settings), 0);
    assert!(app.read_with(visual, |this, _| this.can_reopen_closed_tab()), "the menu entry is on");
    ro_chord_pressed(visual);
    assert_eq!(ro_active_kind(&app, visual).1, TabKind::Settings, "Settings is back and in front");
    assert_eq!(ro_count(&app, visual, TabKind::Settings), 1);
    assert!(app.read_with(visual, |this, _| this.settings_ui.page.is_some()), "with its page");
    assert!(!app.read_with(visual, |this, _| this.can_reopen_closed_tab()), "nothing left");

    // Closed again and opened again by hand: the chord shows that tab, no second one.
    let (settings, _) = ro_active_kind(&app, visual);
    ro_x_close(visual, settings);
    click_debug_button(visual, "open-settings");
    settle(visual);
    let (open, _) = ro_active_kind(&app, visual);
    activate_tab_by_click(visual, other);
    visual.update(|window, cx| app.update(cx, |this, cx| this.sidebar.focus.focus(window, cx)));
    ro_chord_pressed(visual);
    assert_eq!(ro_active_kind(&app, visual), (open, TabKind::Settings));
    assert_eq!(ro_count(&app, visual, TabKind::Settings), 1);
}

#[gpui::test]
fn a_closed_query_history_tab_comes_back(cx: &mut TestAppContext) {
    let (app, visual) = layout_app(cx);
    ro_keys(visual);
    palette_open(visual);
    palette_type(visual, "query history");
    visual.simulate_keystrokes("enter");
    settle(visual);
    let (history, kind) = ro_active_kind(&app, visual);
    assert_eq!(kind, TabKind::History);

    ro_x_close(visual, history);
    assert_eq!(ro_count(&app, visual, TabKind::History), 0);
    ro_chord_pressed(visual);
    assert_eq!(ro_active_kind(&app, visual).1, TabKind::History);
    assert_eq!(ro_count(&app, visual, TabKind::History), 1);
    assert!(app.read_with(visual, |this, _| this.history.view.is_some()), "with its view");
}

#[gpui::test]
fn a_closed_process_list_comes_back_and_reads_the_server_again(cx: &mut TestAppContext) {
    let mut rig = process_list_ui::pl_pg_rig(cx);
    ro_keys(rig.visual);
    rig.open_pg();
    let (tab, kind) = ro_active_kind(&rig.app, rig.visual);
    assert_eq!(kind, TabKind::ProcessList);
    let lists = rig.lists();

    ro_x_close(rig.visual, tab);
    assert_eq!(ro_count(&rig.app, rig.visual, TabKind::ProcessList), 0);
    ro_chord_pressed(rig.visual);
    assert_eq!(ro_active_kind(&rig.app, rig.visual).1, TabKind::ProcessList);
    rig.wait_rows();
    assert_eq!(ro_count(&rig.app, rig.visual, TabKind::ProcessList), 1);
    assert!(rig.lists() > lists, "the sessions are listed again");
    assert!(rig.ran().is_empty(), "nothing was run as an action");
}

#[gpui::test]
fn a_closed_import_wizard_comes_back_on_its_table_at_its_first_step(cx: &mut TestAppContext) {
    let (app, visual, ran, _) = oa_pg(cx);
    ro_keys(visual);
    oa_menu_on(&app, visual, &oa_pg_object("orders"), "object-menu-import");
    let (tab, kind) = ro_active_kind(&app, visual);
    assert_eq!(kind, TabKind::Import);

    ro_x_close(visual, tab);
    assert_eq!(ro_count(&app, visual, TabKind::Import), 0);
    ro_chord_pressed(visual);
    let (back, kind) = ro_active_kind(&app, visual);
    assert_eq!(kind, TabKind::Import);
    assert_ne!(back, tab, "a fresh wizard");
    app.read_with(visual, |this, cx| {
        let origin = this.import_origin_of_tab(back, cx).expect("the wizard");
        assert_eq!((origin.connection.as_str(), origin.object.as_str()), (OA_PG, "orders"));
        assert_eq!(this.workspace.tab(back).unwrap().title, "Import into orders");
    });
    assert!(ran.lock().unwrap().is_empty(), "nothing was run");
}

#[gpui::test]
fn a_closed_schema_compare_comes_back_on_its_source_schema(cx: &mut TestAppContext) {
    let mut rig = schema_compare_ui::sc_rig(cx);
    ro_keys(rig.visual);
    rig.open_from_menu("public", "analytics");
    let (tab, kind) = ro_active_kind(&rig.app, rig.visual);
    assert_eq!(kind, TabKind::SchemaCompare);

    ro_x_close(rig.visual, tab);
    assert_eq!(ro_count(&rig.app, rig.visual, TabKind::SchemaCompare), 0);
    ro_chord_pressed(rig.visual);
    let (back, kind) = ro_active_kind(&rig.app, rig.visual);
    assert_eq!(kind, TabKind::SchemaCompare);
    assert_ne!(back, tab);
    let source = rig.view().read_with(rig.visual, |view, _| view.source().clone());
    assert_eq!((source.connection.as_str(), source.database.as_str(), source.schema.as_str()), (OA_PG, "warehouse", "public"));
    assert!(!rig.snapshot().ready, "nothing is compared until the user asks");
}

#[gpui::test]
fn a_closed_ddl_compare_comes_back_and_reads_both_definitions_again(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    ro_keys(visual);
    let (orders, other) = (oa_pg_object("orders"), oa_pg_object("fixture_table_01"));
    app.update(visual, |this, cx| this.open_ddl_compare(orders.clone(), other.clone(), cx));
    let compare = nt_compare_ready(&app, visual);
    ro_x_close(visual, compare);
    assert_eq!(ro_count(&app, visual, TabKind::Compare), 0);
    assert_eq!(app.read_with(visual, |this, _| this.shell.closed_tabs.len()), 1, "the compare was remembered");
    // Nothing had the keyboard focus in this app (no editor was clicked): the app's own focus takes it.
    visual.update(|window, cx| app.update(cx, |this, cx| this.sidebar.focus.focus(window, cx)));

    ro_chord_pressed(visual);
    assert_eq!(ro_count(&app, visual, TabKind::Compare), 1, "the compare is back");
    let compare = nt_compare_ready(&app, visual);
    assert_eq!(ro_active_kind(&app, visual), (compare, TabKind::Compare));
    app.read_with(visual, |this, _| {
        let state = &this.compare_tabs[&compare];
        assert_eq!((state.left.id.clone(), state.right.id.clone()), (Some(orders.clone()), Some(other.clone())));
    });
}

#[gpui::test]
fn a_closed_results_tab_comes_back_while_its_query_tab_is_open_and_not_after(cx: &mut TestAppContext) {
    let (app, visual) = layout_app(cx);
    ro_keys(visual);
    let query = ran_sql_tab(&app, visual, "select 1 as one");
    pick_results_place(visual, "tab");
    let host = active_tab(&app, visual);
    ro_x_close(visual, host);
    assert_eq!(ro_count(&app, visual, TabKind::Results), 0);
    assert_eq!(app.read_with(visual, |this, _| this.shell.closed_tabs.len()), 1);

    // The owner is open: its results are in a Results tab again, in front.
    ro_chord_pressed(visual);
    let (back, kind) = ro_active_kind(&app, visual);
    assert_eq!(kind, TabKind::Results);
    assert_eq!(app.read_with(visual, |this, _| this.results_source(back)), Some(query), "of the same query tab");
    assert!(visual.debug_bounds("results-header").is_some(), "showing the results");

    // Closed again, then the owner closed too: the Results tab is skipped, the query tab comes back.
    ro_x_close(visual, back);
    activate_tab_by_click(visual, query);
    ro_x_close(visual, query);
    let tabs = app.read_with(visual, |this, _| this.workspace.tabs().len());
    ro_chord_pressed(visual);
    let (reopened, kind) = ro_active_kind(&app, visual);
    assert_eq!(kind, TabKind::Query, "the query tab, newest first");
    assert_ne!(reopened, query);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().len()), tabs + 1);
    ro_chord_pressed(visual);
    assert_eq!(ro_count(&app, visual, TabKind::Results), 0, "its old Results tab does not come back for another tab");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().len()), tabs + 1);
    assert!(!app.read_with(visual, |this, _| this.can_reopen_closed_tab()), "and the menu entry is off");
}

#[gpui::test]
fn a_closed_value_tab_comes_back_with_its_panel(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "populated");
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
    let tab_id = app.update(visual, |this, cx| {
        let tab_id = this.active_id();
        this.select_grid_cell(tab_id, CellPosition { row: 1, column: 1 });
        this.open_cell_detail_tab(tab_id, CellDetailTab::Details, cx);
        tab_id
    });
    settle(visual);
    pick_cell_detail_place(visual, "tab");
    let host = value_tab_of(&app, visual, tab_id).expect("the panel has a tab");

    ro_x_close(visual, host);
    assert_eq!(value_tab_count(&app, visual), 0);
    ro_chord_pressed(visual);
    let back = value_tab_of(&app, visual, tab_id).expect("the panel has its tab again");
    assert_eq!(ro_active_kind(&app, visual), (back, TabKind::CellDetail));
    assert!(visual.debug_bounds("cell-detail-panel").is_some());
}
