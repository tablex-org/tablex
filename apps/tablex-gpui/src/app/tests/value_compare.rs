// Compare two values (see `ddl_compare::values`), on the PostgreSQL fixture's `orders` table-data tab: the cell menu offers Compare Values for two
// selected cells, Compare with Clipboard / Mark for Compare / Compare with Marked for one; the diff opens in the Compare tab of the result tab's
// Value panel (one column, Split / Unified), and a compare of the SQL editor in a workspace tab.
// Fixture rows: row 0 has a NULL status, row 1 status `pending`, row 2 is `customer-002` / `active`. Real clicks and right-clicks; the diff logic is
// proved in `ddl_compare::values`.

fn vc_click_cell(visual: &mut gpui::VisualTestContext, row: usize, column: usize, modifiers: gpui::Modifiers) {
    visual.update(|window, _| {
        window.activate_window();
        window.refresh();
    });
    visual.run_until_parked();
    let cell = visual.debug_bounds(&*format!("grid-body-cell-{row}-{column}").leak()).expect("a grid cell");
    visual.simulate_click(cell.center(), modifiers);
    settle(visual);
}

fn vc_right_click(visual: &mut gpui::VisualTestContext, row: usize, column: usize) {
    let cell = visual.debug_bounds(&*format!("grid-body-cell-{row}-{column}").leak()).expect("a grid cell");
    visual.simulate_event(gpui::MouseDownEvent { button: MouseButton::Right, position: cell.center(), modifiers: Default::default(), click_count: 1, first_mouse: false });
    visual.run_until_parked();
}

fn vc_click(visual: &mut gpui::VisualTestContext, selector: &'static str) {
    let item = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is drawn"));
    visual.simulate_click(item.center(), Default::default());
    settle(visual);
}

fn vc_set_clipboard(visual: &mut gpui::VisualTestContext, text: &str) {
    visual.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned())));
}

/// Selects the cells from `(row, column)` to `to` with a click and a shift-click, then right-clicks `to`.
fn vc_menu(visual: &mut gpui::VisualTestContext, from: (usize, usize), to: (usize, usize)) {
    vc_click_cell(visual, from.0, from.1, Default::default());
    if from != to {
        vc_click_cell(visual, to.0, to.1, gpui::Modifiers::shift());
    }
    vc_right_click(visual, to.0, to.1);
}

/// The compare of the Value panel of the active result tab: the result tab stays the active one, and no workspace tab is a compare.
fn vc_tab(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> ddl_compare::CompareKey {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("an active tab");
        assert_ne!(tab.kind, TabKind::Compare, "the result tab stays the active one");
        assert!(this.panel_compares.contains_key(&tab.id), "the panel holds the compare");
        assert!(this.tab_cell_detail(tab.id).is_some_and(|state| state.open && state.tab == CellDetailTab::Compare), "the Compare tab of the panel is shown");
        ddl_compare::CompareKey::Panel(tab.id)
    })
}

/// The compare tab of the workspace that was opened last.
fn vc_workspace_tab(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> ddl_compare::CompareKey {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("an active tab");
        assert_eq!(tab.kind, TabKind::Compare, "the compare tab is the active one");
        ddl_compare::CompareKey::Tab(tab.id)
    })
}

fn vc_wait_diffed(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: ddl_compare::CompareKey) {
    let app = app.clone();
    wait_until(visual, "the diff", |visual| {
        app.read_with(visual, |this, _| this.compare_state(key).and_then(|state| state.values.as_ref()).is_some_and(|values| values.result.is_some()))
    });
    settle(visual);
}

/// What the compare found: `(additions, deletions, patch)`.
fn vc_found(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: ddl_compare::CompareKey) -> (usize, usize, Option<String>) {
    app.read_with(visual, |this, _| {
        let state = this.compare_state(key).expect("a compare");
        (state.additions, state.deletions, state.patch.clone())
    })
}

/// The labels of the two sides.
fn vc_labels(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: ddl_compare::CompareKey) -> (String, String) {
    app.read_with(visual, |this, _| {
        let state = this.compare_state(key).expect("a compare");
        (state.left.label.clone(), state.right.label.clone())
    })
}

fn vc_mode(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: ddl_compare::CompareKey) -> gpui_component::diff::DiffMode {
    app.read_with(visual, |this, cx| this.compare_state(key).expect("a compare").diff.as_ref().expect("a diff").read(cx).mode())
}

/// The workspace tab `id` is the active one again (the compare is in its panel).
fn vc_back_to(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: u64) {
    app.update(visual, |this, cx| {
        this.workspace.activate_tab(id);
        this.notify_chrome(cx);
    });
    settle(visual);
}

