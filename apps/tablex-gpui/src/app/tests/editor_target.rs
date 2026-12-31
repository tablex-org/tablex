// The connection and database at the left of an editor's header, New Query with nothing chosen in the tree, and the lines
// above the tree that go by themselves.

fn target_of(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> (u64, String, String, String) {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("a tab");
        (tab.id, tab.connection_id.clone(), tab.database.clone(), tab.sql.clone())
    })
}

/// A second connection of `kind` beside the fixture's own.
fn add_target_connection(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, kind: ConnectionKind) -> String {
    let id = app.update(visual, |this, cx| {
        let mut saved = this.saved_connections.iter().find(|saved| saved.matches_id(crate::ui_fixture::POSTGRES_ID)).unwrap().clone();
        saved.id = uuid::Uuid::new_v4();
        saved.name = "other-server".into();
        saved.kind = kind;
        let id = saved.id.to_string();
        this.saved_connections.push(saved);
        this.navigator.set_connections(this.saved_connections.clone());
        cx.notify();
        id
    });
    settle(visual);
    id
}

#[gpui::test]
fn a_new_query_with_nothing_chosen_runs_beside_the_active_tab(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    app.update(visual, |this, cx| {
        // What was chosen is no longer in the tree (a closed branch, a filter).
        this.navigator.select(NavigatorNodeId::Connection { connection: "gone".into() });
        this.open_scoped_or_generic_query(cx);
    });
    settle(visual);
    let (id, connection, database, _) = target_of(&app, visual);
    assert_ne!(id, tab);
    assert_eq!((connection.as_str(), database.as_str()), (crate::ui_fixture::POSTGRES_ID, "warehouse"));
    assert!(app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().schema.as_deref() == Some("public")));
    visual.simulate_input("abc");
    settle(visual);
    assert!(target_of(&app, visual).3.contains("abc"), "the keyboard is in the new editor");
}

#[gpui::test]
fn an_editor_with_no_connection_chooses_one_of_any_kind(cx: &mut TestAppContext) {
    let (app, visual, _) = sql_header_app(cx);
    for kind in ConnectionKind::ALL {
        let other = add_target_connection(&app, visual, kind);
        app.update(visual, |this, cx| {
            let tab = this.workspace.open_query_tab("Query");
            this.query_editors.focus_when_made = Some(tab);
            cx.notify();
        });
        settle(visual);
        visual.simulate_input("abc");
        settle(visual);
        let (unbound, connection, ..) = target_of(&app, visual);
        assert_eq!(connection, "");
        // What needs a connection waits: a press says nothing and opens nothing.
        click_debug_button(visual, "run-on-databases");
        settle(visual);
        assert_eq!(app.read_with(visual, |this, _| this.sidebar.notice.clone()), None, "{kind:?}");
        click_debug_button(visual, "editor-connection");
        settle(visual);
        let offered = visual.debug_bounds("editor-connection-other-server").is_some();
        assert_eq!(offered, kind != ConnectionKind::Nats, "{kind:?}");
        if offered {
            click_debug_button(visual, "editor-connection-other-server");
            settle(visual);
            let (id, connection, _, text) = target_of(&app, visual);
            assert_eq!(connection, other, "{kind:?}");
            assert!(text.contains("abc"), "{kind:?}: the text stays: {text:?}");
            let mode = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().query_mode.clone());
            match kind {
                ConnectionKind::Mongodb => assert!(mode.is_mongo_script()),
                ConnectionKind::Redis => assert!(mode.is_redis_command()),
                _ => assert_eq!((id, mode), (unbound, None), "{kind:?}"),
            }
            assert!(kind == ConnectionKind::Mongodb || app.read_with(visual, |this, _| this.workspace.tab(unbound).is_none()) == (kind == ConnectionKind::Redis), "{kind:?}: no empty tab is left");
        } else {
            visual.simulate_keystrokes("escape");
        }
        app.update(visual, |this, cx| {
            let tab = this.workspace.active_tab().unwrap().id;
            this.close_tab(tab, cx);
            this.saved_connections.pop();
            this.navigator.set_connections(this.saved_connections.clone());
        });
        settle(visual);
    }
}

#[gpui::test]
fn moving_an_editor_to_another_connection_keeps_its_text_and_drops_its_result(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    let other = add_target_connection(&app, visual, ConnectionKind::Mysql);
    assert!(app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().grid.column_count() > 0), "it ran");
    click_debug_button(visual, "editor-connection");
    settle(visual);
    click_debug_button(visual, "editor-connection-other-server");
    settle(visual);
    assert_eq!(target_of(&app, visual), (tab, other, String::new(), "select 1 as one".to_owned()));
    app.read_with(visual, |this, _| {
        let runtime = this.workspace.runtime(tab).unwrap();
        assert_eq!(runtime.grid.column_count(), 0);
        assert!(runtime.last_executed_query.is_none());
        assert_eq!(this.workspace.tab(tab).unwrap().schema, None);
    });
}

#[gpui::test]
fn a_mongodb_editor_is_not_offered_to_a_sql_one(cx: &mut TestAppContext) {
    let (app, visual, tab) = sql_header_app(cx);
    for kind in [ConnectionKind::Mongodb, ConnectionKind::Redis] {
        add_target_connection(&app, visual, kind);
        click_debug_button(visual, "editor-connection");
        settle(visual);
        assert!(visual.debug_bounds("editor-connection-other-server").is_none(), "{kind:?}");
        visual.simulate_keystrokes("escape");
        settle(visual);
        app.update(visual, |this, _| this.saved_connections.pop());
    }
    assert_eq!(target_of(&app, visual).0, tab);
}

#[gpui::test]
fn a_line_above_the_tree_goes_by_itself_or_with_its_cross(cx: &mut TestAppContext) {
    let (app, visual) = sidebar_test_app(cx);
    settle(visual);
    let say = |visual: &mut gpui::VisualTestContext, text: &str| {
        app.update(visual, |this, cx| {
            this.sidebar.notice = Some(text.to_owned());
            cx.notify();
        });
        visual.run_until_parked();
    };
    say(visual, "one");
    assert!(visual.debug_bounds("sidebar-line-one").is_some());
    visual.executor().advance_clock(AppRoot::NOTICE_STAYS / 2);
    // Another line has its own time.
    say(visual, "two");
    visual.executor().advance_clock(AppRoot::NOTICE_STAYS * 3 / 4);
    visual.run_until_parked();
    assert!(visual.debug_bounds("sidebar-line-two").is_some());
    visual.executor().advance_clock(AppRoot::NOTICE_STAYS);
    visual.run_until_parked();
    assert!(visual.debug_bounds("sidebar-line-two").is_none());
    say(visual, "three");
    click_debug_button(visual, "sidebar-notice-close");
    settle(visual);
    assert!(visual.debug_bounds("sidebar-line-three").is_none());
}
