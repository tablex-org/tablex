// The navigator batch of 0.1.15: DDL from the editor reloads the folders it changed, the connection colour bar, "Link with
// editor" and type-ahead in the tree.

fn nb_target(scope: crate::ddl_refresh::DdlScope, qualifier: Option<&str>) -> crate::ddl_refresh::DdlTarget {
    crate::ddl_refresh::DdlTarget { scope, qualifier: qualifier.map(str::to_owned) }
}

fn nb_namespace(connection: &str, database: &str, schema: &str) -> crate::app::data_transfer::Namespace {
    crate::app::data_transfer::Namespace { connection: connection.into(), database: database.into(), schema: schema.into() }
}

// ---- 1. DDL ------------------------------------------------------------------------------------------------

/// What a statement changed picks the loaded folders to read again, and only those.
#[gpui::test]
fn ddl_names_the_loaded_folders_it_changed(cx: &mut TestAppContext) {
    let (app, visual) = sidebar_test_app(cx);
    app.update(visual, |this, _| this.seed_connection_tree_scenario());
    let pg = crate::ui_fixture::POSTGRES_ID;
    app.read_with(visual, |this, _| {
        let tables = group_node(pg, "warehouse", "public", ObjectGroup::Tables);
        let nodes = |namespace: &crate::app::data_transfer::Namespace, targets: &[crate::ddl_refresh::DdlTarget], schema_level: bool| {
            super::object_actions::ddl_reload_nodes(&this.navigator, namespace, targets, schema_level)
        };
        let here = nb_namespace(pg, "warehouse", "public");
        let tables_target = nb_target(crate::ddl_refresh::DdlScope::Group(ObjectGroup::Tables), None);
        assert_eq!(nodes(&here, std::slice::from_ref(&tables_target), true), std::slice::from_ref(&tables));
        // A name qualified by the schema or by the database lands there; by another schema, elsewhere.
        for (qualifier, expected) in [(Some("public"), true), (Some("warehouse"), true), (Some("audit"), false)] {
            let target = nb_target(crate::ddl_refresh::DdlScope::Group(ObjectGroup::Tables), qualifier);
            assert_eq!(nodes(&here, &[target], true).contains(&tables), expected, "{qualifier:?}");
        }
        // A tab whose namespace is not known reloads the loaded folders of its connection that the statement touches.
        assert_eq!(nodes(&nb_namespace(pg, "", ""), std::slice::from_ref(&tables_target), true), std::slice::from_ref(&tables));
        // Another connection's folders and other kinds of object stay as they are.
        assert!(nodes(&nb_namespace(crate::ui_fixture::MONGO_ID, "warehouse", "public"), std::slice::from_ref(&tables_target), true).is_empty());
        assert!(!nodes(&here, &[nb_target(crate::ddl_refresh::DdlScope::Group(ObjectGroup::Views), None)], true).contains(&tables));
        // No Indexes folder is loaded, so an index changes none.
        assert!(nodes(&here, &[nb_target(crate::ddl_refresh::DdlScope::Indexes, None)], true).is_empty());
        // The databases of the connection, or its schemas (under their database; the databases for a dialect without schemas).
        assert_eq!(nodes(&here, &[nb_target(crate::ddl_refresh::DdlScope::Database, None)], true), [connection_node(pg)]);
        assert_eq!(nodes(&here, &[nb_target(crate::ddl_refresh::DdlScope::Schema, None)], true), [database_node(pg, "warehouse")]);
        assert_eq!(nodes(&here, &[nb_target(crate::ddl_refresh::DdlScope::Schema, None)], false), [connection_node(pg)]);
    });
}