#[gpui::test]
fn two_selected_cells_compare_in_the_value_panel_as_two_cards_that_swap(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    // `status` of rows 1 and 2: two cells, one above the other.
    vc_menu(visual, (1, 2), (2, 2));
    assert!(visual.debug_bounds("compare-with-clipboard").is_none(), "two cells: no clipboard compare");
    assert!(visual.debug_bounds("mark-for-compare").is_none());
    assert!(visual.debug_bounds("compare-with-original").is_none(), "no staged change: nothing to compare with the original");
    let tabs = app.read_with(visual, |this, _| this.workspace.tabs().len());
    vc_click(visual, "compare-values");
    app.read_with(visual, |this, _| {
        assert_eq!(this.workspace.tabs().len(), tabs, "no workspace tab is added");
        assert_eq!(this.workspace.active_tab().unwrap().id, orders, "the result tab stays the active one");
        assert!(this.compare_tabs.is_empty());
        assert_eq!(this.tab_cell_detail(orders).unwrap().opened_tabs, vec![CellDetailTab::Compare]);
    });
    let tab = vc_tab(&app, visual);
    assert_eq!(tab, ddl_compare::CompareKey::Panel(orders));
    vc_wait_diffed(&app, visual, tab);
    let (added, removed, patch) = vc_found(&app, visual, tab);
    assert_eq!((added, removed), (1, 1), "{patch:?}");
    let patch = patch.unwrap();
    assert!(patch.contains("\n-pending\n") && patch.contains("\n+active\n"), "{patch}");
    // Two short values: a card each, no diff, no names line, no counts.
    for selector in ["cell-detail-compare", "compare-cards", "compare-card-left", "compare-card-right", "compare-options", "compare-swap", "cell-detail-compare-tab"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector} is drawn");
    }
    for selector in ["compare-diff", "compare-legend", "compare-counts", "compare-refresh", "compare-card-same"] {
        assert!(visual.debug_bounds(selector).is_none(), "{selector} is not drawn");
    }
    // The left card is above the right one.
    let (left, right) = (visual.debug_bounds("compare-card-left").unwrap(), visual.debug_bounds("compare-card-right").unwrap());
    assert!(left.bottom() < right.top(), "{left:?} above {right:?}");
    // The menu of the header: no Unified / Split for two cards, no JSON switches for no JSON; Ignore whitespace and Copy.
    vc_click(visual, "compare-options");
    assert!(visual.debug_bounds("compare-ignore-whitespace").is_some() && visual.debug_bounds("compare-copy").is_some());
    for selector in ["compare-unified", "compare-split", "compare-format-json", "compare-sort-keys"] {
        assert!(visual.debug_bounds(selector).is_none(), "{selector} is not offered");
    }
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(visual.debug_bounds("compare-ignore-whitespace").is_none(), "Escape closes the menu");
    assert_eq!(vc_labels(&app, visual, tab), ("status \u{00B7} row 2".to_owned(), "status \u{00B7} row 3".to_owned()));

    // Swap: the right value is now the left one, the patch turns around, the view stays.
    vc_click(visual, "compare-swap");
    vc_wait_diffed(&app, visual, tab);
    let (added, removed, patch) = vc_found(&app, visual, tab);
    assert_eq!((added, removed), (1, 1));
    let patch = patch.unwrap();
    assert!(patch.contains("\n-active\n") && patch.contains("\n+pending\n"), "{patch}");
    assert_eq!(vc_labels(&app, visual, tab), ("status \u{00B7} row 3".to_owned(), "status \u{00B7} row 2".to_owned()));
    assert!(visual.debug_bounds("compare-cards").is_some());

    // Copy, in the menu, hands out the patch.
    vc_click(visual, "compare-options");
    vc_click(visual, "compare-copy");
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(patch.as_str()));
}

#[gpui::test]
fn selecting_two_other_cells_compares_them_and_any_other_selection_keeps_the_last_compare(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    vc_menu(visual, (1, 2), (2, 2));
    vc_click(visual, "compare-values");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    let first = vc_found(&app, visual, tab).2.unwrap();
    assert!(first.contains("\n-pending\n") && first.contains("\n+active\n"), "{first}");

    // One cell: not a pair, the last compare stays.
    vc_click_cell(visual, 0, 2, Default::default());
    assert_eq!(vc_found(&app, visual, tab).2.as_deref(), Some(first.as_str()));
    // The first cell and the one below it: NULL against `pending`.
    vc_click_cell(visual, 1, 2, gpui::Modifiers::shift());
    vc_wait_diffed(&app, visual, tab);
    let second = vc_found(&app, visual, tab).2.unwrap();
    assert!(second.contains("\n-NULL\n") && second.contains("\n+pending\n"), "{second}");
    assert_eq!(vc_labels(&app, visual, tab), ("status \u{00B7} row 1".to_owned(), "status \u{00B7} row 2".to_owned()));
    assert!(visual.debug_bounds("compare-null-left").is_some());

    // Three cells: not a pair either; the compare of the two cells stays, and so does the tab the user is on.
    vc_click_cell(visual, 2, 2, gpui::Modifiers::shift());
    assert_eq!(vc_found(&app, visual, tab).2.as_deref(), Some(second.as_str()));
    assert_eq!(vc_labels(&app, visual, tab).0, "status \u{00B7} row 1");
    app.read_with(visual, |this, _| {
        assert_eq!(this.workspace.active_tab().unwrap().id, orders);
        assert_eq!(this.panel_compares.len(), 1);
    });

    // The same two cells again: nothing is diffed again.
    let fetch = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| app.read_with(visual, |this, _| this.compare_state(tab).unwrap().fetch);
    vc_click_cell(visual, 1, 2, Default::default());
    vc_click_cell(visual, 2, 2, gpui::Modifiers::shift());
    vc_wait_diffed(&app, visual, tab);
    let before = fetch(&app, visual);
    vc_click_cell(visual, 2, 2, gpui::Modifiers::shift());
    assert_eq!(fetch(&app, visual), before, "the same pair is not diffed again");
}

