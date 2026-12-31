// The cell menu with several rows selected, and what it offers per connection kind: real right-clicks and item
// clicks on SQLite and on the MongoDB fixture.

// `name` and `note` can be edited, `price` is NOT NULL, `total` is generated.
const MR_ITEMS: &str = "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, note TEXT, price INTEGER NOT NULL DEFAULT 1, \
     total INTEGER GENERATED ALWAYS AS (price * 2) VIRTUAL); \
     INSERT INTO items(name, note, price) VALUES ('a', 'n1', 1), ('b', 'n2', 2), ('c', 'n3', 3), ('d', 'n4', 4), ('e', 'n5', 5);";

// A key the user types: a copy of a row needs one.
const MR_KEYED: &str = "CREATE TABLE codes(code TEXT PRIMARY KEY, label TEXT); \
     INSERT INTO codes VALUES ('a', 'x'), ('b', 'y'), ('c', 'z');";

const MR_ID: usize = 0;
const MR_NAME: usize = 1;
const MR_NOTE: usize = 2;
const MR_PRICE: usize = 3;
const MR_TOTAL: usize = 4;

fn mr_rig<'a>(cx: &'a mut TestAppContext, db: &SqliteDb, table: &str) -> SqlRig<'a> {
    let mut rig = SqlRig::sqlite(cx, db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(900.0)));
    rig.open_restored_table(("main", "main"), table, "", "");
    rig.wait_structure();
    rig
}

fn mr_right_click(visual: &mut gpui::VisualTestContext, row: usize, column: usize) {
    visual.update(|window, _| {
        window.activate_window();
        window.refresh();
    });
    settle(visual);
    let selector: &'static str = Box::leak(format!("grid-body-cell-{row}-{column}").into_boxed_str());
    let cell = visual.debug_bounds(selector).expect("the cell is painted");
    visual.simulate_event(gpui::MouseDownEvent {
        button: MouseButton::Right,
        position: cell.center(),
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    settle(visual);
}

fn mr_click(visual: &mut gpui::VisualTestContext, selector: &'static str) {
    let item = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is in the menu"));
    visual.simulate_click(item.center(), Default::default());
    settle(visual);
}

fn mr_shows(visual: &mut gpui::VisualTestContext, selector: &'static str) -> bool {
    visual.debug_bounds(selector).is_some()
}

/// Selects the cells from `first` to `last`.
fn mr_select(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, first: (usize, usize), last: (usize, usize)) {
    app.update(visual, |this, cx| {
        let mut selection = this.av().grid_ui.selection.borrow_mut();
        selection.select(CellPosition { row: first.0, column: first.1 });
        selection.extend_to(CellPosition { row: last.0, column: last.1 });
        drop(selection);
        cx.notify();
    });
    settle(visual);
}

/// Selects the rows `first` to `last` whole, the way the gutter does.
fn mr_select_rows(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, first: usize, last: usize) {
    let end = app.read_with(visual, |this, _| this.display_column_count(this.active_id()) - 1);
    mr_select(app, visual, (first, 0), (last, end));
}

/// The selected block, first and last cell.
fn mr_selection(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<((usize, usize), (usize, usize))> {
    app.read_with(visual, |this, _| {
        this.av().grid_ui.selection.borrow().range.map(|range| {
            let range = range.normalized();
            ((range.start.row, range.start.column), (range.end.row, range.end.column))
        })
    })
}

/// The staged cell edits as `(row, column)`, in order.
fn mr_edits(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<(usize, usize)> {
    app.read_with(visual, |this, _| {
        let mut edits: Vec<_> = this.workspace.runtime(this.active_id()).unwrap().pending_edits.iter().map(|edit| (edit.row, edit.column)).collect();
        edits.sort_unstable();
        edits
    })
}

/// The `name` value of every staged insert, in the order the grid shows them, and the rows they are shown at.
fn mr_copies(rig: &mut SqlRig<'_>) -> (Vec<usize>, Vec<String>) {
    let tab = rig.tab;
    rig.app.read_with(rig.visual, |this, _| {
        let runtime = this.workspace.runtime(tab).unwrap();
        let rows = runtime.grid.staged_rows().to_vec();
        let names = rows
            .iter()
            .map(|row| {
                let (_, request) = runtime.staged_insert_at(*row).expect("a staged insert");
                request.values.iter().find_map(|(name, value)| (name == "name").then(|| format!("{value:?}"))).unwrap_or_default()
            })
            .collect();
        (rows, names)
    })
}

fn mr_text(value: &str) -> String {
    format!("{:?}", crate::staged_sql::MutationValue::Text(value.into()))
}

#[gpui::test]
fn whole_rows_set_null_acts_on_the_clicked_column_only(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 1, 3);
    mr_right_click(rig.visual, 2, MR_NOTE);
    mr_click(rig.visual, "grid-menu-set-null");
    assert!(!mr_shows(rig.visual, "dialog-layer"), "no refusal");
    assert_eq!(mr_edits(&app, rig.visual), [(1, MR_NOTE), (2, MR_NOTE), (3, MR_NOTE)]);
    assert_eq!(mr_selection(&app, rig.visual), Some(((1, MR_ID), (3, MR_TOTAL))), "the rows stay selected");
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(db.sql("SELECT id, name, note, price FROM items ORDER BY id"), "1|a|n1|1\n2|b||2\n3|c||3\n4|d||4\n5|e|n5|5");
}

#[gpui::test]
fn whole_rows_bulk_edit_acts_on_the_clicked_column_only(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "grid-menu-bulk-edit");
    rig.visual.simulate_input("same");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert!(!mr_shows(rig.visual, "dialog-layer"), "the dialog took the value");
    assert_eq!(mr_edits(&app, rig.visual), [(0, MR_NAME), (1, MR_NAME), (2, MR_NAME)]);
}

#[gpui::test]
fn whole_rows_generate_acts_on_the_clicked_column_only(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 4);
    mr_right_click(rig.visual, 3, MR_NOTE);
    // What the Generate Value submenu's entry runs.
    let counted = app.update(rig.visual, |this, cx| {
        this.generate_context_selection(this.active_id(), crate::app::results::context_menu::GenerateKind::EmptyString, cx)
    });
    assert_eq!(counted, Ok((5, 0)));
    assert_eq!(mr_edits(&app, rig.visual), [(0, MR_NOTE), (1, MR_NOTE), (2, MR_NOTE), (3, MR_NOTE), (4, MR_NOTE)]);
}

#[gpui::test]
fn a_column_that_cannot_change_is_disabled(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    // The key and the generated column take neither NULL nor a value.
    for column in [MR_ID, MR_TOTAL] {
        for item in ["grid-menu-set-null", "grid-menu-bulk-edit"] {
            mr_select_rows(&app, rig.visual, 0, 2);
            mr_right_click(rig.visual, 1, column);
            mr_click(rig.visual, item);
            assert!(!mr_shows(rig.visual, "dialog-layer"), "{item} on column {column} is disabled");
            assert!(mr_edits(&app, rig.visual).is_empty());
            rig.visual.simulate_keystrokes("escape");
            settle(rig.visual);
        }
    }
    // NOT NULL: a value, but no NULL.
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 1, MR_PRICE);
    mr_click(rig.visual, "grid-menu-set-null");
    assert!(!mr_shows(rig.visual, "dialog-layer"), "Set NULL is disabled on a NOT NULL column");
    assert!(mr_edits(&app, rig.visual).is_empty());
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    mr_right_click(rig.visual, 1, MR_PRICE);
    mr_click(rig.visual, "grid-menu-bulk-edit");
    assert!(mr_shows(rig.visual, "dialog-layer"), "Bulk Edit is not");
}