/// An index made in the editor shows in an Indexes folder that is open, without collapsing anything.
#[gpui::test]
fn a_create_index_run_from_the_editor_lists_the_index_in_a_loaded_indexes_folder(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NAV_SEED);
    let mut rig = nav_rig_sqlite(cx, &db);
    let key = rig.key.clone();
    let tables = rig.expand_to_tables("main", "main");
    let items = object_node(&key, "main", "main", "items");
    rig.expand(&items);
    let folder = NavigatorNodeId::TableFolder {
        connection: key.clone(),
        database: "main".into(),
        schema: "main".into(),
        object: "items".into(),
        folder: crate::navigator::TableFolder::Indexes,
    };
    rig.expand(&folder);
    assert!(rig.tree_children(&folder).is_empty());
    rig.run("CREATE INDEX items_by_name ON items(name)");
    rig.wait_status("the CREATE INDEX to run", ready);
    let (app, wanted) = (rig.app.clone(), folder.clone());
    wait_until(rig.visual, "the new index in its folder", |visual| {
        app.read_with(visual, |this, _| this.navigator.loaded_children(&wanted).is_some_and(|children| !children.is_empty()))
    });
    settle(rig.visual);
    assert_eq!(rig.tree_children(&folder), ["items_by_name"]);
    rig.app.read_with(rig.visual, |this, _| {
        assert!(this.navigator.is_expanded(&folder) && this.navigator.is_expanded(&items) && this.navigator.is_expanded(&tables), "nothing collapsed");
    });
}

// ---- 2. the connection colour ---------------------------------------------------------------------------------

/// A connection with a colour wears a bar on its row, out of the flow (the text stays where it was); no other row does.
#[gpui::test]
fn a_connection_with_a_colour_draws_a_bar_that_moves_nothing(cx: &mut TestAppContext) {
    let (app, visual) = sidebar_test_app(cx);
    app.update(visual, |this, _| this.seed_connection_tree_scenario());
    settle(visual);
    let pg = crate::ui_fixture::POSTGRES_ID;
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(&connection_node(pg))).expect("the connection row");
    let label = |visual: &mut gpui::VisualTestContext| visual.debug_bounds(d3_sel(format!("sidebar-label-{index}"))).expect("the label").left();
    let bar = |visual: &mut gpui::VisualTestContext, at: usize| visual.debug_bounds(d3_sel(format!("sidebar-color-bar-{at}")));
    app.update(visual, |this, _| {
        this.sidebar.color_overrides.remove(pg);
    });
    settle(visual);
    assert!(bar(visual, index).is_none(), "no colour, no bar");
    let before = label(visual);
    app.update(visual, |this, _| {
        this.sidebar.color_overrides.insert(pg.to_owned(), "#3b82f6".to_owned());
    });
    settle(visual);
    let row = visual.debug_bounds(d3_sel(format!("sidebar-row-{index}"))).expect("the row");
    let bar_bounds = bar(visual, index).expect("the colour bar");
    assert_eq!(bar_bounds.left(), row.left(), "on the left edge of the row");
    assert!(bar_bounds.size.width <= gpui::px(4.0) && bar_bounds.size.height < row.size.height, "thin and inside the row");
    assert_eq!(label(visual), before, "the text did not move");
    // The rows below it (its children) carry the band, not the bar.
    let child = app.read_with(visual, |this, _| this.navigator.visible_index(&database_node(pg, "warehouse"))).expect("a child row");
    assert!(bar(visual, child).is_none());
}

// ---- 3. Link with editor ---------------------------------------------------------------------------------------

fn nb_connect(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &str) {
    app.update(visual, |this, _| {
        if let Some(epoch) = this.sessions.begin_connect(id) {
            this.sessions.finish_connect(id, epoch, Ok(()));
        }
    });
}

