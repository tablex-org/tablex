// The menu of a grid header's right-click: its groups, and what each entry does to the column or the picked columns,
// through the real clicks (right-click a header, click an entry) and, for the submenus, the keyboard.

/// Right-clicks the header of `column`; the menu is open afterwards.
fn open_header_menu(visual: &mut gpui::VisualTestContext, column: usize) {
    let at = header_center(visual, column);
    visual.simulate_event(gpui::MouseDownEvent {
        button: MouseButton::Right,
        position: at,
        modifiers: Default::default(),
        click_count: 1,
        first_mouse: false,
    });
    settle(visual);
}

/// Clicks the entry painted under `selector` (it closes the menu).
fn click_menu_entry(visual: &mut gpui::VisualTestContext, selector: &'static str) {
    let entry = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is in the menu"));
    visual.simulate_click(entry.center(), Default::default());
    settle(visual);
}

/// Moves to the `entry`-th (1 = the first) selectable entry of the open menu and opens its submenu.
fn open_menu_submenu(visual: &mut gpui::VisualTestContext, entry: usize) {
    for _ in 0..entry {
        visual.simulate_keystrokes("down");
    }
    visual.simulate_keystrokes("right");
    settle(visual);
}

fn menu_entry_exists(visual: &mut gpui::VisualTestContext, selector: &'static str) -> bool {
    visual.debug_bounds(selector).is_some()
}

fn close_menu(visual: &mut gpui::VisualTestContext) {
    visual.simulate_keystrokes("escape");
    settle(visual);
}

/// `rows` rows of `id`, `qty`, `const` (the same text in every row), `nulls` (NULL in every row), `blank` (an empty
/// string, then NULLs: not the same) and `mixed`.
fn identical_values_grid(rows: usize) -> GridState<GridContentSource> {
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    let batch = arrow_array::RecordBatch::try_new(
        std::sync::Arc::new(arrow_schema::Schema::new(vec![
            arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false),
            arrow_schema::Field::new("qty", arrow_schema::DataType::Int64, false),
            arrow_schema::Field::new("const", arrow_schema::DataType::Utf8, true),
            arrow_schema::Field::new("nulls", arrow_schema::DataType::Utf8, true),
            arrow_schema::Field::new("blank", arrow_schema::DataType::Utf8, true),
            arrow_schema::Field::new("mixed", arrow_schema::DataType::Utf8, true),
        ])),
        vec![
            std::sync::Arc::new(Int64Array::from_iter_values(0..rows as i64)) as ArrayRef,
            std::sync::Arc::new(Int64Array::from_iter_values(std::iter::repeat_n(7, rows))) as ArrayRef,
            std::sync::Arc::new(StringArray::from_iter(std::iter::repeat_n(Some("same"), rows))) as ArrayRef,
            std::sync::Arc::new(StringArray::from_iter(std::iter::repeat_n(None::<&str>, rows))) as ArrayRef,
            std::sync::Arc::new(StringArray::from_iter((0..rows).map(|row| (row == 0).then_some("")))) as ArrayRef,
            std::sync::Arc::new(StringArray::from_iter((0..rows).map(|row| Some(if row == rows - 1 { "last" } else { "same" })))) as ArrayRef,
        ],
    )
    .expect("valid batch");
    GridState::new(GridContentSource::Arrow(crate::grid_arrow::ArrowGridSource::new(vec![std::sync::Arc::new(batch)])))
}