#[gpui::test]
fn a_block_of_cells_keeps_its_behaviour(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select(&app, rig.visual, (1, MR_NAME), (2, MR_NOTE));
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "grid-menu-set-null");
    assert_eq!(mr_edits(&app, rig.visual), [(1, MR_NAME), (1, MR_NOTE), (2, MR_NAME), (2, MR_NOTE)]);
}

#[gpui::test]
fn several_rows_clone_together_under_the_last_one(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "grid-menu-clone");
    assert_eq!(mr_copies(&mut rig), (vec![3, 4, 5], vec![mr_text("a"), mr_text("b"), mr_text("c")]));
    assert_eq!(mr_selection(&app, rig.visual), Some(((3, MR_ID), (5, MR_TOTAL))), "the copies are selected");
    assert_eq!(db.sql("SELECT count(*) FROM items"), "5", "nothing is written before Apply");
    rig.apply();
    rig.wait_apply_finished();
    assert_eq!(db.sql("SELECT name, note, price, total FROM items WHERE id > 5 ORDER BY id"), "a|n1|1|2\nb|n2|2|4\nc|n3|3|6");
    assert_eq!(db.sql("SELECT count(*) FROM items"), "8");
}

#[gpui::test]
fn a_block_of_cells_clones_its_rows_and_discard_takes_them_back(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select(&app, rig.visual, (3, MR_NAME), (4, MR_NOTE));
    mr_right_click(rig.visual, 3, MR_NOTE);
    mr_click(rig.visual, "grid-menu-clone");
    assert_eq!(mr_copies(&mut rig), (vec![5, 6], vec![mr_text("d"), mr_text("e")]));
    rig.click("discard-edit");
    settle(rig.visual);
    assert_eq!(mr_copies(&mut rig), (vec![], vec![]));
    assert_eq!(rig.rows(), 5);
}

#[gpui::test]
fn right_click_outside_the_selection_targets_that_row(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 4, MR_NAME);
    assert_eq!(mr_selection(&app, rig.visual), Some(((4, MR_NAME), (4, MR_NAME))));
    mr_click(rig.visual, "grid-menu-clone");
    assert_eq!(mr_copies(&mut rig), (vec![5], vec![mr_text("e")]));
}

#[gpui::test]
fn details_open_for_the_clicked_cell_and_keep_the_selection(cx: &mut TestAppContext) {
    use crate::cell_detail::CellDetailTab;
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    let tab = rig.tab;
    let panel = |visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            let state = &this.workspace.runtime(tab).unwrap().cell_detail;
            (state.tab, state.target.map(|cell| (cell.row, cell.column)))
        })
    };
    for (item, kind, column) in [
        ("grid-menu-cell-details", CellDetailTab::Details, MR_NAME),
        ("grid-menu-column-details", CellDetailTab::Column, MR_NOTE),
        // The tab already open follows the clicked cell too.
        ("grid-menu-cell-details", CellDetailTab::Details, MR_PRICE),
    ] {
        mr_select_rows(&app, rig.visual, 1, 3);
        mr_right_click(rig.visual, 2, column);
        assert!(!mr_shows(rig.visual, "grid-menu-row-details"), "no row details of several rows");
        mr_click(rig.visual, item);
        assert_eq!(panel(rig.visual), (kind, Some((2, column))), "{item}");
        assert_eq!(mr_selection(&app, rig.visual), Some(((1, MR_ID), (3, MR_TOTAL))), "{item}");
    }
    // One whole row has row details, and keeps being selected.
    mr_select_rows(&app, rig.visual, 1, 1);
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "grid-menu-row-details");
    assert_eq!(panel(rig.visual), (CellDetailTab::Row, Some((1, MR_NAME))));
    assert_eq!(mr_selection(&app, rig.visual), Some(((1, MR_ID), (1, MR_TOTAL))));
}

#[gpui::test]
fn several_rows_with_keys_typed_by_hand_cannot_clone_together(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_KEYED);
    let rig = mr_rig(cx, &db, "codes");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 1);
    mr_right_click(rig.visual, 0, 1);
    assert!(mr_shows(rig.visual, "clone-blocked-reason"), "the menu says why");
    mr_click(rig.visual, "grid-menu-clone");
    assert!(!mr_shows(rig.visual, "dialog-layer"));
    assert!(rig.staged_inserts().is_empty());
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    // One row keeps the draft dialog.
    mr_select_rows(&app, rig.visual, 2, 2);
    mr_right_click(rig.visual, 2, 1);
    mr_click(rig.visual, "grid-menu-clone");
    assert!(mr_shows(rig.visual, "document-editor"));
}

#[gpui::test]
fn several_rows_holding_a_new_row_cannot_clone(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "grid-menu-clone");
    mr_select_rows(&app, rig.visual, 1, 3);
    mr_right_click(rig.visual, 1, MR_NAME);
    assert!(mr_shows(rig.visual, "clone-blocked-reason"));
    mr_click(rig.visual, "grid-menu-clone");
    assert_eq!(rig.staged_inserts().len(), 1, "only the first copy");
}