#[gpui::test]
fn a_null_cell_compares_as_null_with_a_badge_and_the_same_value_is_identical(cx: &mut TestAppContext) {
    let (app, visual, _) = sql_table_app(cx);
    // Row 0 has no status, row 1 is `pending`.
    vc_menu(visual, (0, 2), (1, 2));
    vc_click(visual, "compare-values");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    assert!(visual.debug_bounds("compare-null-left").is_some(), "the NULL side carries a badge");
    assert!(visual.debug_bounds("compare-null-right").is_none());
    let (_, _, patch) = vc_found(&app, visual, tab);
    assert!(patch.unwrap().contains("\n-NULL\n"));

    // A cell that holds the same text as the clipboard is identical to it.
    vc_set_clipboard(visual, "customer-002");
    vc_menu(visual, (2, 1), (2, 1));
    vc_click(visual, "compare-with-clipboard");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    // One card holds the value for both, and a note says they are the same; there is no patch to copy.
    assert!(visual.debug_bounds("compare-identical-note").is_some(), "the cell and the clipboard are the same");
    assert!(visual.debug_bounds("compare-identical").is_none(), "no bare sentence in place of the value");
    assert!(visual.debug_bounds("compare-card-same").is_some() && visual.debug_bounds("compare-card-left").is_none(), "the value is shown once");
    assert_eq!(vc_found(&app, visual, tab), (0, 0, None));
    assert!(visual.debug_bounds("compare-counts").is_none());
    let unchanged = app.read_with(visual, |this, _| this.compare_state(tab).unwrap().values.as_ref().and_then(|values| values.result.as_ref()?.unchanged.clone()));
    assert_eq!(unchanged.as_deref(), Some("--- a/left.txt\n+++ b/right.txt\n@@ -1 +1 @@\n customer-002\n"));
}

#[gpui::test]
fn compare_with_clipboard_diffs_the_cell_against_the_text_and_says_when_there_is_none(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    let tabs = app.read_with(visual, |this, _| this.workspace.tabs().len());
    vc_set_clipboard(visual, "customer-003");
    vc_menu(visual, (2, 1), (2, 1));
    assert!(visual.debug_bounds("compare-values").is_none(), "one cell: no two-cell compare");
    vc_click(visual, "compare-with-clipboard");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    let (added, removed, patch) = vc_found(&app, visual, tab);
    assert_eq!((added, removed), (1, 1));
    assert!(patch.unwrap().contains("\n-customer-002\n"));
    assert_eq!(vc_labels(&app, visual, tab), ("name \u{00B7} row 3".to_owned(), "Clipboard".to_owned()));
    assert_eq!(app.read_with(visual, |this, _| (this.workspace.tabs().len(), this.workspace.active_tab().unwrap().id)), (tabs, orders), "no tab of its own");

    // A clipboard with nothing in it says so instead of showing a diff.
    vc_set_clipboard(visual, "");
    vc_menu(visual, (2, 1), (2, 1));
    vc_click(visual, "compare-with-clipboard");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    assert!(visual.debug_bounds("compare-clipboard-empty").is_some());
    assert!(visual.debug_bounds("compare-diff").is_none());
}