#[gpui::test]
fn the_header_menu_lists_its_groups_in_order(cx: &mut TestAppContext) {
    let (app, visual, _) = sql_table_app(cx);
    visual.update(|window, _| window.activate_window());
    settle(visual);
    open_header_menu(visual, 2);
    let order = [
        "header-menu-copy-name",
        "header-menu-copy-metadata",
        "header-menu-details",
        "header-menu-hide",
        "header-menu-hide-identical",
        "header-menu-pin",
        "header-menu-freeze-to",
        "header-menu-freeze-first",
        "header-menu-bulk-edit",
        "header-menu-clear-selection",
        "header-menu-screenshot",
    ];
    let tops: Vec<f32> = order
        .iter()
        .map(|selector| f32::from(visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is in the menu")).top()))
        .collect();
    assert!(tops.windows(2).all(|pair| pair[0] < pair[1]), "in this order: {tops:?}");
    // One column: no count entries.
    assert!(!menu_entry_exists(visual, "header-menu-copy-names") && !menu_entry_exists(visual, "header-menu-freeze-selected"));
    // The sort belongs to the sort button: the sort entries are not here.
    assert!(!menu_entry_exists(visual, "grid-header-menu-comment"));
    // Right-clicking the header picked its column.
    assert_eq!(picked_spans(&app, visual), [(2, 2)]);
    close_menu(visual);
    assert!(!menu_entry_exists(visual, "header-menu-copy-name"), "Escape closes it");
}

#[gpui::test]
fn copy_column_name_metadata_and_names_put_text_on_the_clipboard(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = sql_table_app(cx);
    visual.update(|window, _| window.activate_window());
    app.update(visual, |this, _| {
        let runtime = this.workspace.runtime_mut(tab_id).unwrap();
        let status = runtime.structure_columns.iter_mut().find(|column| column.name == "status").expect("the status column");
        status.comment = Some("Where the order stands".into());
    });
    settle(visual);

    open_header_menu(visual, 2);
    click_menu_entry(visual, "header-menu-copy-name");
    assert_eq!(clipboard_text(visual), "status");

    open_header_menu(visual, 2);
    click_menu_entry(visual, "header-menu-copy-metadata");
    let metadata = clipboard_text(visual);
    let lines: Vec<&str> = metadata.lines().collect();
    assert_eq!(lines[0], "Name: status", "{metadata}");
    assert!(lines.iter().any(|line| line.starts_with("Type: ")), "{metadata}");
    assert!(lines.contains(&"Nullable: Yes"), "{metadata}");
    assert!(lines.contains(&"Primary key: No"), "{metadata}");
    assert_eq!(lines.last(), Some(&"Comment: Where the order stands"), "{metadata}");

    // Two picked columns: the count entries appear, and all of them are copied (names with a tab, metadata a blank line apart).
    click_header(visual, 1, Default::default());
    click_header(visual, 2, gpui::Modifiers::shift());
    open_header_menu(visual, 2);
    assert_eq!(picked_spans(&app, visual), [(1, 2)], "a right-click inside the picked columns keeps them");
    click_menu_entry(visual, "header-menu-copy-names");
    assert_eq!(clipboard_text(visual), "name\tstatus");
    open_header_menu(visual, 2);
    click_menu_entry(visual, "header-menu-copy-metadata");
    let metadata = clipboard_text(visual);
    assert!(metadata.starts_with("Name: name\n") && metadata.contains("\n\nName: status\n"), "{metadata}");
    // Copy Column Name stays the clicked column's.
    open_header_menu(visual, 2);
    click_menu_entry(visual, "header-menu-copy-name");
    assert_eq!(clipboard_text(visual), "status");
}

#[gpui::test]
fn open_column_details_opens_the_column_tab_on_the_clicked_column(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = sql_table_app(cx);
    visual.update(|window, _| window.activate_window());
    settle(visual);
    open_header_menu(visual, 2);
    click_menu_entry(visual, "header-menu-details");
    app.read_with(visual, |this, _| {
        let state = this.tab_cell_detail(tab_id).expect("the panel state");
        assert!(state.open && state.tab == CellDetailTab::Column);
        assert_eq!(state.column.as_ref().map(|column| column.name.as_str()), Some("status"));
    });
}

#[gpui::test]
fn highlight_tints_the_picked_columns_of_the_tab_and_none_clears_them(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = sql_table_app(cx);
    visual.update(|window, _| window.activate_window());
    settle(visual);
    let tints = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| {
            let mut tints: Vec<(String, super::results::column_menu::ColumnTint)> =
                this.view(tab_id).grid_ui.column_tints.iter().map(|(name, tint)| (name.clone(), *tint)).collect();
            tints.sort_by(|a, b| a.0.cmp(&b.0));
            tints
        })
    };
    use super::results::column_menu::ColumnTint;
    // Highlight is the fourth entry (after the three copy entries).
    open_header_menu(visual, 2);
    open_menu_submenu(visual, 4);
    for selector in ["header-menu-tint-blue", "header-menu-tint-green", "header-menu-tint-yellow", "header-menu-tint-red", "header-menu-tint-purple", "header-menu-tint-none"] {
        assert!(menu_entry_exists(visual, selector), "{selector}");
    }
    click_menu_entry(visual, "header-menu-tint-green");
    assert_eq!(tints(&app, visual), [("status".to_string(), ColumnTint::Green)]);
    assert!(menu_entry_exists(visual, "grid-header-tint-2"), "the header shows it too");
    assert!(!menu_entry_exists(visual, "grid-header-tint-1"));

    // The picked columns take it together; the one that has it is checked when the menu opens again.
    click_header(visual, 1, Default::default());
    click_header(visual, 3, gpui::Modifiers::shift());
    open_header_menu(visual, 1);
    // Four entries of copy (names and metadata too), then Highlight.
    open_menu_submenu(visual, 5);
    click_menu_entry(visual, "header-menu-tint-red");
    assert_eq!(
        tints(&app, visual),
        [("active".to_string(), ColumnTint::Red), ("name".to_string(), ColumnTint::Red), ("status".to_string(), ColumnTint::Red)]
    );

    // None clears them.
    open_header_menu(visual, 1);
    open_menu_submenu(visual, 5);
    click_menu_entry(visual, "header-menu-tint-none");
    assert!(tints(&app, visual).is_empty());
}