#[gpui::test]
fn several_rows_clone_all_or_none(cx: &mut TestAppContext) {
    // Row 2 holds text that is not UTF-8: it cannot be written back.
    let db = SqliteDb::new(&format!("{MR_ITEMS} UPDATE items SET note = CAST(x'ff' AS TEXT) WHERE id = 2;"));
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 0, MR_NAME);
    mr_click(rig.visual, "grid-menu-clone");
    assert!(mr_shows(rig.visual, "dialog-layer"), "the refusal is said");
    assert!(rig.staged_inserts().is_empty(), "no row was copied");
}

/// The rig's connection, taken for a `kind` one: what the app offers is decided by the kind.
fn mr_as_kind(rig: &mut SqlRig<'_>, kind: ConnectionKind) {
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().kind = kind;
        cx.notify();
    });
    settle(rig.visual);
}

#[gpui::test]
fn cassandra_rows_are_deleted_cloned_and_copied_as_sql(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_KEYED);
    let mut rig = mr_rig(cx, &db, "codes");
    let app = rig.app.clone();
    mr_as_kind(&mut rig, ConnectionKind::Cassandra);
    // A filtered CQL table runs with `ALLOW FILTERING`, which is no plain SELECT: the tab's own statement is, so a row
    // of a filtered page still clones.
    let tab = rig.tab;
    app.update(rig.visual, |this, _| {
        this.workspace.tab_mut(tab).unwrap().applied_where = "label = 'x'".into();
        let statement = this.sql_table_statement(this.workspace.tab(tab).unwrap()).unwrap();
        assert!(statement.ends_with("ALLOW FILTERING"), "{statement}");
        assert_eq!(this.sql_clone_blocker(tab), None);
        assert!(this.prepare_sql_clone(tab, 0).is_ok(), "{:?}", this.prepare_sql_clone(tab, 0).err());
    });
    // One row: the draft dialog asks for the key.
    mr_right_click(rig.visual, 0, 1);
    mr_click(rig.visual, "grid-menu-clone");
    assert!(mr_shows(rig.visual, "document-editor"));
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    // Several rows: the reason, and the delete works.
    mr_select_rows(&app, rig.visual, 0, 1);
    mr_right_click(rig.visual, 0, 1);
    assert!(mr_shows(rig.visual, "clone-blocked-reason"));
    mr_click(rig.visual, "grid-menu-delete-row");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert_eq!(rig.staged(), (0, 2));
}

#[gpui::test]
fn a_kafka_result_offers_no_row_changes(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    mr_as_kind(&mut rig, ConnectionKind::Kafka);
    mr_right_click(rig.visual, 1, MR_NAME);
    assert!(mr_shows(rig.visual, "grid-menu-cell-details"), "the menu is open");
    for item in ["grid-menu-set-null", "grid-menu-bulk-edit", "grid-menu-clone", "grid-menu-delete-row"] {
        assert!(!mr_shows(rig.visual, item), "{item}");
    }
}

#[gpui::test]
fn a_query_result_offers_no_edits(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = SqlRig::sqlite(cx, &db);
    rig.visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(900.0)));
    rig.run("SELECT * FROM items");
    rig.wait_status("the SELECT", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
    rig.wait_rendered("grid-body-cell-0-1");
    mr_right_click(rig.visual, 0, MR_NAME);
    assert!(mr_shows(rig.visual, "grid-menu-cell-details"), "the menu is open");
    for item in ["grid-menu-set-null", "grid-menu-bulk-edit"] {
        assert!(!mr_shows(rig.visual, item), "{item}");
    }
}

#[gpui::test]
fn edits_are_disabled_on_a_read_only_connection_and_on_deleted_rows(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    publish_types(&app, rig.visual, false);
    rig.delete_row(1);
    let refused = |rig: &mut SqlRig<'_>, what: &str| {
        for item in ["grid-menu-set-null", "grid-menu-bulk-edit"] {
            mr_select_rows(&app, rig.visual, 0, 2);
            mr_right_click(rig.visual, 0, MR_NOTE);
            mr_click(rig.visual, item);
            assert!(!mr_shows(rig.visual, "dialog-layer"), "{what}: {item} is disabled");
            assert!(mr_edits(&app, rig.visual).is_empty(), "{what}: {item}");
            rig.visual.simulate_keystrokes("escape");
            settle(rig.visual);
        }
    };
    refused(&mut rig, "a row staged for deletion");
    rig.click("discard-edit");
    settle(rig.visual);
    rig.give_profile(typed("replica"));
    refused(&mut rig, "read-only");
}

