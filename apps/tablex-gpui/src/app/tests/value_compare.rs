// Compare two values (see `ddl_compare::values`), on the PostgreSQL fixture's `orders` table-data tab: the cell menu offers Compare Values for two
// selected cells, Compare with Clipboard / Mark for Compare / Compare with Marked for one; the diff opens in a Compare tab with Split / Unified.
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

/// The compare tab that was opened last: its id and what it shows.
fn vc_tab(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> u64 {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("an active tab");
        assert_eq!(tab.kind, TabKind::Compare, "the compare tab is the active one");
        tab.id
    })
}

fn vc_wait_diffed(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) {
    let app = app.clone();
    wait_until(visual, "the diff", |visual| {
        app.read_with(visual, |this, _| this.compare_tabs[&tab_id].values.as_ref().is_some_and(|values| values.result.is_some()))
    });
    settle(visual);
}

/// What the tab found: `(additions, deletions, patch)`.
fn vc_found(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) -> (usize, usize, Option<String>) {
    app.read_with(visual, |this, _| {
        let state = &this.compare_tabs[&tab_id];
        (state.additions, state.deletions, state.patch.clone())
    })
}

fn vc_mode(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) -> gpui_component::diff::DiffMode {
    app.read_with(visual, |this, cx| this.compare_tabs[&tab_id].diff.as_ref().expect("a diff").read(cx).mode())
}

#[gpui::test]
fn two_selected_cells_compare_in_a_split_tab_that_switches_to_unified_and_swaps(cx: &mut TestAppContext) {
    use gpui_component::diff::DiffMode;
    let (app, visual, orders) = sql_table_app(cx);
    // `status` of rows 1 and 2: two cells, one above the other.
    vc_menu(visual, (1, 2), (2, 2));
    assert!(visual.debug_bounds("compare-with-clipboard").is_none(), "two cells: no clipboard compare");
    assert!(visual.debug_bounds("mark-for-compare").is_none());
    let tabs = app.read_with(visual, |this, _| this.workspace.tabs().len());
    vc_click(visual, "compare-values");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().len()), tabs + 1, "the diff opens in a tab of its own");
    let tab = vc_tab(&app, visual);
    assert_ne!(tab, orders);
    vc_wait_diffed(&app, visual, tab);
    let (added, removed, patch) = vc_found(&app, visual, tab);
    assert_eq!((added, removed), (1, 1), "{patch:?}");
    let patch = patch.unwrap();
    assert!(patch.contains("\n-pending\n") && patch.contains("\n+active\n"), "{patch}");
    for selector in ["compare-tab", "compare-diff", "compare-legend", "compare-counts", "compare-split", "compare-unified", "compare-format-json", "compare-sort-keys", "compare-ignore-whitespace", "compare-swap", "compare-copy"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector} is drawn");
    }
    assert!(visual.debug_bounds("compare-refresh").is_none(), "values have nothing to fetch again");
    app.read_with(visual, |this, _| {
        let state = &this.compare_tabs[&tab];
        assert_eq!((state.left.label.as_str(), state.right.label.as_str()), ("status \u{00B7} row 2", "status \u{00B7} row 3"));
    });
    assert_eq!(vc_mode(&app, visual, tab), DiffMode::Split, "split is the default for values");

    // Unified, and back to split.
    vc_click(visual, "compare-unified");
    assert_eq!(vc_mode(&app, visual, tab), DiffMode::Unified);
    app.read_with(visual, |this, _| assert!(!this.compare_tabs[&tab].values.as_ref().unwrap().options.split));
    vc_click(visual, "compare-split");
    assert_eq!(vc_mode(&app, visual, tab), DiffMode::Split);

    // Swap: the right value is now the left one, the patch turns around, the view stays.
    vc_click(visual, "compare-swap");
    vc_wait_diffed(&app, visual, tab);
    let (added, removed, patch) = vc_found(&app, visual, tab);
    assert_eq!((added, removed), (1, 1));
    let patch = patch.unwrap();
    assert!(patch.contains("\n-active\n") && patch.contains("\n+pending\n"), "{patch}");
    app.read_with(visual, |this, _| {
        let state = &this.compare_tabs[&tab];
        assert_eq!((state.left.label.as_str(), state.right.label.as_str()), ("status \u{00B7} row 3", "status \u{00B7} row 2"));
    });
    assert_eq!(vc_mode(&app, visual, tab), DiffMode::Split);

    // Copy hands out the patch.
    vc_click(visual, "compare-copy");
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(patch.as_str()));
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
    let orders =app.read_with(visual, |this, _| this.workspace.tabs().iter().find(|tab| tab.title == "orders").map(|tab| tab.id).unwrap());
    app.update(visual, |this, cx| {
        this.workspace.activate_tab(orders);
        this.notify_chrome(cx);
    });
    settle(visual);
    vc_set_clipboard(visual, "customer-002");
    vc_menu(visual, (2, 1), (2, 1));
    vc_click(visual, "compare-with-clipboard");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    // The legend says so and the view shows the value itself, unchanged on both sides; there is no patch to copy.
    assert!(visual.debug_bounds("compare-identical-note").is_some(), "the cell and the clipboard are the same");
    assert!(visual.debug_bounds("compare-identical").is_none(), "no bare sentence in place of the value");
    assert!(visual.debug_bounds("compare-diff").is_some(), "the value is shown");
    assert_eq!(vc_found(&app, visual, tab), (0, 0, None));
    assert!(visual.debug_bounds("compare-counts").is_none());
    let unchanged = app.read_with(visual, |this, _| this.compare_tabs[&tab].values.as_ref().and_then(|values| values.result.as_ref()?.unchanged.clone()));
    assert_eq!(unchanged.as_deref(), Some("--- a/left.txt\n+++ b/right.txt\n@@ -1 +1 @@\n customer-002\n"));
}