fn nb_selected(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<NavigatorNodeId> {
    app.read_with(visual, |this, _| this.navigator.selected().cloned())
}

#[test]
fn link_with_editor_is_off_by_default_and_kept_with_the_sidebar_preferences() {
    let mut prefs = crate::sidebar_preferences::SidebarPreferences::default();
    assert!(!prefs.link_with_editor);
    prefs.set_link_with_editor(true);
    let path = std::env::temp_dir().join(format!("tablex-link-editor-{}.json", std::process::id()));
    prefs.save(&path).expect("saved");
    let restored = crate::sidebar_preferences::SidebarPreferences::load(&path).expect("loaded");
    std::fs::remove_file(&path).ok();
    assert!(restored.link_with_editor);
    let legacy: crate::sidebar_preferences::SidebarPreferences = serde_json::from_str("{}").expect("a file from before");
    assert!(!legacy.link_with_editor);
}

#[gpui::test]
fn link_with_editor_reveals_the_active_tab_only_when_it_is_on(cx: &mut TestAppContext) {
    let (app, visual) = sidebar_test_app(cx);
    app.update(visual, |this, _| this.seed_connection_tree_scenario());
    let mongo = crate::ui_fixture::MONGO_ID;
    nb_connect(&app, visual, mongo);
    settle(visual);
    // Something else is selected, and the tree around the collection is collapsed.
    let other = connection_node(crate::ui_fixture::POSTGRES_ID);
    app.update(visual, |this, cx| {
        this.navigator.select_visible(&other, false, false);
        this.collapse_navigator(cx);
    });
    settle(visual);
    assert_eq!(nb_selected(&app, visual), Some(other.clone()));

    // Off: opening a tab on the collection touches nothing in the tree.
    app.update(visual, |this, cx| {
        assert!(!this.navigator.preferences().link_with_editor);
        this.workspace.open_or_activate_collection_tab(mongo, "fixture_db_0", "fixture_collection_01");
        cx.notify();
    });
    settle(visual);
    assert_eq!(nb_selected(&app, visual), Some(other.clone()), "the selection stayed");
    let rows_off = app.read_with(visual, |this, _| this.navigator.visible_row_count());

    // On: the active tab is revealed at once.
    app.update(visual, |this, cx| this.set_link_with_editor(true, cx));
    settle(visual);
    let revealed = nb_selected(&app, visual).expect("a selection");
    assert_ne!(revealed, other, "the collection was selected");
    app.read_with(visual, |this, _| {
        assert!(this.navigator.visible_row_count() > rows_off, "its ancestors opened");
        assert!(this.navigator.preferences().link_with_editor);
    });

    // And it follows the active tab: another tab and back.
    let (first, second) = app.update(visual, |this, cx| {
        let first = this.workspace.active_tab().map(|tab| tab.id).expect("the collection tab");
        let second = this.workspace.open_query_tab("Query");
        cx.notify();
        (first, second)
    });
    settle(visual);
    app.update(visual, |this, cx| {
        this.navigator.select_visible(&other, false, false);
        assert!(this.workspace.activate_tab(first));
        cx.notify();
    });
    settle(visual);
    assert_eq!(nb_selected(&app, visual), Some(revealed.clone()), "back on the collection's tab, the tree is on it again");

    // Off again: nothing follows.
    app.update(visual, |this, cx| {
        this.set_link_with_editor(false, cx);
        this.navigator.select_visible(&other, false, false);
        assert!(this.workspace.activate_tab(second));
        assert!(this.workspace.activate_tab(first));
        cx.notify();
    });
    settle(visual);
    assert_eq!(nb_selected(&app, visual), Some(other), "the tree is left alone");
}

/// A tab with no connection (the welcome page, a plain query) says nothing in the tree's banner.
#[gpui::test]
fn link_with_editor_is_quiet_for_a_tab_with_nothing_in_the_tree(cx: &mut TestAppContext) {
    let (app, visual) = sidebar_test_app(cx);
    app.update(visual, |this, cx| {
        this.set_link_with_editor(true, cx);
        this.workspace.open_query_tab("Query");
        cx.notify();
    });
    settle(visual);
    app.read_with(visual, |this, _| assert!(!this.sidebar.locate_quiet || this.sidebar.locate_error.is_none()));
    // The manual Locate still reports, whatever the link did before it.
    app.update(visual, |this, cx| this.locate_active_sidebar_tab(cx));
    app.read_with(visual, |this, _| {
        assert!(!this.sidebar.locate_quiet);
        assert!(this.sidebar.locate_error.is_some());
    });
}

// ---- 4. type-ahead -----------------------------------------------------------------------------------------------

#[test]
fn the_prefix_grows_while_typing_starts_over_after_a_pause_and_backspace_edits_it() {
    use super::sidebar_typeahead::{starts_with_ignore_case, TypeAhead, RESET_AFTER};
    let start = std::time::Instant::now();
    let mut typed = TypeAhead::default();
    assert_eq!(typed.push("o", start), "o");
    assert_eq!(typed.push("r", start + RESET_AFTER / 2), "or");
    // Each key renews the pause.
    assert_eq!(typed.push("d", start + RESET_AFTER), "ord");
    assert_eq!(typed.backspace(start + RESET_AFTER), Some("or"));
    // After a pause, a key starts a new prefix, and backspace has nothing to edit.
    assert_eq!(typed.push("u", start + RESET_AFTER * 3), "u");
    assert_eq!(typed.backspace(start + RESET_AFTER * 5), None);
    // A blank key does not start a prefix.
    assert_eq!(typed.push(" ", start + RESET_AFTER * 9), "");
    assert!(starts_with_ignore_case("Orders", "oRd") && starts_with_ignore_case("ĐƠN", "đơ"));
    // Accents are ignored both ways; "đ" is a "d".
    assert!(starts_with_ignore_case("đơn_hàng", "d") && starts_with_ignore_case("đơn_hàng", "đ") && starts_with_ignore_case("đơn_hàng", "don_h"));
    assert!(starts_with_ignore_case("état", "e") && starts_with_ignore_case("état", "É") && starts_with_ignore_case("Etat", "é"));
    assert!(!starts_with_ignore_case("đơn_hàng", "e"));
    assert!(!starts_with_ignore_case("Orders", "ords") && !starts_with_ignore_case("or", "ord"));
}

fn nb_key(key: &str, key_char: Option<&str>, modifiers: gpui::Modifiers) -> gpui::KeyDownEvent {
    gpui::KeyDownEvent {
        keystroke: gpui::Keystroke { modifiers, key: key.into(), key_char: key_char.map(str::to_owned) },
        is_held: false,
        prefer_character_input: false,
    }
}

fn nb_press(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, event: gpui::KeyDownEvent) -> bool {
    visual.update(|window, cx| app.update(cx, |this, cx| this.handle_sidebar_key(&event, window, cx)))
}

fn nb_focus_tree(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    visual.update(|window, cx| {
        let focus = app.read(cx).sidebar.focus.clone();
        window.focus(&focus, cx);
    });
}

fn nb_labels(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<String> {
    app.read_with(visual, |this, _| (0..this.navigator.visible_row_count()).filter_map(|at| this.navigator.visible_row_at(at)).map(|row| row.label).collect())
}

#[gpui::test]
fn typing_in_the_tree_jumps_to_the_next_row_that_starts_with_it(cx: &mut TestAppContext) {
    let (app, visual) = sidebar_test_app(cx);
    app.update(visual, |this, _| this.seed_connection_tree_scenario());
    settle(visual);
    let labels = nb_labels(&app, visual);
    // A row below the first that starts with a letter no row before it starts with.
    let (target, letter) = labels
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(at, label)| {
            let letter = label.chars().next()?.to_lowercase().next()?;
            letter.is_alphabetic().then_some(())?;
            labels[..at].iter().all(|before| !before.to_lowercase().starts_with(letter)).then_some((at, letter))
        })
        .expect("a row to jump to");
    let first = app.read_with(visual, |this, _| this.navigator.visible_row_at(0)).unwrap().id;
    app.update(visual, |this, _| {
        this.navigator.select_visible(&first, false, false);
    });
    nb_focus_tree(&app, visual);
    // An upper-case letter finds it too; a held modifier is not typing.
    let ctrl = gpui::Modifiers { control: true, ..Default::default() };
    let cmd = gpui::Modifiers { platform: true, ..Default::default() };
    let letter_text = letter.to_string();
    for modifiers in [ctrl, cmd] {
        nb_press(&app, visual, nb_key(&letter_text, Some(&letter_text), modifiers));
        assert_eq!(nb_selected(&app, visual), Some(first.clone()), "a shortcut is not type-ahead");
    }
    let upper = letter.to_uppercase().to_string();
    assert!(nb_press(&app, visual, nb_key(&letter_text, Some(&upper), gpui::Modifiers { shift: true, ..Default::default() })));
    let expected = app.read_with(visual, |this, _| this.navigator.visible_row_at(target)).unwrap().id;
    assert_eq!(nb_selected(&app, visual), Some(expected), "row {target} ({:?}) for {letter:?}", labels[target]);

    // Backspace takes the letter off the prefix; with none being typed it does nothing.
    assert!(nb_press(&app, visual, nb_key("backspace", None, Default::default())));
    std::thread::sleep(super::sidebar_typeahead::RESET_AFTER);
    assert!(!nb_press(&app, visual, nb_key("backspace", None, Default::default())), "no prefix after a pause");
}

/// The search box and the rename editors have their own focus: a key typed there never reaches the tree's prefix.
#[gpui::test]
fn typing_elsewhere_does_not_move_the_tree_selection(cx: &mut TestAppContext) {
    let (app, visual) = sidebar_test_app(cx);
    app.update(visual, |this, _| this.seed_connection_tree_scenario());
    settle(visual);
    let labels = nb_labels(&app, visual);
    let letter = labels[1].chars().next().expect("a label").to_lowercase().to_string();
    let first = app.read_with(visual, |this, _| this.navigator.visible_row_at(0)).unwrap().id;
    app.update(visual, |this, _| {
        this.navigator.select_visible(&first, false, false);
    });
    // The tree does not have the focus: the key is not its own.
    visual.update(|window, cx| window.blur(cx));
    assert!(!nb_press(&app, visual, nb_key(&letter, Some(&letter), Default::default())));
    assert_eq!(nb_selected(&app, visual), Some(first));
}

/// Real rows of a SQLite tree: "d" and "đ" find "đơn_hàng", "e" finds "état".
#[gpui::test]
fn type_ahead_ignores_accents_on_real_rows(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE zeta(id INTEGER); CREATE TABLE \"đơn_hàng\"(id INTEGER); CREATE TABLE \"état\"(id INTEGER);");
    let mut rig = nav_rig_sqlite(cx, &db);
    let key = rig.key.clone();
    let tables = rig.expand_to_tables("main", "main");
    nb_focus_tree(&rig.app, rig.visual);
    for (typed, expected) in [("d", "đơn_hàng"), ("đ", "đơn_hàng"), ("e", "état")] {
        rig.app.update(rig.visual, |this, _| {
            this.navigator.select_visible(&tables, false, false);
        });
        // A pause ends the previous prefix.
        std::thread::sleep(super::sidebar_typeahead::RESET_AFTER);
        assert!(nb_press(&rig.app, rig.visual, nb_key(typed, Some(typed), Default::default())));
        assert_eq!(nb_selected(&rig.app, rig.visual), Some(object_node(&key, "main", "main", expected)), "{typed:?}");
    }
}