#[gpui::test]
fn a_marked_value_compares_with_a_cell_of_another_tab_and_follows_the_selection(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    // Nothing is marked yet: the item is not offered.
    vc_menu(visual, (2, 1), (2, 1));
    assert!(visual.debug_bounds("compare-with-marked").is_none());
    vc_click(visual, "mark-for-compare");
    app.read_with(visual, |this, _| assert_eq!(this.compare_marked.as_ref().map(|marked| marked.side.shown().to_owned()).as_deref(), Some("customer-002")));

    // Another table's tab: the marked value is offered there, named by its column and row.
    let other = app.update(visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == "fixture_table_01").expect("a second table"));
    app.update(visual, |this, cx| this.handle_navigator_open(&other, cx));
    settle(visual);
    let second = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    assert_ne!(second, orders, "a table of its own");
    vc_menu(visual, (0, 0), (0, 0));
    vc_click(visual, "compare-with-marked");
    let tab = vc_tab(&app, visual);
    assert_eq!(tab, ddl_compare::CompareKey::Panel(second), "the panel of the tab the cell is in");
    vc_wait_diffed(&app, visual, tab);
    let (left, right) = vc_labels(&app, visual, tab);
    app.read_with(visual, |this, _| {
        let values = this.compare_state(tab).unwrap().values.as_ref().unwrap();
        assert_eq!(values.left.shown(), "customer-002", "the marked value is the left side");
    });
    assert!(left.starts_with("orders \u{00B7} name \u{00B7} row 3"), "{left}");
    assert!(right.starts_with("fixture_table_01 \u{00B7} ") && right.ends_with("row 1"), "{right}");
    assert!(visual.debug_bounds("compare-cards").is_some(), "two short values: two cards");

    // One other cell: the marked value against it. Two cells leave it as it is.
    vc_click_cell(visual, 1, 0, Default::default());
    vc_wait_diffed(&app, visual, tab);
    let (left, right) = vc_labels(&app, visual, tab);
    assert!(left.starts_with("orders \u{00B7} name \u{00B7} row 3") && right.ends_with("row 2"), "{left} / {right}");
    vc_click_cell(visual, 2, 0, gpui::Modifiers::shift());
    assert_eq!(vc_labels(&app, visual, tab).1, right, "two cells are not a compare with the marked value");
}

#[gpui::test]
fn the_marked_cell_is_outlined_until_its_rows_move(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    assert!(visual.debug_bounds("grid-marked-cell-2-1").is_none());
    vc_menu(visual, (2, 1), (2, 1));
    vc_click(visual, "mark-for-compare");
    assert!(visual.debug_bounds("grid-marked-cell-2-1").is_some(), "the marked cell is outlined");

    // Marking another cell moves the outline.
    vc_menu(visual, (1, 2), (1, 2));
    vc_click(visual, "mark-for-compare");
    assert!(visual.debug_bounds("grid-marked-cell-2-1").is_none());
    assert!(visual.debug_bounds("grid-marked-cell-1-2").is_some());

    // Compare with Marked: the cell it is compared with gets an outline of its own, and keeps it when the selection
    // moves to more cells than a compare takes.
    vc_menu(visual, (3, 2), (3, 2));
    vc_click(visual, "compare-with-marked");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    assert!(visual.debug_bounds("grid-compared-cell-3-2").is_some(), "the target is outlined");
    assert!(visual.debug_bounds("grid-marked-cell-1-2").is_some(), "the marked cell keeps its own");
    assert!(visual.debug_bounds("grid-compared-cell-1-2").is_none(), "one outline per cell");
    // One other cell is the new target (the compare follows it); more cells than that leave it where it is.
    vc_click_cell(visual, 0, 0, Default::default());
    vc_wait_diffed(&app, visual, tab);
    assert!(visual.debug_bounds("grid-compared-cell-3-2").is_none());
    assert!(visual.debug_bounds("grid-compared-cell-0-0").is_some(), "the outline follows the target");
    vc_click_cell(visual, 2, 1, gpui::Modifiers::shift());
    assert!(visual.debug_bounds("grid-compared-cell-0-0").is_some(), "still the compared cell");

    // A sort moves the rows: the value stays marked, the outline goes.
    app.update_in(visual, |this, window, cx| this.sort_column_page(orders, 1, true, window, cx));
    settle(visual);
    assert!(visual.debug_bounds("grid-marked-cell-1-2").is_none());
    assert!(visual.debug_bounds("grid-compared-cell-0-0").is_none(), "the compare closed with the panel");
    app.read_with(visual, |this, _| {
        let marked = this.compare_marked.as_ref().expect("still marked");
        assert!(marked.cell.is_none());
    });
}

#[gpui::test]
fn the_marked_cell_menu_clears_the_mark_in_place_of_marking_it(cx: &mut TestAppContext) {
    let (app, visual, _) = sql_table_app(cx);
    vc_menu(visual, (2, 1), (2, 1));
    assert!(visual.debug_bounds("clear-compare-mark").is_none(), "nothing is marked: nothing to clear");
    vc_click(visual, "mark-for-compare");
    assert!(visual.debug_bounds("grid-marked-cell-2-1").is_some());

    // Another cell is marked by the same item, and compares with the marked one.
    vc_menu(visual, (0, 0), (0, 0));
    assert!(visual.debug_bounds("mark-for-compare").is_some() && visual.debug_bounds("compare-with-marked").is_some());
    assert!(visual.debug_bounds("clear-compare-mark").is_none());
    visual.simulate_keystrokes("escape");
    settle(visual);

    // On the marked cell, the item clears the mark instead; no compare with itself.
    vc_menu(visual, (2, 1), (2, 1));
    assert!(visual.debug_bounds("mark-for-compare").is_none() && visual.debug_bounds("compare-with-marked").is_none());
    vc_click(visual, "clear-compare-mark");
    assert!(visual.debug_bounds("grid-marked-cell-2-1").is_none(), "the outline goes");
    app.read_with(visual, |this, _| assert!(this.compare_marked.is_none()));
    vc_menu(visual, (2, 1), (2, 1));
    assert!(visual.debug_bounds("mark-for-compare").is_some(), "the cell can be marked again");
    assert!(visual.debug_bounds("compare-with-marked").is_none() && visual.debug_bounds("clear-compare-mark").is_none());
}