#[gpui::test]
fn hide_this_column_goes_through_the_columns_the_table_bar_shows(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = sql_table_app(cx);
    visual.update(|window, _| window.activate_window());
    settle(visual);
    open_header_menu(visual, 2);
    click_menu_entry(visual, "header-menu-hide");
    app.read_with(visual, |this, _| assert_eq!(this.workspace.tab(tab_id).unwrap().table_hidden_columns, ["status"]));
    assert!(visual.debug_bounds("grid-header-cell-7").is_none(), "one header fewer");
    assert!(visual.debug_bounds("sql-columns-button").is_some());

    // Picked columns go together.
    click_header(visual, 2, Default::default());
    click_header(visual, 3, gpui::Modifiers::shift());
    open_header_menu(visual, 3);
    click_menu_entry(visual, "header-menu-hide");
    app.read_with(visual, |this, _| {
        let mut hidden = this.workspace.tab(tab_id).unwrap().table_hidden_columns.clone();
        hidden.sort();
        assert_eq!(hidden.len(), 3, "{hidden:?}");
        assert!(hidden.contains(&"status".to_string()));
    });

    // Every column picked: nothing to hide, and the menu says why.
    let columns = app.read_with(visual, |this, _| this.display_column_count(tab_id));
    click_header(visual, 0, Default::default());
    click_header(visual, columns - 1, gpui::Modifiers::shift());
    open_header_menu(visual, 0);
    assert!(menu_entry_exists(visual, "header-menu-hide-reason"));
    let before = app.read_with(visual, |this, _| this.workspace.tab(tab_id).unwrap().table_hidden_columns.clone());
    click_menu_entry(visual, "header-menu-hide");
    app.read_with(visual, |this, _| assert_eq!(this.workspace.tab(tab_id).unwrap().table_hidden_columns, before));
    close_menu(visual);
}