/// `(target, clone rows, delete rows, several)` of the menu as it is open.
fn mr_menu(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> (Option<String>, usize, usize, bool) {
    app.read_with(visual, |this, _| {
        let menu = this.cell_menu(this.active_id()).expect("a menu");
        (menu.edit.and_then(|edit| edit.target), menu.clone.map_or(0, |clone| clone.rows), menu.delete.map_or(0, |(rows, _)| rows), menu.several)
    })
}

#[gpui::test]
fn whole_rows_are_named_in_the_menu_labels(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    for (first, last, column, expected) in [
        ((1, MR_ID), (3, MR_TOTAL), MR_NOTE, (Some("note, 3 rows"), 3, 3, true)),
        ((2, MR_ID), (2, MR_TOTAL), MR_NOTE, (Some("note, 1 row"), 1, 1, false)),
        // A block of cells is no whole rows: today's labels.
        ((1, MR_NAME), (3, MR_NOTE), MR_NAME, (None, 3, 3, true)),
        ((1, MR_NAME), (1, MR_NAME), MR_NAME, (None, 1, 1, false)),
    ] {
        mr_select(&app, rig.visual, first, last);
        mr_right_click(rig.visual, first.0, column);
        let (target, clone, delete, several) = mr_menu(&app, rig.visual);
        assert_eq!((target.as_deref(), clone, delete, several), expected, "{first:?}..{last:?}");
        rig.visual.simulate_keystrokes("escape");
        settle(rig.visual);
    }
    assert_eq!(crate::app::results::row_gate::named_on(t!("grid.set_null"), Some("createdAt, 13 rows")), "Set NULL: createdAt, 13 rows");
    assert_eq!(crate::app::results::row_gate::named_on(t!("grid.set_null"), None), "Set NULL");
    assert_eq!(t!("grid.clone_rows", count = 13), "Clone 13 Rows");
}

/// Where each of `items` is painted, top to bottom.
fn mr_tops(visual: &mut gpui::VisualTestContext, items: &[&'static str]) -> Vec<gpui::Pixels> {
    items.iter().map(|item| visual.debug_bounds(item).unwrap_or_else(|| panic!("{item} is in the menu")).top()).collect()
}

#[gpui::test]
fn several_rows_reorder_the_menu_and_sort_is_a_submenu(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 1, 3);
    mr_right_click(rig.visual, 2, MR_NAME);
    let tops = mr_tops(rig.visual, &[
        "grid-menu-screenshot", "grid-menu-set-null", "grid-menu-bulk-edit", "grid-menu-clone", "grid-menu-delete-row",
        "grid-menu-cell-details", "grid-menu-column-details",
    ]);
    assert!(tops.windows(2).all(|pair| pair[0] < pair[1]), "{tops:?}");
    // Copy, Export, Screenshot, Set NULL, Bulk Edit, Generate Value, Clone, Delete, Cell and Column Details, Sort.
    for _ in 0..11 {
        rig.visual.simulate_keystrokes("down");
    }
    // Into Sort: database ascending, then descending.
    rig.visual.simulate_keystrokes("right down enter");
    settle(rig.visual);
    rig.wait_status("the sorted SELECT", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
    let tab = rig.tab;
    let order = app.read_with(rig.visual, |this, _| this.workspace.tab(tab).unwrap().applied_order_by.clone());
    assert!(order.contains("name") && order.contains("DESC"), "{order}");

    // One cell keeps the order it had: details, then the edits, then Screenshot, then Clone and Delete.
    mr_right_click(rig.visual, 0, MR_NAME);
    let tops = mr_tops(rig.visual, &[
        "grid-menu-cell-details", "grid-menu-column-details", "grid-menu-row-details", "grid-menu-set-null", "grid-menu-bulk-edit",
        "grid-menu-screenshot", "grid-menu-clone", "grid-menu-delete-row",
    ]);
    assert!(tops.windows(2).all(|pair| pair[0] < pair[1]), "{tops:?}");
}

#[gpui::test]
fn whole_rows_dialogs_stage_the_target_they_named_or_nothing(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 1, MR_PRICE);
    // Increment names the column too.
    app.update_in(rig.visual, |this, window, cx| this.open_context_increment_dialog(this.active_id(), window, cx));
    settle(rig.visual);
    // From 10: from 1 the values would be the stored ones.
    rig.visual.simulate_keystrokes("secondary-a backspace");
    rig.visual.simulate_input("10");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert_eq!(mr_edits(&app, rig.visual), [(0, MR_PRICE), (1, MR_PRICE), (2, MR_PRICE)]);
    rig.click("discard-edit");
    settle(rig.visual);
    // The clicked cell is forgotten under an open dialog (a result derived again): nothing wider is staged.
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "grid-menu-bulk-edit");
    app.update(rig.visual, |this, _| this.av_mut().grid_ui.context_cell = None);
    rig.visual.simulate_input("x");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert!(mr_edits(&app, rig.visual).is_empty());
    assert!(mr_shows(rig.visual, "dialog-layer"), "the dialog says why and stays");
}

fn mr_mongo(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual) = context_test_app(cx, "mongo-grid", "sample");
    visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(900.0)));
    settle(visual);
    (app, visual)
}

fn mr_column(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, name: &str) -> usize {
    app.read_with(visual, |this, _| {
        (0..this.display_column_count(this.active_id()))
            .find(|column| {
                let source = this.source_column_for_display(this.active_id(), *column).unwrap();
                this.active_grid().column_name(source) == Some(name)
            })
            .unwrap_or_else(|| {
                let shown: Vec<_> = (0..this.display_column_count(this.active_id())).filter_map(|column| this.active_grid().column_name(this.source_column_for_display(this.active_id(), column)?).map(str::to_owned)).collect();
                panic!("a column {name}: {shown:?}")
            })
    })
}

/// `(kind, payload)` of every staged MongoDB change.
fn mr_mutations(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<(String, serde_json::Value)> {
    app.read_with(visual, |this, _| {
        let runtime = this.workspace.runtime(this.active_id()).unwrap();
        runtime.mongo.mutations.active().iter().map(|change| (change.request().kind.clone(), change.request().payload.clone())).collect()
    })
}

#[gpui::test]
fn whole_rows_of_documents_change_the_clicked_field_only(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    let (id, name) = (mr_column(&app, visual, "_id"), mr_column(&app, visual, "name"));
    for item in ["grid-menu-set-null", "grid-menu-bulk-edit"] {
        mr_select_rows(&app, visual, 0, 2);
        mr_right_click(visual, 1, id);
        mr_click(visual, item);
        assert!(!mr_shows(visual, "dialog-layer"), "{item} on _id is disabled");
        assert!(mr_mutations(&app, visual).is_empty());
        visual.simulate_keystrokes("escape");
        settle(visual);
    }
    mr_select_rows(&app, visual, 0, 2);
    mr_right_click(visual, 1, name);
    assert_eq!(mr_menu(&app, visual), (Some("name, 3 rows".into()), 3, 3, true));
    mr_click(visual, "grid-menu-set-null");
    let null = serde_json::json!({"$set": {"name": null}});
    assert_eq!(mr_mutations(&app, visual), vec![("update".to_owned(), null); 3]);
}

#[gpui::test]
fn several_rows_of_documents_clone_without_their_ids_and_keep_their_types(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    let name = mr_column(&app, visual, "name");
    // The stored documents without their ids, as canonical Extended JSON (every type spelled out).
    let stored = app.read_with(visual, |this, _| {
        (0..3)
            .map(|row| {
                let fields = this.mongo_row_fields(this.active_id(), row).unwrap();
                serde_json::Value::Object(
                    fields.fields.iter().filter(|field| field.name != "_id").map(|field| (field.name.clone(), field.value.clone())).collect(),
                )
            })
            .collect::<Vec<_>>()
    });
    let text = stored[0].to_string();
    assert!(text.contains("$numberLong") && text.contains("$numberInt"), "the fixture has typed numbers: {text}");
    mr_select_rows(&app, visual, 0, 2);
    mr_right_click(visual, 1, name);
    mr_click(visual, "grid-menu-clone");
    let mut staged = mr_mutations(&app, visual);
    // Each copy has an id of its own, made here so that an undo of the Commit finds it.
    let mut ids: Vec<String> = staged.iter_mut().map(|(_, document)| document.as_object_mut().unwrap().shift_remove("_id").expect("an id").to_string()).collect();
    ids.sort();
    ids.dedup();
    assert!(ids.len() == 3 && ids.iter().all(|id| id.contains("$oid")), "{ids:?}");
    assert_eq!(staged, stored.into_iter().map(|document| ("insert".to_owned(), document)).collect::<Vec<_>>());
    // One step: Undo takes all the copies back.
    app.update(visual, |this, cx| this.undo_mongo_mutation(this.active_id(), cx));
    assert!(mr_mutations(&app, visual).is_empty());
}

#[gpui::test]
fn several_rows_of_one_document_keep_the_duplicate_editor(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    let name = mr_column(&app, visual, "name");
    mr_select_rows(&app, visual, 1, 1);
    mr_right_click(visual, 1, name);
    mr_click(visual, "grid-menu-clone");
    assert!(mr_shows(visual, "document-editor"));
    assert!(mr_mutations(&app, visual).is_empty());
}

/// Column metadata as the Cassandra, ScyllaDB and Trino drivers report it: nothing about generated or auto-incremented.
fn mr_unsaid(rig: &mut SqlRig<'_>) {
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, _| {
        for column in &mut this.workspace.runtime_mut(tab).unwrap().structure_columns {
            column.is_generated = None;
            column.auto_increment = None;
        }
    });
}

