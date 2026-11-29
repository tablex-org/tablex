// The Mongo Document view's list of documents: a click gives it the keyboard, Up / Down / PageUp /
// PageDown / Home / End then move the selected document in both the Tree and the JSON view,
// and every row spans the list. Real clicks and keys on the Mongo fixture (200 documents).

fn selected_document(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) -> Option<usize> {
    app.read_with(visual, |this, _| {
        this.workspace.runtime(tab_id).unwrap().mongo.inspector.selected.map(|key| key.row_index as usize)
    })
}

fn document_count(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) -> usize {
    app.read_with(visual, |this, _| this.grid(tab_id).row_count())
}

/// The right panel shows document `row` (the fixture names its documents `mongo-customer-NNN` after
/// their row): the JSON viewer's text, or the Tree's document.
fn shown_document_is(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64, tree: bool, row: usize) -> bool {
    let name = format!("mongo-customer-{row:03}");
    if tree {
        return tree_document(app, visual, tab_id).to_string().contains(&name);
    }
    app.read_with(visual, |this, cx| {
        this.view(tab_id).json_views.mongo_doc.as_ref().is_some_and(|viewer| viewer.state.read(cx).value().contains(&name))
    })
}

/// The Document view with a full page of 200 documents.
fn long_list_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, u64) {
    let (app, visual, tab_id) = document_edit_app(cx);
    app.update(visual, |this, cx| this.set_output_limit(tab_id, 200, cx));
    for _ in 0..3 {
        settle(visual);
    }
    (app, visual, tab_id)
}

fn key(visual: &mut gpui::VisualTestContext, keys: &str) {
    visual.simulate_keystrokes(keys);
    settle(visual);
}

#[gpui::test]
fn the_list_keys_move_the_document_in_the_json_and_the_tree_view(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = long_list_app(cx);
    let count = document_count(&app, visual, tab_id);
    assert_eq!(count, 200, "a full page"); assert!(count >= 100, "a long list: {count}");
    for tree in [false, true] {
        if tree {
            app.update(visual, |this, cx| this.toggle_mongo_document_view(tab_id, cx));
            settle(visual);
        }
        // The previous round ended at the bottom of the list.
        app.update(visual, |this, _| {
            this.view(tab_id).mongo_document_scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        });
        settle(visual);
        click_debug(visual, "mongo-document-row-3");
        assert_eq!(selected_document(&app, visual, tab_id), Some(3), "the click selects");
        assert!(shown_document_is(&app, visual, tab_id, tree, 3));

        key(visual, "down");
        assert_eq!(selected_document(&app, visual, tab_id), Some(4), "Down (tree: {tree})");
        assert!(shown_document_is(&app, visual, tab_id, tree, 4), "the right panel follows (tree: {tree})");
        key(visual, "down");
        key(visual, "up");
        assert_eq!(selected_document(&app, visual, tab_id), Some(4), "Down, Down, Up (tree: {tree})");
        key(visual, "home");
        assert_eq!(selected_document(&app, visual, tab_id), Some(0), "Home");
        key(visual, "up");
        assert_eq!(selected_document(&app, visual, tab_id), Some(0), "Up stops at the first");
        key(visual, "pagedown");
        let page = selected_document(&app, visual, tab_id).unwrap();
        assert!(page > 3 && page < count, "PageDown moves a screenful: {page}");
        key(visual, "pageup");
        assert_eq!(selected_document(&app, visual, tab_id), Some(0), "PageUp comes back");
        key(visual, "end");
        assert_eq!(selected_document(&app, visual, tab_id), Some(count - 1), "End");
        assert!(shown_document_is(&app, visual, tab_id, tree, count - 1));
        key(visual, "down");
        assert_eq!(selected_document(&app, visual, tab_id), Some(count - 1), "Down stops at the last");
    }
}