#[gpui::test]
fn compare_with_clipboard_diffs_the_cell_against_the_text_and_says_when_there_is_none(cx: &mut TestAppContext) {
    let (app, visual, orders) = sql_table_app(cx);
    vc_set_clipboard(visual, "customer-003");
    vc_menu(visual, (2, 1), (2, 1));
    assert!(visual.debug_bounds("compare-values").is_none(), "one cell: no two-cell compare");
    vc_click(visual, "compare-with-clipboard");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    let (added, removed, patch) = vc_found(&app, visual, tab);
    assert_eq!((added, removed), (1, 1));
    assert!(patch.unwrap().contains("\n-customer-002\n"));
    app.read_with(visual, |this, _| {
        let state = &this.compare_tabs[&tab];
        assert_eq!(state.right.label, "Clipboard");
        assert_eq!(state.left.label, "name \u{00B7} row 3");
    });

    // A clipboard with nothing in it says so instead of showing a diff.
    app.update(visual, |this, cx| {
        this.workspace.activate_tab(orders);
        this.notify_chrome(cx);
    });
    settle(visual);
    vc_set_clipboard(visual, "");
    vc_menu(visual, (2, 1), (2, 1));
    vc_click(visual, "compare-with-clipboard");
    let tab = vc_tab(&app, visual);
    vc_wait_diffed(&app, visual, tab);
    assert!(visual.debug_bounds("compare-clipboard-empty").is_some());
    assert!(visual.debug_bounds("compare-diff").is_none());
}

#[gpui::test]
fn a_marked_value_compares_with_a_cell_of_another_tab(cx: &mut TestAppContext) {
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
    vc_wait_diffed(&app, visual, tab);
    app.read_with(visual, |this, _| {
        let state = &this.compare_tabs[&tab];
        let values = state.values.as_ref().unwrap();
        assert_eq!(values.left.shown(), "customer-002", "the marked value is the left side");
        assert!(state.left.label.starts_with("orders \u{00B7} name \u{00B7} row 3"), "{}", state.left.label);
        assert!(state.right.label.starts_with("fixture_table_01 \u{00B7} "), "{}", state.right.label);
    });
    assert!(visual.debug_bounds("compare-diff").is_some());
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
    let tab = vc_tab(&rig.app, rig.visual);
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
    let tab = vc_tab(&rig.app, rig.visual);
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
    rig.visual.update(|window, cx| window.dispatch_action(Box::new(CompareEditorWithClipboard), cx));
    settle(rig.visual);
    let tab = vc_tab(&rig.app, rig.visual);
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
    let tab = vc_tab(&rig.app, rig.visual);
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
    app.read_with(visual, |this, _| assert!(this.compare_tabs.is_empty()));
    // Two cells selected is not one either.
    vc_click_cell(visual, 2, 1, Default::default());
    vc_click_cell(visual, 2, 2, gpui::Modifiers::shift());
    visual.update(|window, cx| {
        app.update(cx, |this, cx| crate::app::command_palette::StaticAction::CompareCellWithClipboard.run(this, window, cx));
    });
    settle(visual);
    app.read_with(visual, |this, _| assert!(this.compare_tabs.is_empty()));
    // One cell: the diff.
    vc_click_cell(visual, 2, 1, Default::default());
    vc_set_clipboard(visual, "other");
    visual.update(|window, cx| {
        app.update(cx, |this, cx| crate::app::command_palette::StaticAction::CompareCellWithClipboard.run(this, window, cx));
    });
    settle(visual);
    let tab = vc_tab(&app, visual);
    assert_ne!(tab, orders);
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
    assert_ne!(tab, source);
    vc_wait_diffed(&app, visual, tab);
    app.read_with(visual, |this, _| {
        let state = &this.compare_tabs[&tab];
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
    assert!(visual.debug_bounds("compare-diff").is_some(), "two different documents show a diff");
}