#[gpui::test]
fn a_compare_with_the_clipboard_follows_the_selected_cell_and_reads_the_clipboard_again(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    vc_set_clipboard(visual, "customer-003");
    vc_menu(visual, (2, 1), (2, 1));
    vc_click(visual, "compare-with-clipboard");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vc_labels(&app, visual, tab), ("name \u{00B7} row 3".to_owned(), "Clipboard".to_owned()));

    // Another cell, another text on the clipboard: the compare is of both.
    vc_set_clipboard(visual, "elsewhere");
    vc_click_cell(visual, 1, 1, Default::default());
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vc_labels(&app, visual, tab).0, "name \u{00B7} row 2");
    let patch = vc_found(&app, visual, tab).2.unwrap();
    assert!(patch.contains("\n+elsewhere\n"), "{patch}");
    // Two cells keep it.
    vc_click_cell(visual, 2, 1, gpui::Modifiers::shift());
    assert_eq!(vc_labels(&app, visual, tab).0, "name \u{00B7} row 2");
    app.read_with(visual, |this, _| assert_eq!(this.workspace.active_tab().unwrap().id, orders));
}

#[gpui::test]
fn the_toggles_work_on_json_and_whitespace(cx: &mut TestAppContext) {
    // The clipboard holds the same document as the editor's text with its keys in another order and other spacing.
    let mut rig = ExplainRig::new(cx);
    let editor_tab = rig.tab(ConnectionKind::Postgres, "{\"b\": 1, \"a\": {\"y\": 2, \"x\": 3}}");
    sql_select(&mut rig, editor_tab, 0..0);
    vc_set_clipboard(rig.visual, "{ \"a\": {\"x\": 3, \"y\": 2}, \"b\": 1 }");
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(CompareEditorWithClipboard), cx));
    settle(rig.visual);
    let tab = vc_workspace_tab(&rig.app, rig.visual);
    vc_wait_diffed(&rig.app, rig.visual, tab);
    let (added, removed, _) = vc_found(&rig.app, rig.visual, tab);
    assert!(added > 0 && removed > 0, "formatted, the keys are in another order");
    // Sort keys: the same document.
    vc_click(rig.visual, "compare-sort-keys");
    vc_wait_diffed(&rig.app, rig.visual, tab);
    assert!(rig.rendered("compare-identical-note") && rig.rendered("compare-diff"), "sorted, the two are the same document, shown once formatted");
    vc_click(rig.visual, "compare-sort-keys");
    vc_wait_diffed(&rig.app, rig.visual, tab);
    assert!(rig.rendered("compare-diff"));
    // Format JSON off: the text as it is, one line against one line; sorting is off the table.
    vc_click(rig.visual, "compare-format-json");
    vc_wait_diffed(&rig.app, rig.visual, tab);
    let (added, removed, patch) = vc_found(&rig.app, rig.visual, tab);
    assert_eq!((added, removed), (1, 1), "{patch:?}");
    assert!(!rig.rendered("compare-null-left"));
}

#[gpui::test]
fn only_whitespace_is_told_and_can_be_ignored(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let editor_tab = rig.tab(ConnectionKind::Postgres, "select  1,\n    2");
    sql_select(&mut rig, editor_tab, 0..0);
    vc_set_clipboard(rig.visual, "select 1,\n2");
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(CompareEditorWithClipboard), cx));
    settle(rig.visual);
    let tab = vc_workspace_tab(&rig.app, rig.visual);
    vc_wait_diffed(&rig.app, rig.visual, tab);
    assert!(rig.rendered("compare-diff") && rig.rendered("compare-whitespace-note"), "the diff is there and says the whitespace is all that differs");
    vc_click(rig.visual, "compare-ignore-whitespace");
    vc_wait_diffed(&rig.app, rig.visual, tab);
    assert!(rig.rendered("compare-whitespace-only") && !rig.rendered("compare-diff"), "ignored: nothing left to show");
    assert_eq!(vc_found(&rig.app, rig.visual, tab).2, None);
}