/// Why the open menu's Clone cannot run, and whether it offers a driver update.
fn mr_clone_blocked(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<(String, bool)> {
    app.read_with(visual, |this, _| {
        let menu = this.cell_menu(this.active_id()).expect("a menu");
        menu.clone.expect("a Clone item").blocked.map(|(reason, update)| (reason.into_owned(), update))
    })
}

#[gpui::test]
fn a_kind_without_server_filled_columns_clones_though_its_driver_says_nothing(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_KEYED);
    let mut rig = mr_rig(cx, &db, "codes");
    let app = rig.app.clone();
    for kind in [ConnectionKind::Cassandra, ConnectionKind::Clickhouse, ConnectionKind::Duckdb, ConnectionKind::Elasticsearch] {
        mr_as_kind(&mut rig, kind);
        mr_unsaid(&mut rig);
        let tab = rig.tab;
        app.read_with(rig.visual, |this, _| {
            assert_eq!(this.sql_clone_blocker(tab), None, "{kind:?}");
            assert!(this.prepare_sql_clone(tab, 0).is_ok(), "{kind:?}: {:?}", this.prepare_sql_clone(tab, 0).err());
        });
    }
    mr_as_kind(&mut rig, ConnectionKind::Cassandra);
    mr_select_rows(&app, rig.visual, 0, 1);
    mr_right_click(rig.visual, 0, 1);
    let (reason, update) = mr_clone_blocked(&app, rig.visual).expect("several rows need keys typed");
    assert!(reason.contains("needs its own code") && !update, "{reason}");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    mr_select_rows(&app, rig.visual, 2, 2);
    mr_right_click(rig.visual, 2, 1);
    mr_click(rig.visual, "grid-menu-clone");
    assert!(mr_shows(rig.visual, "document-editor"), "one row asks for its key");
    // The draft is confirmed with a key typed: a column the driver says nothing about is a column like any other.
    assert!(ddb_type_first(&mut rig, "\"code\": \"d\""), "the draft stages the copy");
    assert_eq!(rig.staged_inserts().len(), 1);
}

#[gpui::test]
fn a_kind_that_cannot_tell_says_so_and_offers_no_update(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    mr_as_kind(&mut rig, ConnectionKind::Trino);
    mr_unsaid(&mut rig);
    mr_right_click(rig.visual, 0, MR_NAME);
    let (reason, update) = mr_clone_blocked(&app, rig.visual).expect("Trino cannot say what it fills");
    assert!(!update && !reason.contains("driver") && !reason.contains("out of date"), "{reason}");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    // A kind whose newer driver does answer still offers it.
    mr_as_kind(&mut rig, ConnectionKind::Sqlite);
    mr_right_click(rig.visual, 0, MR_NAME);
    let (reason, update) = mr_clone_blocked(&app, rig.visual).expect("an older driver");
    assert!(update && reason.contains("out of date"), "{reason}");
}

/// Reloads the table the way a refresh that keeps the view does: the selection stays, the menu's cell is forgotten.
fn mr_reload(rig: &mut SqlRig<'_>) {
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        this.keep_grid_view_for_reload(tab);
        this.run_active_tab_query(cx);
    });
    rig.wait_status("the reload", |status| matches!(status, crate::query::QueryStatus::Ready { .. }));
}

fn mr_nothing_staged(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, what: &str) {
    assert!(!mr_shows(visual, "dialog-layer"), "{what}: no dialog");
    app.read_with(visual, |this, _| {
        let runtime = this.workspace.runtime(this.active_id()).unwrap();
        assert!(runtime.pending_edits.is_empty(), "{what}: {:?}", runtime.pending_edits.iter().map(|edit| (edit.row, edit.column)).collect::<Vec<_>>());
        assert!(runtime.pending_sql_rows.is_empty(), "{what}: rows staged");
        assert!(this.view(this.active_id()).detail_ui.error.is_some(), "{what}: the refusal is said");
    });
}

#[gpui::test]
fn a_change_under_the_open_menu_refuses_its_row_actions(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    for item in ["grid-menu-set-null", "grid-menu-bulk-edit", "grid-menu-clone", "grid-menu-delete-row"] {
        mr_select_rows(&app, rig.visual, 0, 2);
        mr_right_click(rig.visual, 1, MR_NOTE);
        mr_reload(&mut rig);
        assert_eq!(mr_selection(&app, rig.visual), Some(((0, MR_ID), (2, MR_TOTAL))), "the reload keeps the selection");
        mr_click(rig.visual, item);
        mr_nothing_staged(&app, rig.visual, item);
        rig.visual.simulate_keystrokes("escape");
        settle(rig.visual);
        // The rows the label counted are not the ones selected any more.
        mr_select_rows(&app, rig.visual, 0, 2);
        mr_right_click(rig.visual, 1, MR_NOTE);
        mr_select_rows(&app, rig.visual, 1, 4);
        mr_click(rig.visual, item);
        mr_nothing_staged(&app, rig.visual, item);
        rig.visual.simulate_keystrokes("escape");
        settle(rig.visual);
    }
}

/// Walks the open menu `downs` entries and into the submenu there.
fn mr_into_submenu(visual: &mut gpui::VisualTestContext, downs: usize) {
    for _ in 0..downs {
        visual.simulate_keystrokes("down");
    }
    visual.simulate_keystrokes("right");
    settle(visual);
}