#[gpui::test]
fn hide_columns_with_identical_values_hides_what_the_loaded_rows_show_the_same(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = sql_table_app(cx);
    visual.update(|window, _| window.activate_window());
    app.update(visual, |this, _| {
        this.workspace.runtime_mut(tab_id).unwrap().grid = identical_values_grid(30);
        this.reset_tab_view(tab_id);
    });
    settle(visual);
    // The same value in every row (NULL counts as one value, an empty string is another): qty, const and nulls.
    let found = app.read_with(visual, |this, _| this.identical_value_columns(tab_id));
    assert_eq!(found, [1, 2, 3]);
    // Against what every cell says.
    let oracle: Vec<usize> = app.read_with(visual, |this, _| {
        let grid = this.grid(tab_id);
        (0..grid.column_count())
            .filter(|column| {
                let cell = |row: usize| {
                    let position = CellPosition { row, column: *column };
                    (grid.cell_is_null(position), grid.full_cell_text(position))
                };
                (1..grid.row_count()).all(|row| cell(row) == cell(0))
            })
            .collect()
    });
    assert_eq!(oracle, found);
    open_header_menu(visual, 0);
    assert!(menu_entry_exists(visual, "header-menu-hide-identical"));
    click_menu_entry(visual, "header-menu-hide-identical");
    app.read_with(visual, |this, _| {
        let mut hidden = this.workspace.tab(tab_id).unwrap().table_hidden_columns.clone();
        hidden.sort();
        assert_eq!(hidden, ["const", "nulls", "qty"]);
        assert_eq!(this.display_column_count(tab_id), 3);
        // Nothing identical is left.
        assert!(this.identical_value_columns(tab_id).is_empty());
    });

    // All the columns identical: one stays.
    app.update(visual, |this, _| {
        use arrow_array::{ArrayRef, StringArray};
        let batch = arrow_array::RecordBatch::try_new(
            std::sync::Arc::new(arrow_schema::Schema::new(vec![
                arrow_schema::Field::new("a", arrow_schema::DataType::Utf8, false),
                arrow_schema::Field::new("b", arrow_schema::DataType::Utf8, false),
            ])),
            vec![
                std::sync::Arc::new(StringArray::from(vec!["x", "x", "x"])) as ArrayRef,
                std::sync::Arc::new(StringArray::from(vec!["y", "y", "y"])) as ArrayRef,
            ],
        )
        .unwrap();
        this.workspace.tab_mut(tab_id).unwrap().table_hidden_columns.clear();
        this.workspace.runtime_mut(tab_id).unwrap().grid =
            GridState::new(GridContentSource::Arrow(crate::grid_arrow::ArrowGridSource::new(vec![std::sync::Arc::new(batch)])));
        this.reset_tab_view(tab_id);
        assert_eq!(this.identical_value_columns(tab_id), [1], "the first column stays");
    });
}

#[gpui::test]
fn hide_entries_say_why_a_result_cannot_hide_its_columns(cx: &mut TestAppContext) {
    // A query result has no column visibility to go through.
    let (app, visual, tab_id) = column_pick_app(cx, 10);
    open_header_menu(visual, 1);
    assert!(menu_entry_exists(visual, "header-menu-hide-reason"));
    click_menu_entry(visual, "header-menu-hide");
    app.read_with(visual, |this, _| {
        assert!(this.workspace.tab(tab_id).unwrap().table_hidden_columns.is_empty());
        assert_eq!(this.display_column_count(tab_id), 4);
    });
    close_menu(visual);
}

#[gpui::test]
fn freeze_selected_current_and_to_this_column_map_onto_the_pin_model(cx: &mut TestAppContext) {
    let (app, visual) = wide_grid_app(cx, 30, 100);
    visual.update(|window, _| window.activate_window());
    settle(visual);
    // Freeze Selected Columns (2).
    click_header(visual, 2, Default::default());
    click_header(visual, 3, gpui::Modifiers::shift());
    open_header_menu(visual, 3);
    click_menu_entry(visual, "header-menu-freeze-selected");
    assert_eq!(pinned_state(&app, visual).2, ["col2", "col3"]);

    // Freeze Current Column: after the pinned ones (display column 4 is col4 here).
    open_header_menu(visual, 4);
    click_menu_entry(visual, "header-menu-pin");
    assert_eq!(pinned_state(&app, visual).2, ["col2", "col3", "col4"]);

    // Freeze to This Column: every column up to it, the loose ones after it (the display order is col2, col3, col4, col0, col1, col5).
    open_header_menu(visual, 4);
    click_menu_entry(visual, "header-menu-freeze-to");
    let (pinned, order, names) = pinned_state(&app, visual);
    assert_eq!(pinned, 5);
    assert_eq!(&order[..6], &[2, 3, 4, 0, 1, 5], "display order up to the clicked column");
    assert_eq!(names, ["col2", "col3", "col4", "col0", "col1"]);

    // The same entry reads Unpin Column on a pinned column; Unpin All Columns.
    open_header_menu(visual, 0);
    click_menu_entry(visual, "header-menu-pin");
    assert_eq!(pinned_state(&app, visual).0, 4);
    open_header_menu(visual, 3);
    click_menu_entry(visual, "header-menu-unpin-all");
    assert_eq!(pinned_state(&app, visual).0, 0);
}