#[gpui::test]
fn the_editor_compares_its_selection_with_the_clipboard_and_the_palette_offers_it(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let editor_tab = rig.tab(ConnectionKind::Postgres, "select 1;\nselect 2;");
    let titles = rig.app.update(rig.visual, |this, _| this.palette_action_titles());
    for title in ["Compare Selection with Clipboard", "Compare Cell with Clipboard"] {
        assert!(titles.iter().any(|t| t == title), "{title} in {titles:?}");
    }
    // The menu row is the action the shell handles.
    let rows = crate::app::assistant::editor_menu_rows(crate::app::assistant::Editing { cut: false, copy: false, paste: true }, Default::default());
    assert!(rows.iter().any(|row| row.label == "Compare Selection with Clipboard" && !row.disabled));

    // With a selection, only the selection is compared.
    sql_select(&mut rig, editor_tab, 10..19);
    vc_set_clipboard(rig.visual, "select 3;");
    let tabs = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len());
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(CompareEditorWithClipboard), cx));
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len()), tabs + 1, "an editor has no grid and no panel: the compare is a tab");
    let tab = vc_workspace_tab(&rig.app, rig.visual);
    vc_wait_diffed(&rig.app, rig.visual, tab);
    let (_, _, patch) = vc_found(&rig.app, rig.visual, tab);
    let patch = patch.unwrap();
    assert!(patch.contains("\n-select 2;\n") && patch.contains("\n+select 3;\n") && !patch.contains("select 1"), "{patch}");

    // With none, the whole text.
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.activate_tab(editor_tab);
        this.notify_chrome(cx);
    });
    settle(rig.visual);
    sql_select(&mut rig, editor_tab, 0..0);
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(CompareEditorWithClipboard), cx));
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len()), tabs + 1, "the Compare Values tab is used again");
    let tab = vc_workspace_tab(&rig.app, rig.visual);
    vc_wait_diffed(&rig.app, rig.visual, tab);
    let (_, _, patch) = vc_found(&rig.app, rig.visual, tab);
    assert!(patch.unwrap().contains("-select 1;"), "the whole text is on the left");
}

#[gpui::test]
fn the_cell_detail_toolbar_compares_its_cell_with_the_clipboard(cx: &mut TestAppContext) {
    let (app, visual, _) = sql_table_app(cx);
    vc_click_cell(visual, 2, 1, Default::default());
    app.update(visual, |this, cx| {
        let tab_id = this.active_id();
        this.open_cell_detail_tab(tab_id, crate::cell_detail::CellDetailTab::Details, cx);
    });
    settle(visual);
    vc_set_clipboard(visual, "customer-009");
    vc_click(visual, "cell-detail-compare-clipboard");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    let (added, removed, patch) = vc_found(&app, visual, tab);
    assert_eq!((added, removed), (1, 1), "{patch:?}");
    assert!(patch.unwrap().contains("\n-customer-002\n"));
}

#[gpui::test]
fn the_palette_compares_the_selected_cell_and_asks_for_one_when_there_is_none(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    let notes = visual.update(|window, cx| window.notifications(cx).len());
    // Nothing selected: a notification, no tab.
    visual.update(|window, cx| {
        app.update(cx, |this, cx| crate::app::command_palette::StaticAction::CompareCellWithClipboard.run(this, window, cx));
    });
    settle(visual);
    assert_eq!(visual.update(|window, cx| window.notifications(cx).len()), notes + 1);
    app.read_with(visual, |this, _| assert!(this.compare_tabs.is_empty() && this.panel_compares.is_empty()));
    // Two cells selected is not one either.
    vc_click_cell(visual, 2, 1, Default::default());
    vc_click_cell(visual, 2, 2, gpui::Modifiers::shift());
    visual.update(|window, cx| {
        app.update(cx, |this, cx| crate::app::command_palette::StaticAction::CompareCellWithClipboard.run(this, window, cx));
    });
    settle(visual);
    app.read_with(visual, |this, _| assert!(this.compare_tabs.is_empty() && this.panel_compares.is_empty()));
    // One cell: the diff.
    vc_click_cell(visual, 2, 1, Default::default());
    vc_set_clipboard(visual, "other");
    visual.update(|window, cx| {
        app.update(cx, |this, cx| crate::app::command_palette::StaticAction::CompareCellWithClipboard.run(this, window, cx));
    });
    settle(visual);
    let tab = vc_tab(&app, visual);
    assert_eq!(tab, ddl_compare::CompareKey::Panel(orders));
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vc_found(&app, visual, tab).0, 1);
}