#[gpui::test]
fn a_change_under_the_open_menu_generates_nothing(cx: &mut TestAppContext) {
    // Every column but the key takes text: a widened target would be written, not refused by a column.
    let db = SqliteDb::new("CREATE TABLE notes(id INTEGER PRIMARY KEY, name TEXT, note TEXT); INSERT INTO notes(name, note) VALUES ('a', 'x'), ('b', 'y'), ('c', 'z');");
    let mut rig = mr_rig(cx, &db, "notes");
    let app = rig.app.clone();
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 1, MR_NOTE);
    // Copy, Export, Screenshot, Set NULL, Bulk Edit, Generate Value.
    mr_into_submenu(rig.visual, 6);
    mr_reload(&mut rig);
    mr_click(rig.visual, "grid-generate-empty");
    mr_nothing_staged(&app, rig.visual, "Generate Value");
}

/// Every entry of Generate Value, clicked in the menu of one cell, of several rows and of the column's header.
#[gpui::test]
fn every_generated_value_comes_from_the_menu_of_a_cell_of_rows_and_of_a_header(cx: &mut TestAppContext) {
    let db = SqliteDb::new("CREATE TABLE notes(id INTEGER PRIMARY KEY, name TEXT, note TEXT); INSERT INTO notes(name, note) VALUES ('a', 'x'), ('b', 'y'), ('c', 'z');");
    let rig = mr_rig(cx, &db, "notes");
    let app = rig.app.clone();
    let uuid = "xxxxxxxx-xxxx-Vxxx-xxxx-xxxxxxxxxxxx";
    let entries: [(&'static str, String); 10] = [
        ("grid-generate-empty", String::new()),
        ("grid-generate-datetime", "0000-00-00T00:00:00Z".into()),
        ("grid-generate-datetime-ms", "0000-00-00T00:00:00.000Z".into()),
        ("grid-generate-date", "0000-00-00".into()),
        ("grid-generate-unix", "0".repeat(10)),
        ("grid-generate-unix-ms", "0".repeat(13)),
        ("grid-generate-uuid", uuid.replace('V', "4")),
        ("grid-generate-uuid-v7", uuid.replace('V', "7")),
        ("grid-generate-uuid-plain", uuid.replace('V', "4").replace('-', "")),
        ("grid-generate-uuid-v7-plain", uuid.replace('V', "7").replace('-', "")),
    ];
    let fits = |text: &str, shape: &str| {
        text.len() == shape.len()
            && text.chars().zip(shape.chars()).all(|(c, want)| match want {
                '0' => c.is_ascii_digit(),
                'x' => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
                want => c == want,
            })
    };
    for (place, rows) in [("cell", 1), ("rows", 3), ("header", 3)] {
        let open = |visual: &mut gpui::VisualTestContext| match place {
            "cell" => {
                mr_select(&app, visual, (1, MR_NOTE), (1, MR_NOTE));
                mr_right_click(visual, 1, MR_NOTE);
            }
            "rows" => {
                mr_select_rows(&app, visual, 0, 2);
                mr_right_click(visual, 1, MR_NOTE);
            }
            _ => open_header_menu(visual, MR_NOTE),
        };
        // How far down Generate Value is.
        let downs = (1..30)
            .find(|downs| {
                open(rig.visual);
                mr_into_submenu(rig.visual, *downs);
                let there = mr_shows(rig.visual, "grid-generate-empty");
                rig.visual.simulate_keystrokes("escape escape escape");
                settle(rig.visual);
                there
            })
            .unwrap_or_else(|| panic!("Generate Value is in the menu of the {place}"));
        for (entry, shape) in &entries {
            open(rig.visual);
            mr_into_submenu(rig.visual, downs);
            mr_click(rig.visual, entry);
            let staged: Vec<String> = app.read_with(rig.visual, |this, _| {
                let tab = this.active_id();
                this.workspace.runtime(tab).unwrap().pending_edits.iter().map(|edit| this.pending_cell_text(tab, CellPosition { row: edit.row, column: MR_NOTE }).unwrap().to_string()).collect()
            });
            assert_eq!(staged.len(), rows, "{place} {entry}");
            assert!(staged.iter().all(|text| fits(text, shape)), "{place} {entry}: {staged:?}");
            app.update(rig.visual, |this, _| this.workspace.runtime_mut(this.active_id()).unwrap().pending_edits.clear());
        }
    }
}

#[gpui::test]
fn generate_null_is_disabled_where_set_null_is(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    let tab = rig.tab;
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 1, MR_PRICE);
    // Set NULL is disabled and skipped: Copy, Export, Screenshot, Bulk Edit, Generate Value.
    mr_into_submenu(rig.visual, 5);
    mr_click(rig.visual, "grid-generate-null");
    assert!(mr_edits(&app, rig.visual).is_empty());
    assert_eq!(app.read_with(rig.visual, |this, _| this.view(tab).detail_ui.error.clone()), None, "a disabled entry does nothing");
    rig.visual.simulate_keystrokes("escape escape");
    settle(rig.visual);
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 1, MR_NOTE);
    mr_into_submenu(rig.visual, 6);
    mr_click(rig.visual, "grid-generate-null");
    assert_eq!(mr_edits(&app, rig.visual), [(0, MR_NOTE), (1, MR_NOTE), (2, MR_NOTE)]);
}

#[gpui::test]
fn a_running_commit_disables_row_changes_and_refuses_a_second_one(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    let name = mr_column(&app, visual, "name");
    mr_select_rows(&app, visual, 0, 0);
    mr_right_click(visual, 0, name);
    mr_click(visual, "grid-menu-set-null");
    let staged = mr_mutations(&app, visual);
    assert_eq!(staged.len(), 1);
    let tab = app.read_with(visual, |this, _| this.active_id());
    let status = |visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().mongo.commit_status.clone())
    };
    app.update(visual, |this, cx| {
        this.workspace.runtime_mut(tab).unwrap().mongo.commit_status = crate::mongo_result::MongoCommitStatus::Running;
        cx.notify();
    });
    for item in ["grid-menu-set-null", "grid-menu-bulk-edit", "grid-menu-clone", "grid-menu-delete-row"] {
        mr_select_rows(&app, visual, 0, 2);
        mr_right_click(visual, 1, name);
        mr_click(visual, item);
        assert!(!mr_shows(visual, "dialog-layer"), "{item} is disabled");
        assert_eq!(mr_mutations(&app, visual), staged, "{item}");
        visual.simulate_keystrokes("escape");
        settle(visual);
    }
    app.update(visual, |this, cx| {
        this.commit_mongo_mutations(tab, cx);
        this.undo_mongo_mutation(tab, cx);
        this.rollback_mongo_mutations(tab, cx);
    });
    assert_eq!(mr_mutations(&app, visual), staged, "what was sent stays as it was sent");
    assert_eq!(status(visual), crate::mongo_result::MongoCommitStatus::Running);
}