fn shown_names(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Vec<String> {
    app.read_with(visual, |this, _| {
        let tab = this.active_id();
        (0..this.display_column_count(tab)).map(|column| this.active_grid().column_name(this.source_column_for_display(tab, column).unwrap()).unwrap().to_owned()).collect()
    })
}

/// A frozen field of a MongoDB result: edits still go to the field clicked, staged ones do not hold it back, hiding fields and a
/// new page keep it in front.
#[gpui::test]
fn a_mongodb_result_freezes_its_fields_and_edits_the_right_one(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    visual.update(|window, _| window.activate_window());
    let before = shown_names(&app, visual);
    let at = mr_column(&app, visual, "name");
    assert!(at > 0, "{before:?}");
    open_header_menu(visual, at);
    assert!(!menu_entry_exists(visual, "header-menu-freeze-reason"));
    click_menu_entry(visual, "header-menu-pin");
    assert_eq!(pinned_state(&app, visual).2, ["name"]);
    let mut frozen = before.clone();
    frozen.remove(at);
    frozen.insert(0, "name".into());
    assert_eq!(shown_names(&app, visual), frozen);

    // The first column is `name` now: Set NULL there is a change of `name`.
    mr_select_rows(&app, visual, 1, 1);
    mr_right_click(visual, 1, 0);
    mr_click(visual, "grid-menu-set-null");
    assert_eq!(mr_mutations(&app, visual), [("update".to_owned(), serde_json::json!({"$set": {"name": null}}))]);

    // A second field, with the change still staged: it stays on its field.
    open_header_menu(visual, 3);
    assert!(!menu_entry_exists(visual, "header-menu-freeze-reason"));
    click_menu_entry(visual, "header-menu-pin");
    assert_eq!(pinned_state(&app, visual).2, ["name".to_owned(), frozen[3].clone()]);
    let null_at = |visual: &mut gpui::VisualTestContext, column: usize| app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        this.build_cell_detail(tab, CellPosition { row: 1, column }).unwrap().is_null
    });
    assert!(null_at(visual, 0) && !null_at(visual, 1));

    // Another page (the same rows again) and a hidden field keep the frozen ones in front.
    app.update(visual, |this, cx| {
        let tab = this.active_id();
        this.reset_tab_view(tab);
        cx.notify();
    });
    settle(visual);
    assert_eq!(shown_names(&app, visual)[..2], ["name".to_owned(), frozen[3].clone()]);
    open_header_menu(visual, 2);
    let hidden = shown_names(&app, visual)[2].clone();
    click_menu_entry(visual, "header-menu-hide");
    let shown = shown_names(&app, visual);
    assert!(!shown.contains(&hidden), "{shown:?}");
    assert_eq!(shown[..2], ["name".to_owned(), frozen[3].clone()]);
    assert_eq!(app.read_with(visual, |this, _| this.av().grid_ui.pinned), 2);

    open_header_menu(visual, 0);
    click_menu_entry(visual, "header-menu-unpin-all");
    let mut rest = before;
    rest.retain(|name| *name != hidden);
    assert_eq!(shown_names(&app, visual), rest);
}

/// Pin Column of the cell menu, on every kind: it is a feature of the grid, whatever filled it.
#[gpui::test]
fn every_kind_freezes_a_column_from_the_cell_menu(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let app = rig.app.clone();
    for kind in ConnectionKind::ALL {
        mr_as_kind(&mut rig, kind);
        for (item, column, pinned) in [("grid-menu-pin", MR_NOTE, 1), ("grid-menu-unpin", 0, 0)] {
            mr_select_rows(&app, rig.visual, 0, 0);
            mr_right_click(rig.visual, 0, column);
            mr_click(rig.visual, item);
            assert_eq!(app.read_with(rig.visual, |this, _| this.av().grid_ui.pinned), pinned, "{kind:?} {item}");
        }
    }
}