/// The real key bindings run before the tree's own key handler: Backspace edits a prefix being typed and only
/// deletes when there is none; Delete always deletes.
#[gpui::test]
fn backspace_edits_the_type_ahead_prefix_through_the_real_bindings_and_deletes_only_without_one(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE alpha(id INTEGER); CREATE TABLE orders(id INTEGER); CREATE TABLE ordinal(id INTEGER); CREATE TABLE zeta(id INTEGER);");
    let mut rig = nav_rig_sqlite(cx, &db);
    let key = rig.key.clone();
    let tables = rig.expand_to_tables("main", "main");
    rig.visual.update(|_, cx| actions::bind_keys(cx));
    rig.app.update(rig.visual, |this, _| {
        this.navigator.select_visible(&tables, false, false);
    });
    nb_focus_tree(&rig.app, rig.visual);
    let review_open = |rig: &mut SqlRig<'_>| rig.visual.debug_bounds("changes-subject").is_some();

    rig.visual.simulate_keystrokes("o r d i");
    assert_eq!(nb_selected(&rig.app, rig.visual), Some(object_node(&key, "main", "main", "ordinal")));
    // One Backspace for each typed character: the prefix is edited, nothing is dropped.
    for _ in 0..4 {
        rig.visual.simulate_keystrokes("backspace");
        settle(rig.visual);
        assert!(!review_open(&mut rig), "Backspace edits the prefix");
    }
    assert_eq!(nb_selected(&rig.app, rig.visual), Some(object_node(&key, "main", "main", "ordinal")));
    // The prefix is used up: Backspace deletes, as before.
    rig.visual.simulate_keystrokes("backspace");
    settle(rig.visual);
    assert!(review_open(&mut rig), "Backspace with no prefix asks to drop the row");
    assert!(oa_script(rig.visual).contains("DROP TABLE \"main\".\"ordinal\""));
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(!review_open(&mut rig));

    // A pause ends the prefix too.
    nb_focus_tree(&rig.app, rig.visual);
    rig.visual.simulate_keystrokes("o r d");
    assert_eq!(nb_selected(&rig.app, rig.visual), Some(object_node(&key, "main", "main", "orders")));
    std::thread::sleep(super::sidebar_typeahead::RESET_AFTER);
    rig.visual.simulate_keystrokes("backspace");
    settle(rig.visual);
    assert!(review_open(&mut rig), "Backspace after a pause deletes");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);

    // Delete deletes even while a prefix is being typed.
    nb_focus_tree(&rig.app, rig.visual);
    rig.visual.simulate_keystrokes("o r d");
    rig.visual.simulate_keystrokes("delete");
    settle(rig.visual);
    assert!(review_open(&mut rig), "Delete is never an edit of the prefix");
}