/// Shows the collection again as a find with `projection` would.
fn mr_project(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, projection: &str) {
    app.update(visual, |this, cx| {
        let tab = this.active_id();
        this.workspace.runtime_mut(tab).unwrap().mongo.project = projection.into();
        this.run_scenario_query_for_tab(tab);
        cx.notify();
    });
    settle(visual);
}

#[gpui::test]
fn partial_documents_are_not_cloned_together_and_the_editor_says_so(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    let name = mr_column(&app, visual, "name");
    mr_project(&app, visual, "{ \"name\": 1 }");
    mr_select_rows(&app, visual, 0, 2);
    mr_right_click(visual, 1, name);
    let (reason, _) = mr_clone_blocked(&app, visual).expect("the copies would lack fields");
    assert!(reason.contains("only some fields"), "{reason}");
    mr_click(visual, "grid-menu-clone");
    assert!(mr_mutations(&app, visual).is_empty());
    visual.simulate_keystrokes("escape");
    settle(visual);
    mr_select_rows(&app, visual, 1, 1);
    mr_right_click(visual, 1, name);
    mr_click(visual, "grid-menu-clone");
    assert!(mr_shows(visual, "document-editor") && mr_shows(visual, "document-editor-partial"));
    visual.simulate_keystrokes("escape");
    settle(visual);
    // `_id` is dropped from a copy anyway: leaving it out hides nothing of it.
    mr_project(&app, visual, "{ \"_id\": 0 }");
    mr_select_rows(&app, visual, 0, 1);
    let name = mr_column(&app, visual, "name");
    mr_right_click(visual, 0, name);
    assert_eq!(mr_clone_blocked(&app, visual), None);
}

#[gpui::test]
fn the_footer_duplicates_every_selected_document(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    mr_select_rows(&app, visual, 0, 2);
    mr_click(visual, "mongo-add-row");
    mr_click(visual, "mongo-duplicate");
    assert!(!mr_shows(visual, "document-editor"));
    assert_eq!(mr_mutations(&app, visual).iter().map(|(kind, _)| kind.as_str()).collect::<Vec<_>>(), ["insert"; 3]);
}

#[gpui::test]
fn the_menu_offers_only_the_sql_forms_cql_runs(cx: &mut TestAppContext) {
    use crate::app::results::copy::CopyFormat::{SqlInsertNoPk, SqlSelect, SqlWhere};
    let db = SqliteDb::new(MR_KEYED);
    let mut rig = mr_rig(cx, &db, "codes");
    let app = rig.app.clone();
    let tab = rig.tab;
    let hidden = |visual: &mut gpui::VisualTestContext| app.read_with(visual, |this, _| this.hidden_copy_formats(tab).to_vec());
    mr_select_rows(&app, rig.visual, 0, 1);
    assert_eq!(hidden(rig.visual), [], "every form on another database");
    mr_as_kind(&mut rig, ConnectionKind::Cassandra);
    mr_select_rows(&app, rig.visual, 0, 1);
    assert_eq!(hidden(rig.visual), [SqlInsertNoPk, SqlSelect, SqlWhere], "whole rows would need OR");
    // The key column of several rows is an `IN`.
    mr_select(&app, rig.visual, (0, 0), (1, 0));
    assert_eq!(hidden(rig.visual), [SqlInsertNoPk]);
    mr_select_rows(&app, rig.visual, 1, 1);
    assert_eq!(hidden(rig.visual), [SqlInsertNoPk]);
}

/// Stages a copy of row 0 under it, through the menu.
fn mr_stage_a_copy(rig: &mut SqlRig<'_>) {
    mr_right_click(rig.visual, 0, MR_NAME);
    mr_click(rig.visual, "grid-menu-clone");
}

/// The staged deletes, and the staged inserts left.
fn mr_staged_rows(rig: &mut SqlRig<'_>) -> (usize, usize) {
    let tab = rig.tab;
    rig.app.read_with(rig.visual, |this, _| {
        let runtime = this.workspace.runtime(tab).unwrap();
        (runtime.pending_deleted_rows.len(), runtime.staged_inserts().count())
    })
}

#[gpui::test]
fn a_menu_opened_over_an_apply_deletes_nothing_once_part_of_it_lands(cx: &mut TestAppContext) {
    use crate::app::results::editing::{PartialApply, SqlApplyError};
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let tab = rig.tab;
    // A copy under row 0, and an edit that stays staged so the page is not read again.
    mr_stage_a_copy(&mut rig);
    rig.edit_cell(4, MR_NAME, "kept");
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.runtime_mut(tab).unwrap().sql_apply_running = true;
        cx.notify();
    });
    mr_right_click(rig.visual, 2, MR_NAME);
    // The insert lands, the edit does not: the rows under the insert move up.
    rig.app.update(rig.visual, |this, cx| {
        let runtime = this.workspace.runtime(tab).unwrap();
        let (edits, rows) = (runtime.pending_edits.clone(), runtime.pending_sql_rows.clone());
        let partial = PartialApply { message: "stopped".into(), applied: vec![1], failed: vec![0], unknown: Vec::new(), not_attempted: Vec::new() };
        this.finish_sql_apply(tab, &edits, &rows, Err(SqlApplyError::PartiallyApplied(partial)), cx);
    });
    settle(rig.visual);
    mr_click(rig.visual, "grid-menu-delete-row");
    assert!(!mr_shows(rig.visual, "dialog-layer"), "no row is offered for deletion");
    assert_eq!(mr_staged_rows(&mut rig), (0, 0));
}