#[gpui::test]
fn the_selected_document_scrolls_into_view(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = long_list_app(cx);
    let count = document_count(&app, visual, tab_id);
    click_debug(visual, "mongo-document-row-3");
    key(visual, "end");
    let last = tree_selector("mongo-document-row", count - 1);
    let row = visual.debug_bounds(last).expect("the last row is laid out after End");
    let list = visual.debug_bounds("mongo-document-list").expect("the list");
    assert!(row.top() >= list.top() && row.bottom() <= list.bottom() + gpui::px(1.0), "{row:?} inside {list:?}");
    // Walking up from the end keeps the row in view too.
    for _ in 0..30 {
        key(visual, "up");
    }
    let row = visual
        .debug_bounds(tree_selector("mongo-document-row", count - 31))
        .expect("the selected row is laid out");
    assert!(row.top() >= list.top() && row.bottom() <= list.bottom() + gpui::px(1.0), "{row:?} inside {list:?}");
}

#[gpui::test]
fn no_document_moves_while_one_is_edited_or_while_typing_in_the_filter(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = document_edit_app(cx);
    click_debug(visual, "mongo-document-row-3");
    // The filter field has the keyboard: its Down is its own.
    click_debug(visual, "mongo-filter-field");
    key(visual, "down");
    assert_eq!(selected_document(&app, visual, tab_id), Some(3), "a key typed in the filter is not the list's");

    click_debug(visual, "mongo-document-row-3");
    open_document_editor(visual);
    assert!(document_edit_open(&app, visual, tab_id));
    key(visual, "down");
    assert_eq!(selected_document(&app, visual, tab_id), Some(3), "a key typed in the editor is not the list's");
    // And the list refuses on its own while the editor is open.
    let moved = app.update(visual, |this, cx| this.move_mongo_document(tab_id, "down", gpui::Modifiers::default(), cx));
    assert!(moved, "the key is consumed");
    assert_eq!(selected_document(&app, visual, tab_id), Some(3), "no other document");
    assert!(app.read_with(visual, |this, _| this.view(tab_id).detail_ui.error.clone().is_some_and(|m| m.contains("Save or cancel"))));
}

#[gpui::test]
fn every_row_spans_the_width_of_the_list(cx: &mut TestAppContext) {
    let (_app, visual, _tab_id) = document_edit_app(cx);
    let list = visual.debug_bounds("mongo-document-list").expect("the list");
    for row in [0usize, 1, 2, 3] {
        let bounds = visual.debug_bounds(tree_selector("mongo-document-row", row)).expect("a row");
        assert_eq!(bounds.size.width, list.size.width, "row {row} fills the list");
        assert_eq!(bounds.left(), list.left(), "row {row} starts at the list's edge");
    }
}

/// The fixture's RowFields of `row` (what a driver read returns), for the page the tab shows.
fn fixture_row_fields(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64, row: usize) -> engine_driver_api::RowFields {
    app.read_with(visual, |this, _| {
        let page_id = this.workspace.runtime(tab_id).unwrap().driver_page_id.unwrap();
        this.scenario_ui.service.as_ref().unwrap().fixture().inspect_mongo_row(page_id, row as u64).unwrap()
    })
}

fn snapshot_name(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) -> Option<String> {
    app.read_with(visual, |this, _| {
        let snapshot = this.workspace.runtime(tab_id).unwrap().mongo.inspector.snapshot.clone()?;
        snapshot.document["name"].as_str().map(str::to_string)
    })
}

#[gpui::test]
fn a_late_read_of_an_earlier_document_never_replaces_the_selected_one(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = document_edit_app(cx);
    let page_id = app.read_with(visual, |this, _| this.workspace.runtime(tab_id).unwrap().driver_page_id.unwrap());
    let key = |row: u64| crate::mongo_result::MongoDocumentKey { page_id, row_index: row };
    let early = fixture_row_fields(&app, visual, tab_id, 5);
    let late_error = "late read failed".to_string();

    // Row 6 is selected and its read is still under way (the inspector is loading) when the
    // read of row 5, started earlier, lands: it is dropped.
    app.update(visual, |this, _| {
        this.workspace.runtime_mut(tab_id).unwrap().mongo.inspector.select(key(6));
        this.finish_mongo_inspection(tab_id, key(5), Ok(early.clone()));
        this.finish_mongo_inspection(tab_id, key(5), Err(late_error.clone()));
        let inspector = &this.workspace.runtime(tab_id).unwrap().mongo.inspector;
        assert!(inspector.snapshot.is_none() && inspector.loading && inspector.error.is_none(), "the early read was ignored");
    });
    // Row 6's own read lands, then the early one again: row 6 stays.
    let own = fixture_row_fields(&app, visual, tab_id, 6);
    app.update(visual, |this, _| {
        this.finish_mongo_inspection(tab_id, key(6), Ok(own));
        this.finish_mongo_inspection(tab_id, key(5), Ok(early));
        this.finish_mongo_inspection(tab_id, key(5), Err(late_error));
    });
    assert_eq!(snapshot_name(&app, visual, tab_id).as_deref(), Some("mongo-customer-006"));
    assert_eq!(app.read_with(visual, |this, _| this.workspace.runtime(tab_id).unwrap().mongo.inspector.error.clone()), None);
}