/// AltGr (Ctrl+Alt off macOS) that made a character types it; Ctrl or Alt alone is a shortcut.
#[cfg(not(target_os = "macos"))]
#[gpui::test]
fn type_ahead_takes_a_character_made_with_altgr(cx: &mut TestAppContext) {
    let (app, visual) = sidebar_test_app(cx);
    app.update(visual, |this, _| this.seed_connection_tree_scenario());
    settle(visual);
    let labels = nb_labels(&app, visual);
    let (target, letter) = labels
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(at, label)| {
            let letter = label.chars().next()?.to_lowercase().next()?;
            letter.is_alphabetic().then_some(())?;
            labels[..at].iter().all(|before| !before.to_lowercase().starts_with(letter)).then_some((at, letter))
        })
        .expect("a row to jump to");
    let first = app.read_with(visual, |this, _| this.navigator.visible_row_at(0)).unwrap().id;
    app.update(visual, |this, _| {
        this.navigator.select_visible(&first, false, false);
    });
    nb_focus_tree(&app, visual);
    let letter = letter.to_string();
    let altgr = gpui::Modifiers { control: true, alt: true, ..Default::default() };
    assert!(nb_press(&app, visual, nb_key(&letter, Some(&letter), altgr)));
    let expected = app.read_with(visual, |this, _| this.navigator.visible_row_at(target)).unwrap().id;
    assert_eq!(nb_selected(&app, visual), Some(expected));
    // No character made: still a shortcut.
    assert!(!nb_press(&app, visual, nb_key(&letter, None, altgr)));
}