#[gpui::test]
fn edit_entries_are_disabled_with_the_reason_on_a_result_that_cannot_be_edited_and_work_elsewhere(cx: &mut TestAppContext) {
    // No table behind the rows: no key to address them by.
    let (app, visual, tab_id) = column_pick_app(cx, 10);
    open_header_menu(visual, 1);
    assert!(menu_entry_exists(visual, "header-menu-edit-reason"));
    click_menu_entry(visual, "header-menu-bulk-edit");
    assert!(!visual.update(|window, cx| window.has_active_dialog(cx)), "Bulk Edit is disabled");
    app.read_with(visual, |this, _| assert!(this.workspace.runtime(tab_id).unwrap().pending_edits.is_empty()));
    close_menu(visual);

    // A table result: Bulk Edit opens its dialog, Generate Value stages values over the column, Clear Selection clears.
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    visual.update(|window, _| {
        window.activate_window();
        window.refresh();
    });
    settle(visual);
    open_header_menu(visual, 2);
    assert!(!menu_entry_exists(visual, "header-menu-edit-reason"));
    click_menu_entry(visual, "header-menu-bulk-edit");
    assert!(visual.update(|window, cx| window.has_active_dialog(cx)), "Bulk Edit opened its dialog");
    close_menu(visual);

    open_header_menu(visual, 2);
    // Generate Value is the entry after Bulk Edit: copy (3), Highlight, Hide, Freeze (3), then Bulk Edit.
    click_menu_entry(visual, "header-menu-clear-selection");
    app.read_with(visual, |this, _| assert!(this.av().grid_ui.selection.borrow().range.is_none()));
}

#[gpui::test]
fn the_screenshot_of_the_picked_columns_is_a_png_on_the_clipboard_of_the_rows_on_screen(cx: &mut TestAppContext) {
    let (app, visual, _) = column_pick_app(cx, 400);
    let secondary = secondary_modifiers(visual);
    click_header(visual, 0, Default::default());
    click_header(visual, 2, secondary);
    open_header_menu(visual, 2);
    click_menu_entry(visual, "header-menu-screenshot");
    visual.run_until_parked();
    app.read_with(visual, |this, _| assert!(this.av().detail_ui.error.is_none(), "{:?}", this.av().detail_ui.error));
    let png = clipboard_png(visual).expect("a PNG on the clipboard");
    let image = image::load_from_memory(&png).unwrap();
    // Two columns of 160px side by side; a header row and the rows the grid shows (not the 400 of the page).
    let widths = app.read_with(visual, |this, _| this.av().grid_ui.layout.widths.clone());
    assert_eq!(image.width(), widths[0].ceil() as u32 + widths[2].ceil() as u32);
    let rows = app.read_with(visual, |this, _| this.av().visible_rows(400).map(|(first, last)| last - first + 1)).unwrap();
    assert!(rows < 100, "{rows}");
    assert_eq!(image.height(), (rows as u32 + 1) * crate::theme::ROW_HEIGHT as u32);
}

#[gpui::test]
fn export_writes_the_picked_columns_of_every_loaded_row_and_refresh_reruns_the_table(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = sql_table_app(cx);
    visual.update(|window, _| window.activate_window());
    let dir = std::env::temp_dir().join(format!("tablex-column-menu-{}", uuid::Uuid::new_v4()));
    app.update(visual, |this, _| {
        std::sync::Arc::make_mut(&mut this.settings).results.export.folder = dir.display().to_string();
    });
    settle(visual);
    click_header(visual, 0, Default::default());
    click_header(visual, 1, gpui::Modifiers::shift());
    open_header_menu(visual, 1);
    // Export is the entry before Refresh: from the end, one up.
    visual.simulate_keystrokes("up up");
    visual.simulate_keystrokes("right");
    settle(visual);
    // The submenu opens on its first format, CSV.
    visual.simulate_keystrokes("down enter");
    settle(visual);
    visual.run_until_parked();
    let file = export_files(&dir, "csv").pop().expect("a CSV file of the picked columns");
    let csv = std::fs::read_to_string(&file).unwrap();
    let rows = app.read_with(visual, |this, _| this.grid(tab_id).row_count());
    assert_eq!(csv.lines().count(), rows + 1, "the header and every loaded row");
    assert_eq!(csv.lines().next().unwrap(), "id,name", "the two picked columns");
    std::fs::remove_dir_all(dir).unwrap();

    // The export says how it ended in a dialog; closing it, Refresh (the last entry) runs the table's query again.
    assert!(visual.update(|window, cx| window.has_active_dialog(cx)), "the export's dialog");
    visual.simulate_keystrokes("escape");
    settle(visual);
    let generation = header_generation(&app, visual, tab_id);
    open_header_menu(visual, 1);
    visual.simulate_keystrokes("up enter");
    settle(visual);
    assert!(header_generation(&app, visual, tab_id) > generation, "the query ran again");
}