#[gpui::test]
fn two_selected_documents_compare_as_sorted_relaxed_json_in_a_document_store(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "mongo-grid", "populated");
    visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    visual.update(|window, _| window.activate_window());
    settle(visual);
    let source = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    // Two rows: one cell of the first, shift-click on the second; the document compare is offered next to the cell compare.
    vc_menu(visual, (0, 0), (1, 0));
    assert!(visual.debug_bounds("compare-documents").is_some(), "two rows of a document store");
    assert!(visual.debug_bounds("compare-values").is_some(), "and two cells");
    vc_click(visual, "compare-documents");
    let tab = vc_tab(&app, visual);
    assert_eq!(tab, ddl_compare::CompareKey::Panel(source));
    vc_wait_diffed(&app, visual, tab);
    app.read_with(visual, |this, _| {
        let state = this.compare_state(tab).unwrap();
        let values = state.values.as_ref().unwrap();
        for side in [&values.left, &values.right] {
            let document: serde_json::Value = serde_json::from_str(side.shown()).expect("a document is JSON text");
            let keys: Vec<_> = document.as_object().expect("an object").keys().cloned().collect();
            let mut sorted = keys.clone();
            sorted.sort();
            assert_eq!(keys, sorted, "the keys are in order");
            assert!(side.shown().starts_with("{\n  \""), "pretty printed: {}", side.shown());
        }
        assert_eq!((state.left.label.as_str(), state.right.label.as_str()), ("row 1", "row 2"));
    });
    assert!(visual.debug_bounds("compare-diff").is_some() && visual.debug_bounds("compare-cards").is_none(), "two different documents show a diff");

    // Several lines: the menu offers one column or two; the narrow panel starts in one.
    use gpui_component::diff::DiffMode;
    assert_eq!(vc_mode(&app, visual, tab), DiffMode::Unified, "the narrow panel starts in one column");
    vc_click(visual, "compare-options");
    vc_click(visual, "compare-split");
    assert_eq!(vc_mode(&app, visual, tab), DiffMode::Split);
    app.read_with(visual, |this, _| assert!(this.compare_state(tab).unwrap().values.as_ref().unwrap().options.split));
    vc_click(visual, "compare-options");
    vc_click(visual, "compare-unified");
    assert_eq!(vc_mode(&app, visual, tab), DiffMode::Unified);
}

#[gpui::test]
fn a_second_editor_compare_uses_the_compare_values_tab_again(cx: &mut TestAppContext) {
    let mut rig = ExplainRig::new(cx);
    let editor_tab = rig.tab(ConnectionKind::Postgres, "select 1");
    sql_select(&mut rig, editor_tab, 0..0);
    vc_set_clipboard(rig.visual, "select 2");
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(CompareEditorWithClipboard), cx));
    settle(rig.visual);
    let tab = vc_workspace_tab(&rig.app, rig.visual);
    vc_wait_diffed(&rig.app, rig.visual, tab);
    let tabs = rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len());

    // Back in the editor, another clipboard: the same tab, with the new pair.
    vc_back_to(&rig.app, rig.visual, editor_tab);
    vc_set_clipboard(rig.visual, "select 3");
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(CompareEditorWithClipboard), cx));
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().len()), tabs, "no second tab");
    assert_eq!(vc_workspace_tab(&rig.app, rig.visual), tab, "the tab of the first one");
    vc_wait_diffed(&rig.app, rig.visual, tab);
    assert!(vc_found(&rig.app, rig.visual, tab).2.unwrap().contains("\n+select 3\n"));
}

#[gpui::test]
fn the_compare_of_the_panel_goes_with_its_tab_the_panel_and_the_result_tab(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    let compare = |visual: &mut gpui::VisualTestContext| {
        vc_menu(visual, (1, 2), (2, 2));
        vc_click(visual, "compare-values");
    };
    // The panel's Compare tab closed with its x, next to the Value tab, which stays.
    app.update(visual, |this, cx| this.open_cell_detail_tab(orders, CellDetailTab::Details, cx));
    settle(visual);
    compare(visual);
    assert!(app.read_with(visual, |this, _| this.panel_compares.contains_key(&orders)));
    vc_click(visual, "cell-detail-compare-tab-close");
    app.read_with(visual, |this, _| {
        assert!(this.panel_compares.is_empty(), "the Compare tab closed: nothing is kept");
        assert!(this.tab_cell_detail(orders).unwrap().open, "the Value tab is still there");
    });

    // Close Others on the Value tab.
    compare(visual);
    app.update(visual, |this, cx| this.close_other_cell_detail_tabs(orders, CellDetailTab::Details, cx));
    app.read_with(visual, |this, _| assert!(this.panel_compares.is_empty()));

    // The whole panel closed.
    compare(visual);
    vc_click(visual, "cell-detail-close");
    assert!(app.read_with(visual, |this, _| this.panel_compares.is_empty()));

    // The result tab closed.
    compare(visual);
    assert!(app.read_with(visual, |this, _| this.panel_compares.contains_key(&orders)));
    app.update(visual, |this, cx| this.close_tab(orders, cx));
    settle(visual);
    assert!(app.read_with(visual, |this, _| this.panel_compares.is_empty()));
}