/// Adds documents with the given ids to the fixture collection of the tab and runs the find
/// again, sorted by `_id`.
fn add_documents_with_ids(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    tab_id: u64,
    ids: &[serde_json::Value],
    sort: &str,
) {
    app.update(visual, |this, _| {
        let tab = this.workspace.tab(tab_id).unwrap();
        let (connection, database, collection) = (tab.connection_id.clone(), tab.database.clone(), tab.collection.clone());
        let requests = ids
            .iter()
            .map(|id| engine_driver_api::MutationRequest {
                operation_id: crate::mongo_result::STAGED_OPERATION_ID,
                kind: "insert".into(),
                database: Some(database.clone()),
                object: Some(collection.clone()),
                identity: serde_json::Value::Null,
                payload: serde_json::json!({"_id": id, "name": "long-id"}),
            })
            .collect::<Vec<_>>();
        this.scenario_ui
            .service
            .as_mut()
            .unwrap()
            .fixture_mut()
            .apply_mongo_mutations(&connection, &database, &collection, &requests)
            .expect("seed the long ids");
    });
    let collection = app.read_with(visual, |this, _| this.workspace.tab(tab_id).unwrap().collection.clone());
    live_run(app, visual, tab_id, &collection, "", sort);
    app.update(visual, |this, cx| {
        this.workspace.runtime_mut(tab_id).unwrap().mongo.view = crate::mongo_result::MongoResultView::Document;
        cx.notify();
    });
    for _ in 0..3 {
        settle(visual);
    }
}

fn set_list_scroll_x(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64, x: gpui::Pixels) {
    app.update(visual, |this, cx| {
        this.view(tab_id).mongo_document_scroll.0.borrow().base_handle.set_offset(gpui::point(x, gpui::px(0.0)));
        cx.notify();
    });
    settle(visual);
}

/// (the widest row's content, the list's viewport) widths, as the list measured them.
fn list_content_widths(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) -> (gpui::Pixels, gpui::Pixels) {
    app.read_with(visual, |this, _| {
        let size = this.view(tab_id).mongo_document_scroll.0.borrow().last_item_size.expect("the list was laid out");
        (size.contents.width, size.item.width)
    })
}