#[gpui::test]
fn a_staged_row_taken_away_under_the_menu_refuses_it(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let tab = rig.tab;
    mr_stage_a_copy(&mut rig);
    mr_right_click(rig.visual, 2, MR_NAME);
    // The rows under the copy move up: display row 2 is another row now, on the same page.
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.runtime_mut(tab).unwrap().remove_staged_insert(0);
        cx.notify();
    });
    settle(rig.visual);
    mr_click(rig.visual, "grid-menu-delete-row");
    assert!(!mr_shows(rig.visual, "dialog-layer"), "no row is offered for deletion");
    assert_eq!(mr_staged_rows(&mut rig), (0, 0));
    assert!(rig.detail_error().is_some(), "the refusal is said");
}

#[gpui::test]
fn a_delete_confirmed_over_changed_staged_rows_does_nothing(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let (app, tab) = (rig.app.clone(), rig.tab);
    mr_stage_a_copy(&mut rig);
    mr_select_rows(&app, rig.visual, 0, 2);
    mr_right_click(rig.visual, 0, MR_NAME);
    mr_click(rig.visual, "grid-menu-delete-row");
    assert!(mr_shows(rig.visual, "dialog-layer"), "asked first");
    // Another new row takes the copy's place: the stored rows stay where they were.
    app.update(rig.visual, |this, cx| {
        let runtime = this.workspace.runtime_mut(tab).unwrap();
        let mut other = runtime.remove_staged_insert(0).expect("the copy");
        other.values.retain(|(name, _)| name == "price");
        runtime.stage_inserts(vec![other], Some(0));
        cx.notify();
    });
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    assert_eq!(mr_staged_rows(&mut rig), (0, 1), "neither a deletion nor the discard of the new row");
    assert!(rig.detail_error().is_some(), "the refusal is said");
}

#[gpui::test]
fn a_mongo_delete_confirmed_over_a_reloaded_page_does_nothing(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    let name = mr_column(&app, visual, "name");
    mr_select_rows(&app, visual, 0, 1);
    mr_right_click(visual, 0, name);
    mr_click(visual, "grid-menu-delete-row");
    app.update(visual, |this, cx| {
        this.run_scenario_query_for_tab(this.active_id());
        cx.notify();
    });
    settle(visual);
    mr_click(visual, "mongo-delete-confirm");
    assert!(mr_mutations(&app, visual).is_empty());
}

#[gpui::test]
fn delete_is_disabled_while_an_apply_runs(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| {
        this.workspace.runtime_mut(tab).unwrap().sql_apply_running = true;
        cx.notify();
    });
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "grid-menu-delete-row");
    assert!(!mr_shows(rig.visual, "dialog-layer"));
}

/// The rig's table taken for an Elasticsearch index, its mapping changed by `change`.
fn mr_as_index(rig: &mut SqlRig<'_>, change: impl FnOnce(&mut Vec<crate::catalog::CatalogColumn>)) {
    mr_as_kind(rig, ConnectionKind::Elasticsearch);
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, _| change(&mut this.workspace.runtime_mut(tab).unwrap().structure_columns));
}

#[gpui::test]
fn a_field_the_table_does_not_name_is_not_dropped_from_a_copy(cx: &mut TestAppContext) {
    let db = SqliteDb::new(&format!("{MR_ITEMS} UPDATE items SET note = NULL WHERE id = 2;"));
    let mut rig = mr_rig(cx, &db, "items");
    let (app, tab) = (rig.app.clone(), rig.tab);
    // `dynamic: false`: the documents hold a field the mapping does not.
    mr_as_index(&mut rig, |columns| columns.retain(|column| column.name != "note"));
    app.read_with(rig.visual, |this, _| {
        let Err(refused) = this.prepare_sql_clone(tab, 0) else { panic!("a copy would lose `note`") };
        assert!(refused.contains("note"), "{refused}");
        assert!(this.prepare_sql_clone(tab, 1).is_ok(), "a row without the field is copied whole");
    });
    mr_right_click(rig.visual, 0, MR_NAME);
    mr_click(rig.visual, "grid-menu-clone");
    assert!(mr_shows(rig.visual, "dialog-layer"), "the refusal is shown");
    assert!(rig.staged_inserts().is_empty());
}

#[gpui::test]
fn an_index_copy_leaves_out_what_the_document_does_not_hold(cx: &mut TestAppContext) {
    let db = SqliteDb::new(&format!("{MR_ITEMS} UPDATE items SET note = NULL WHERE id = 2;"));
    let mut rig = mr_rig(cx, &db, "items");
    let (app, tab) = (rig.app.clone(), rig.tab);
    // A mapped field no document of the page has.
    mr_as_index(&mut rig, |columns| {
        columns.push(crate::catalog::CatalogColumn { name: "ghost".into(), data_type: "text".into(), nullable: true, ..Default::default() })
    });
    app.read_with(rig.visual, |this, _| {
        let Ok(crate::app::results::mutations::CloneSqlRow::Ready(request)) = this.prepare_sql_clone(tab, 1) else {
            panic!("{:?}", this.prepare_sql_clone(tab, 1).err());
        };
        let names: Vec<&str> = request.values.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["name", "price"], "neither the NULL nor the absent field is sent");
    });
}

#[gpui::test]
fn a_cql_insert_is_copied_only_with_every_key_column(cx: &mut TestAppContext) {
    use crate::app::results::copy::CopyFormat;
    use crate::app::results::export::ContextExportFormat;
    let db = SqliteDb::new("CREATE TABLE orders(tenant INTEGER, id INTEGER, total TEXT, PRIMARY KEY(tenant, id)); INSERT INTO orders VALUES (1, 1, 'a'), (1, 2, 'b');");
    let mut rig = mr_rig(cx, &db, "orders");
    let (app, tab) = (rig.app.clone(), rig.tab);
    mr_as_kind(&mut rig, ConnectionKind::Cassandra);
    // `id` and `total`, without the partition key.
    mr_select(&app, rig.visual, (0, 1), (1, 2));
    app.update(rig.visual, |this, _| {
        assert!(this.hidden_copy_formats(tab).contains(&CopyFormat::SqlInsert));
        assert!(this.copy_context_selection(tab, CopyFormat::SqlInsert).is_err());
    });
    app.update_in(rig.visual, |this, window, cx| this.export_context_selection(tab, ContextExportFormat::Sql, false, window, cx));
    settle(rig.visual);
    assert!(!rig.visual.did_prompt_for_new_path(), "no file is written");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    mr_select_rows(&app, rig.visual, 0, 1);
    app.update(rig.visual, |this, _| {
        assert!(!this.hidden_copy_formats(tab).contains(&CopyFormat::SqlInsert));
        assert!(this.copy_context_selection(tab, CopyFormat::SqlInsert).is_ok());
    });
}
