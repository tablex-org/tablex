// The grid cell menu's Copy submenu: scopes, Copy As, Copy As SQL, Configure Default. Driven by real key
// presses through the real menu (its entries have no selectors to click by).

/// Selects cells (0,0)..(0,1), right-clicks the second and walks down to the Copy entry, which opens its submenu.
fn copy_menu_open(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    visual.update(|window, _| {
        window.activate_window();
        window.refresh();
    });
    visual.run_until_parked();
    app.update(visual, |this, _| {
        let mut selection = this.av().grid_ui.selection.borrow_mut();
        selection.select(CellPosition { row: 0, column: 0 });
        selection.extend_to(CellPosition { row: 0, column: 1 });
    });
    let cell = visual.debug_bounds("grid-body-cell-0-1").expect("a grid cell");
    visual.simulate_event(gpui::MouseDownEvent {
        button: MouseButton::Right,
        position: cell.center(),
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    visual.run_until_parked();
    // The keys skip separators, labels and disabled entries: database sort (two, when it can run), page sort (3),
    // details (3), Pin Column (when pinning applies), then Copy.
    let downs = app.read_with(visual, |this, _| {
        let tab_id = this.active_id();
        let database_sort = this.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_find()) || this.sql_table_sortable(tab_id);
        2 * usize::from(database_sort) + 3 + 3 + usize::from(this.pinning_available(tab_id) && !this.pinning_locked(tab_id)) + 1
    });
    copy_menu_keys(visual, "down", downs);
    // Into the Copy submenu: Copy Cell is selected.
    copy_menu_keys(visual, "right", 1);
}

fn copy_menu_keys(visual: &mut gpui::VisualTestContext, key: &str, times: usize) {
    for _ in 0..times {
        visual.simulate_keystrokes(key);
    }
    visual.run_until_parked();
}

fn copy_menu_clipboard(visual: &mut gpui::VisualTestContext) -> String {
    visual.cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default()
}

/// The Copy submenu: Copy Cell, Selected Rows, All, Column Names (4 entries), then Copy As.
const COPY_MENU_COPY_AS: usize = 4;

#[gpui::test]
fn copy_as_csv_copies_the_selection_as_csv(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    copy_menu_open(&app, visual);
    copy_menu_keys(visual, "down", COPY_MENU_COPY_AS);
    copy_menu_keys(visual, "right", 1);
    // Raw, TSV, TSV with Headers, then CSV.
    copy_menu_keys(visual, "down", 3);
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    let expected = app.update(visual, |this, _| this.copy_context_selection(this.active_id(), CopyFormat::Csv).unwrap());
    let copied = copy_menu_clipboard(visual);
    assert_eq!(copied, expected);
    assert!(copied.contains(',') && !copied.contains('\t'), "{copied:?}");
}

#[gpui::test]
fn copy_as_lists_the_fourteen_text_formats_and_no_sql_one(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    copy_menu_open(&app, visual);
    copy_menu_keys(visual, "down", COPY_MENU_COPY_AS);
    copy_menu_keys(visual, "right", 1);
    // The 14th entry is the last one: Pretty JSON.
    copy_menu_keys(visual, "down", 13);
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    let expected = app.update(visual, |this, _| this.copy_context_selection(this.active_id(), CopyFormat::Pretty).unwrap());
    assert_eq!(copy_menu_clipboard(visual), expected);
    // One more key wraps to Raw: no SQL format sits between, and Raw refuses a two-cell selection.
    copy_menu_open(&app, visual);
    copy_menu_keys(visual, "down", COPY_MENU_COPY_AS);
    copy_menu_keys(visual, "right", 1);
    copy_menu_keys(visual, "down", 14);
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    app.read_with(visual, |this, _| {
        assert_eq!(this.av().detail_ui.error.as_deref(), Some("Raw copy needs one cell"));
    });
}

#[gpui::test]
fn copy_as_sql_on_a_connected_table_writes_an_insert(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    app.update(visual, |this, _| {
        let tab_id = this.workspace.active_tab().unwrap().id;
        for column in &mut this.workspace.runtime_mut(tab_id).unwrap().structure_columns {
            column.is_generated = Some(false);
            column.auto_increment = Some(false);
        }
    });
    copy_menu_open(&app, visual);
    // Copy As SQL follows Copy As; its submenu starts with SQL IN, then SQL INSERT with PK.
    copy_menu_keys(visual, "down", COPY_MENU_COPY_AS + 1);
    copy_menu_keys(visual, "right", 1);
    copy_menu_keys(visual, "down", 1);
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    let expected = app.update(visual, |this, _| this.copy_context_selection(this.active_id(), CopyFormat::SqlInsert).unwrap());
    let copied = copy_menu_clipboard(visual);
    assert_eq!(copied, expected);
    assert!(copied.starts_with("INSERT INTO"), "{copied}");
}

#[gpui::test]
fn copy_as_sql_is_a_disabled_row_when_the_result_is_no_table(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    app.update(visual, |this, _| {
        let tab_id = this.workspace.active_tab().unwrap().id;
        assert!(this.sql_copy_offered(tab_id), "a SQL connection");
        this.workspace.tab_mut(tab_id).unwrap().query_mode = None;
        assert!(this.sql_copy_offered(tab_id), "still a SQL connection");
        assert!(!this.sql_table_connected(tab_id), "but no connected table");
    });
    copy_menu_open(&app, visual);
    // The disabled row is skipped: the key after Copy As lands on Configure DSV…, which opens its dialog.
    copy_menu_keys(visual, "down", COPY_MENU_COPY_AS + 1);
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    assert!(visual.debug_bounds("copy-dsv-column").is_some(), "Configure DSV… follows Copy As");
}

#[gpui::test]
fn a_mongodb_grid_has_no_copy_as_sql(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "mongo-grid", "populated");
    app.update(visual, |this, _| {
        let tab_id = this.workspace.active_tab().unwrap().id;
        assert!(!this.sql_copy_offered(tab_id));
    });
    copy_menu_open(&app, visual);
    copy_menu_keys(visual, "down", COPY_MENU_COPY_AS + 1);
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    assert!(visual.debug_bounds("copy-dsv-column").is_none(), "Copy As insertMany follows Copy As, nothing SQL between");
    // The documents are read on a thread of their own.
    wait_until(visual, "the copy", |visual| !copy_menu_clipboard(visual).is_empty());
    let copied = copy_menu_clipboard(visual);
    assert!(copied.starts_with("db.getCollection(") && copied.contains(".insertMany(["), "{copied}");
}