/// Types `text` into the cell at `(row, column)` with the real inline editor: the change is staged, not applied.
fn vc_stage_edit(visual: &mut gpui::VisualTestContext, app: &gpui::Entity<AppRoot>, row: usize, column: usize, text: &str) {
    value_double_click_cell(visual, row, column);
    let editor = app.read_with(visual, |this, _| this.av().grid_ui.inline_edit.as_ref().expect("the inline editor is open").editor.clone());
    match (editor.as_input(), editor.as_textarea()) {
        (Some(input), _) => input.update_in(visual, |state, window, cx| state.set_value(text, window, cx)),
        (_, Some(area)) => area.update_in(visual, |state, window, cx| state.set_value(text, window, cx)),
        _ => panic!("a single-line or multi-line editor"),
    }
    app.update_in(visual, |this, window, cx| {
        let tab = this.active_id();
        this.commit_inline_edit(tab, InlineEditExit::Submit, Some(window), cx);
    });
    settle(visual);
}

#[gpui::test]
fn compare_with_original_shows_a_staged_edit_against_the_stored_value_and_follows_the_selection(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    // No staged change: no item.
    vc_menu(visual, (2, 1), (2, 1));
    assert!(visual.debug_bounds("compare-with-original").is_none());
    visual.simulate_keystrokes("escape");
    settle(visual);

    vc_stage_edit(visual, &app, 2, 1, "customer-222");
    app.read_with(visual, |this, _| assert_eq!(this.workspace.runtime(orders).unwrap().pending_edits.len(), 1));
    vc_click_cell(visual, 2, 1, Default::default());
    vc_right_click(visual, 2, 1);
    assert!(visual.debug_bounds("compare-with-original").is_some(), "a cell with a staged change offers it");
    assert!(visual.debug_bounds("compare-with-clipboard").is_some());
    vc_click(visual, "compare-with-original");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vc_labels(&app, visual, tab), ("name \u{00B7} row 3 \u{00B7} Original".to_owned(), "name \u{00B7} row 3 \u{00B7} Edited".to_owned()));
    let patch = vc_found(&app, visual, tab).2.unwrap();
    assert!(patch.contains("\n-customer-002\n") && patch.contains("\n+customer-222\n"), "{patch}");

    // Another cell without a change: the last compare stays. Another staged one: it is compared.
    vc_click_cell(visual, 1, 1, Default::default());
    assert_eq!(vc_labels(&app, visual, tab).0, "name \u{00B7} row 3 \u{00B7} Original");
    vc_stage_edit(visual, &app, 1, 1, "zed");
    vc_click_cell(visual, 2, 1, Default::default());
    vc_click_cell(visual, 1, 1, Default::default());
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vc_labels(&app, visual, tab).0, "name \u{00B7} row 2 \u{00B7} Original");
    assert!(vc_found(&app, visual, tab).2.unwrap().contains("\n+zed\n"));

    // A NULL stored value against a text edit: the NULL handling of the other compares.
    vc_stage_edit(visual, &app, 0, 2, "filled");
    vc_click_cell(visual, 0, 2, Default::default());
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vc_labels(&app, visual, tab).0, "status \u{00B7} row 1 \u{00B7} Original");
    assert!(visual.debug_bounds("compare-null-left").is_some(), "the stored side is NULL");
    assert!(vc_found(&app, visual, tab).2.unwrap().contains("\n-NULL\n"));
}

#[gpui::test]
fn the_value_panel_editor_offers_compare_with_original_when_the_draft_differs(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    vc_click_cell(visual, 2, 1, Default::default());
    app.update(visual, |this, cx| this.open_cell_detail_tab(orders, CellDetailTab::Details, cx));
    settle(visual);
    vc_click(visual, "cell-detail-edit");
    assert!(visual.debug_bounds("cell-detail-compare-original").is_none(), "the draft is the stored value");
    let editor = app.read_with(visual, |this, _| this.view(orders).detail_ui.edit.as_ref().expect("the editor").editor.clone());
    app.update_in(visual, |_, window, cx| editor.set_value("customer-777", window, cx));
    settle(visual);
    assert!(visual.debug_bounds("cell-detail-compare-original").is_some(), "the draft differs");
    vc_click(visual, "cell-detail-compare-original");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vc_labels(&app, visual, tab), ("name \u{00B7} row 3 \u{00B7} Original".to_owned(), "name \u{00B7} row 3 \u{00B7} Edited".to_owned()));
    let patch = vc_found(&app, visual, tab).2.unwrap();
    assert!(patch.contains("\n-customer-002\n") && patch.contains("\n+customer-777\n"), "{patch}");
    app.read_with(visual, |this, _| {
        assert!(this.workspace.runtime(orders).unwrap().pending_edits.is_empty(), "nothing is staged by a compare");
        assert!(this.view(orders).detail_ui.edit.is_some(), "the draft is still being edited");
    });
}