#[gpui::test]
fn a_long_id_scrolls_the_list_sideways_and_every_band_keeps_the_width(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = document_edit_app(cx);
    // Sorted by `_id` the strings come first: "a" (row 0), the 200-character one (row 1).
    let long = format!("a{}", "x".repeat(199));
    add_documents_with_ids(&app, visual, tab_id, &[serde_json::json!("a"), serde_json::json!(long)], r#"{"_id":1}"#);
    let list = visual.debug_bounds("mongo-document-list").expect("the list");
    let (content, viewport) = list_content_widths(&app, visual, tab_id);
    // The label is cut at 48 characters (`mongo_document_preview`), so the widest row is ~390px: wider
    // than the 300px list, which scrolls sideways by the difference.
    assert!(content > viewport + gpui::px(50.0), "the 200-character id (row 1, not the first) sets the scroll width: {content:?} vs {viewport:?}");
    let short = visual.debug_bounds("mongo-document-row-0").expect("the short id's row");
    let wide = visual.debug_bounds("mongo-document-row-1").expect("the long id's row");
    assert_eq!(short.size.width, list.size.width, "the short row fills the list");
    assert!(wide.size.width >= content - gpui::px(1.0), "the long row is as wide as its id: {:?}", wide.size.width);

    // Down from the short row to the long one, then on: the keys work on the long list.
    click_debug(visual, "mongo-document-row-0");
    assert_eq!(selected_document(&app, visual, tab_id), Some(0));
    key(visual, "down");
    assert_eq!(selected_document(&app, visual, tab_id), Some(1));

    // Scrolled to the far end, the short rows still reach both edges of the viewport, the selected
    // one too (the band follows the scroll), and the long id's end is in view.
    set_list_scroll_x(&app, visual, tab_id, -(content - viewport));
    let list = visual.debug_bounds("mongo-document-list").expect("the list");
    for row in [0usize, 1, 2, 3] {
        let bounds = visual.debug_bounds(tree_selector("mongo-document-row", row)).expect("a row");
        assert!(bounds.left() <= list.left() + gpui::px(1.0) && bounds.right() >= list.right() - gpui::px(1.0), "row {row} {bounds:?} covers the viewport {list:?}");
    }
    key(visual, "up");
    assert_eq!(selected_document(&app, visual, tab_id), Some(0), "keys work while scrolled");
    let selected = visual.debug_bounds("mongo-document-row-0").expect("the selected row");
    assert!(selected.left() <= list.left() + gpui::px(1.0) && selected.right() >= list.right() - gpui::px(1.0), "the selection band covers the scrolled viewport");
    // Back at the left edge nothing is left over.
    set_list_scroll_x(&app, visual, tab_id, gpui::px(0.0));
    let short = visual.debug_bounds("mongo-document-row-0").expect("row 0");
    assert_eq!(short.size.width, list.size.width);
}

#[gpui::test]
fn a_compound_id_shows_as_one_row_that_fills_the_list_and_selects(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = document_edit_app(cx);
    let compound = serde_json::json!({"tenant": "t-0001", "region": "eu-west-1", "sequence": {"$numberLong": "42"}});
    // Descending, the object id (`{"tenant"…`) sorts before the ObjectIds.
    add_documents_with_ids(&app, visual, tab_id, &[compound], r#"{"_id":-1}"#);
    let list = visual.debug_bounds("mongo-document-list").expect("the list");
    let row = visual.debug_bounds("mongo-document-row-0").expect("the compound id's row");
    assert!(row.size.width >= list.size.width, "{row:?} vs {list:?}");
    click_debug(visual, "mongo-document-row-0");
    assert_eq!(selected_document(&app, visual, tab_id), Some(0));
    assert_eq!(snapshot_name(&app, visual, tab_id).as_deref(), Some("long-id"));
    key(visual, "down");
    assert_eq!(selected_document(&app, visual, tab_id), Some(1));
}

/// Live: the Document view on the real MongoDB driver, 200 documents in a scratch database
/// (dropped). Keys pressed in bursts, with the driver's reads landing whenever they like, leave
/// the right panel on the selected document, in the Tree and the JSON view; an open editor still
/// blocks every move. Needs `TABLEX_TEST_MONGO_URI` and `TABLEX_TEST_MONGO_DYLIB` (see mongo_value_panel.rs).
#[gpui::test]
fn live_mongo_document_keys_in_bursts_end_on_the_selected_document(cx: &mut TestAppContext) {
    let Some((app, visual, tab_id, _cleanup)) = live_mongo_find_tab(cx) else {
        eprintln!("live mongo test skipped: TABLEX_TEST_MONGO_URI / TABLEX_TEST_MONGO_DYLIB not set");
        return;
    };
    assert_eq!(document_count(&app, visual, tab_id), 200, "the live find returned the seeded documents");
    app.update(visual, |this, cx| {
        this.workspace.runtime_mut(tab_id).unwrap().mongo.view = crate::mongo_result::MongoResultView::Document;
        this.select_mongo_document(tab_id, 0, cx);
    });
    for _ in 0..3 {
        settle(visual);
    }
    // The transId of the document the grid holds at `row`.
    let expected = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize| {
        app.read_with(visual, |this, _| {
            let grid = this.grid(tab_id);
            let column = (0..grid.column_count()).find(|c| grid.column_name(*c) == Some("transId")).expect("transId");
            grid.cell_text(CellPosition { row, column }).expect("a cell").to_string()
        })
    };
    // Waits for the read of the selected document and checks it is that document's, on screen too.
    let settled = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tree: bool, what: &str| {
        let row = loop_until(app, visual, tab_id, what);
        let want = expected(app, visual, row);
        // The reads of the documents passed on the way may still be landing: give them time.
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(25));
            settle(visual);
        }
        assert_eq!(selected_document(app, visual, tab_id), Some(row), "{what}: the selection did not move");
        let shown = app.read_with(visual, |this, _| {
            this.workspace.runtime(tab_id).unwrap().mongo.inspector.snapshot.as_ref().map(|s| (s.key.row_index as usize, s.document["transId"].clone()))
        });
        assert_eq!(shown, Some((row, serde_json::json!(want))), "{what}: the snapshot is the selected document's");
        if !tree {
            let text = app.read_with(visual, |this, cx| this.view(tab_id).json_views.mongo_doc.as_ref().map(|v| v.state.read(cx).value().to_string()));
            assert!(text.is_some_and(|text| text.contains(&want)), "{what}: the JSON viewer shows {want}");
        }
        row
    };
    fn loop_until(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64, what: &str) -> usize {
        for _ in 0..400 {
            settle(visual);
            let state = app.read_with(visual, |this, _| {
                let inspector = &this.workspace.runtime(tab_id).unwrap().mongo.inspector;
                (inspector.selected.map(|key| key.row_index as usize), inspector.snapshot.as_ref().map(|s| s.key.row_index as usize))
            });
            if let (Some(selected), Some(shown)) = state {
                if selected == shown {
                    return selected;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("timed out waiting for the selected document: {what}");
    }
    let burst = |visual: &mut gpui::VisualTestContext, keys: &str| visual.simulate_keystrokes(keys);

    for tree in [false, true] {
        if tree {
            app.update(visual, |this, cx| this.toggle_mongo_document_view(tab_id, cx));
            settle(visual);
        }
        app.update(visual, |this, _| {
            this.view(tab_id).mongo_document_scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
        });
        settle(visual);
        click_debug(visual, "mongo-document-row-3");
        settled(&app, visual, tree, "after the click");
        burst(visual, &"down ".repeat(60));
        assert_eq!(settled(&app, visual, tree, "60 x Down"), 63);
        burst(visual, "up up up pagedown down down pagedown up end up home down");
        let row = settled(&app, visual, tree, "a mixed burst");
        assert_eq!(row, 1, "Home then Down");
        burst(visual, &"down up ".repeat(40));
        assert_eq!(settled(&app, visual, tree, "40 x Down Up"), 1);
        burst(visual, "end");
        assert_eq!(settled(&app, visual, tree, "End"), 199);
        burst(visual, &"up ".repeat(100));
        assert_eq!(settled(&app, visual, tree, "100 x Up from the end"), 99);
    }

    // An editor that is open blocks the moves; nothing lands on it either.
    app.update(visual, |this, _| {
        this.view(tab_id).mongo_document_scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
    });
    settle(visual);
    click_debug(visual, "mongo-document-row-3");
    let row = settled(&app, visual, true, "before the edit");
    open_document_editor(visual);
    assert!(document_edit_open(&app, visual, tab_id), "the editor opened on the live document");
    burst(visual, "down down pagedown end");
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(25));
        settle(visual);
    }
    assert_eq!(selected_document(&app, visual, tab_id), Some(row), "keys typed in the editor do not move the list");
    assert!(app.update(visual, |this, cx| this.move_mongo_document(tab_id, "down", gpui::Modifiers::default(), cx)));
    assert_eq!(selected_document(&app, visual, tab_id), Some(row), "the list refuses while the editor is open");
    assert!(document_edit_open(&app, visual, tab_id));
}
