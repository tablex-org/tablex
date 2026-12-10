// Picking whole columns from the grid header: click, Shift-click, Cmd-click (Ctrl on Linux and Windows), the
// outline, copy, the footer's sums, export and screenshot over the picked columns, the rows a page gains later,
// and what a click on the sort button or the resize handle does instead.

/// `rows` rows of `id` (0..), `qty` (10 * id), `label` (`L<id>`) and `note` (`n<id>`).
fn column_pick_batch(rows: usize) -> arrow_array::RecordBatch {
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    let ints = |scale: i64| Int64Array::from_iter_values((0..rows as i64).map(|id| id * scale));
    let texts = |prefix: &'static str| StringArray::from_iter_values((0..rows).map(move |id| format!("{prefix}{id}")));
    arrow_array::RecordBatch::try_new(
        std::sync::Arc::new(arrow_schema::Schema::new(vec![
            arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false),
            arrow_schema::Field::new("qty", arrow_schema::DataType::Int64, false),
            arrow_schema::Field::new("label", arrow_schema::DataType::Utf8, false),
            arrow_schema::Field::new("note", arrow_schema::DataType::Utf8, false),
        ])),
        vec![
            std::sync::Arc::new(ints(1)) as ArrayRef,
            std::sync::Arc::new(ints(10)) as ArrayRef,
            std::sync::Arc::new(texts("L")) as ArrayRef,
            std::sync::Arc::new(texts("n")) as ArrayRef,
        ],
    )
    .expect("valid batch")
}

fn column_pick_grid(rows: usize) -> GridState<GridContentSource> {
    GridState::new(GridContentSource::Arrow(crate::grid_arrow::ArrowGridSource::new(vec![std::sync::Arc::new(
        column_pick_batch(rows),
    )])))
}

fn column_pick_app(cx: &mut TestAppContext, rows: usize) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, u64) {
    cx.update(|app| {
        gpui_component::init(app);
        theme::init(app);
        actions::bind_keys(app);
    });
    let (root, visual) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_for_test);
        gpui_component::Root::new(view, window, cx)
    });
    let app = visual.cx.read(|cx| root.read(cx).view().clone().downcast::<AppRoot>().expect("root holds AppRoot"));
    visual.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(700.0)));
    visual.update(|window, _| window.activate_window());
    let tab_id = app.update(visual, |this, cx| {
        let tab_id = this.workspace.open_ran_query_tab("test");
        this.reset_active_view();
        this.set_active_grid(column_pick_grid(rows));
        cx.notify();
        tab_id
    });
    settle(visual);
    (app, visual, tab_id)
}

fn header_center(visual: &mut gpui::VisualTestContext, column: usize) -> gpui::Point<gpui::Pixels> {
    let selector: &'static str = Box::leak(format!("grid-header-cell-{column}").into_boxed_str());
    visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is painted")).center()
}

/// Clicks the header of `column` with `modifiers`.
fn click_header(visual: &mut gpui::VisualTestContext, column: usize, modifiers: gpui::Modifiers) {
    let at = header_center(visual, column);
    visual.simulate_click(at, modifiers);
    settle(visual);
}

fn secondary_modifiers(visual: &mut gpui::VisualTestContext) -> gpui::Modifiers {
    visual.update(|_, cx| gpui::Modifiers::secondary_key(cx))
}

/// The picked spans of the active tab, as `(first, last)` display columns.
fn picked_spans(app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext) -> Vec<(usize, usize)> {
    app.read_with(visual, |this, _| {
        this.av().grid_ui.selection.borrow().columns.as_ref().map(|pick| pick.spans().to_vec()).unwrap_or_default()
    })
}

#[gpui::test]
fn a_header_click_picks_the_whole_column_shift_extends_and_cmd_adds_or_removes_one(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = column_pick_app(cx, 40);
    // Nothing picked, nothing outlined.
    assert!(picked_spans(&app, visual).is_empty());
    assert!(visual.debug_bounds("grid-header-outline-1").is_none());

    // A click: the column, every row of it (the cells are highlighted, an outline closes the block).
    click_header(visual, 1, Default::default());
    assert_eq!(picked_spans(&app, visual), [(1, 1)]);
    app.read_with(visual, |this, _| {
        let range = this.av().grid_ui.selection.borrow().range.expect("the column is selected").normalized();
        assert_eq!((range.start.row, range.end.row, range.start.column, range.end.column), (0, 39, 1, 1));
        assert!(this.av().grid_ui.selection.borrow().includes(CellPosition { row: 39, column: 1 }));
    });
    assert!(visual.debug_bounds("grid-header-outline-1").is_some(), "the outline starts on the header");
    assert!(visual.debug_bounds("grid-column-outline-0-1").is_some(), "closed at the top of the column");
    assert!(visual.debug_bounds("grid-column-outline-5-1").is_some(), "its sides run down it");
    assert!(visual.debug_bounds("grid-column-outline-39-1").is_none(), "only the rows on screen are painted");
    assert!(visual.debug_bounds("grid-header-outline-2").is_none());
    // The grid takes the keyboard, so Copy and the arrows work at once.
    let focused = visual.update(|window, cx| app.update(cx, |this, cx| this.av_mut().grid_focus(cx).is_focused(window)));
    assert!(focused, "the grid has the focus");

    // Shift: from the clicked column to this one.
    click_header(visual, 3, gpui::Modifiers::shift());
    assert_eq!(picked_spans(&app, visual), [(1, 3)]);
    click_header(visual, 2, gpui::Modifiers::shift());
    assert_eq!(picked_spans(&app, visual), [(1, 2)], "shift-click back shrinks it");

    // Cmd (Ctrl): adds a column next to nothing, then removes one from the middle.
    let secondary = secondary_modifiers(visual);
    click_header(visual, 0, secondary);
    assert_eq!(picked_spans(&app, visual), [(0, 2)], "joins the span it touches");
    click_header(visual, 3, secondary);
    click_header(visual, 1, secondary);
    assert_eq!(picked_spans(&app, visual), [(0, 0), (2, 3)], "removing the middle splits the block");
    assert!(visual.debug_bounds("grid-header-outline-1").is_none());
    assert!(visual.debug_bounds("grid-header-outline-2").is_some());

    // Every selection feature reads it through the same blocks.
    let blocks = app.read_with(visual, |this, _| this.selection_blocks(tab_id));
    assert_eq!(
        blocks.iter().map(|block| (block.start.column, block.end.column, block.end.row)).collect::<Vec<_>>(),
        [(0, 0, 39), (2, 3, 39)]
    );

    // A plain click picks just that column again; a click on a cell leaves the columns.
    click_header(visual, 2, Default::default());
    assert_eq!(picked_spans(&app, visual), [(2, 2)]);
    let cell = visual.debug_bounds("grid-body-cell-4-1").expect("a cell is painted").center();
    visual.simulate_click(cell, Default::default());
    settle(visual);
    assert!(picked_spans(&app, visual).is_empty(), "a cell pick replaces the columns");
    assert!(visual.debug_bounds("grid-header-outline-2").is_none());
    // Cmd-click on the only picked column clears the selection.
    click_header(visual, 2, Default::default());
    click_header(visual, 2, secondary);
    assert!(picked_spans(&app, visual).is_empty());
    app.read_with(visual, |this, _| assert!(this.av().grid_ui.selection.borrow().range.is_none()));
}

#[gpui::test]
fn the_sort_button_and_the_resize_handle_take_their_clicks_the_rest_of_the_header_picks(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = column_pick_app(cx, 40);
    // The sort button opens its menu and picks nothing.
    open_header_sort_menu(visual, 2);
    assert_eq!(open_sort_menu_column(&app, visual), Some(2));
    assert!(picked_spans(&app, visual).is_empty(), "the sort control did not pick the column");
    visual.simulate_keystrokes("escape");
    settle(visual);

    // The resize handle drags the width and picks nothing.
    let header = visual.debug_bounds("grid-header-cell-1").expect("header");
    let width = header.size.width;
    let start = gpui::point(header.right() - px(2.0), header.center().y);
    visual.simulate_event(gpui::MouseDownEvent { button: MouseButton::Left, position: start, modifiers: Default::default(), click_count: 1, first_mouse: false });
    for delta in [20.0, 60.0] {
        visual.simulate_event(gpui::MouseMoveEvent {
            position: gpui::point(start.x + px(delta), start.y),
            pressed_button: Some(MouseButton::Left),
            modifiers: Default::default(),
        });
        settle(visual);
    }
    visual.simulate_event(gpui::MouseUpEvent { button: MouseButton::Left, position: gpui::point(start.x + px(60.0), start.y), modifiers: Default::default(), click_count: 1 });
    settle(visual);
    let resized = visual.debug_bounds("grid-header-cell-1").expect("header").size.width;
    assert!(resized > width, "the column grew: {width:?} -> {resized:?}");
    assert!(picked_spans(&app, visual).is_empty(), "a resize is not a pick");

    // The name of the header is the pick: a click right of the name, left of the button.
    click_header(visual, 1, Default::default());
    assert_eq!(picked_spans(&app, visual), [(1, 1)]);
    // The sort button of a picked column still opens its menu and keeps the pick.
    open_header_sort_menu(visual, 1);
    assert_eq!(open_sort_menu_column(&app, visual), Some(1));
    assert_eq!(picked_spans(&app, visual), [(1, 1)]);
    app.read_with(visual, |this, _| assert_eq!(this.workspace.tab(tab_id).unwrap().applied_order_by, ""));
}

#[gpui::test]
fn copy_reads_the_picked_columns_and_the_arrow_keys_start_from_the_top_cell(cx: &mut TestAppContext) {
    let (app, visual, _) = column_pick_app(cx, 12);
    let secondary = secondary_modifiers(visual);
    click_header(visual, 0, Default::default());
    click_header(visual, 2, secondary);
    visual.simulate_keystrokes("secondary-c");
    settle(visual);
    // Only the two picked columns, every row; the columns between are not in it.
    let copied = clipboard_text(visual);
    let lines: Vec<&str> = copied.lines().collect();
    assert_eq!(lines.len(), 12, "one line per loaded row: {copied}");
    assert_eq!(lines[0], "0\tL0");
    assert_eq!(lines[11], "11\tL11");
    assert!(!copied.contains("n3") && !copied.contains("\t0\t"), "{copied}");

    // One column and Down: the next cell below the first one (the keys continue from the top of the column).
    click_header(visual, 1, Default::default());
    visual.simulate_keystrokes("down");
    settle(visual);
    app.read_with(visual, |this, _| {
        let selection = this.av().grid_ui.selection.borrow();
        assert!(selection.columns.is_none(), "an arrow key leaves the pick for a cell");
        assert_eq!(selection.selected_cells(), [CellPosition { row: 1, column: 1 }]);
    });
}

#[gpui::test]
fn the_footer_sums_the_picked_columns_over_every_loaded_row(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = column_pick_app(cx, 40);
    let label = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.update(visual, |this, _| this.selection_stats(tab_id).and_then(|stats| stats.sums_label()).unwrap_or_default())
    };
    click_header(visual, 0, Default::default());
    // 0 + 1 + ... + 39.
    assert!(label(&app, visual).starts_with("SUM: 780"), "{}", label(&app, visual));
    click_header(visual, 1, gpui::Modifiers::shift());
    assert!(label(&app, visual).starts_with("SUM: 8580"), "{}", label(&app, visual));
    // A text column adds nothing; the sums are of the numbers.
    let secondary = secondary_modifiers(visual);
    click_header(visual, 3, secondary);
    assert!(label(&app, visual).starts_with("SUM: 8580"), "{}", label(&app, visual));
    // Dropping the first column leaves qty alone.
    click_header(visual, 0, secondary);
    assert!(label(&app, visual).starts_with("SUM: 7800"), "{}", label(&app, visual));
    let stats = app.update(visual, |this, _| this.selection_stats(tab_id)).expect("stats");
    assert_eq!(stats.rows, 40);
}

#[gpui::test]
fn picked_columns_cover_the_rows_a_page_gains_or_loses_after_the_click(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = column_pick_app(cx, 20);
    click_header(visual, 0, Default::default());
    assert_eq!(app.read_with(visual, |this, _| this.selection_blocks(tab_id)[0].end.row), 19);
    // Rows land (as the rows a staged insert adds do): the pick is of them too, copy and sums included.
    app.update(visual, |this, cx| {
        this.workspace.runtime_mut(tab_id).unwrap().grid = column_pick_grid(50);
        cx.notify();
    });
    settle(visual);
    assert_eq!(app.read_with(visual, |this, _| this.selection_blocks(tab_id)[0].end.row), 49);
    let copied = app.read_with(visual, |this, _| this.copy_context_selection(tab_id, results::copy::CopyFormat::Tsv).expect("copy"));
    assert_eq!(copied.lines().count(), 50);
    assert!(app.update(visual, |this, _| this.selection_stats(tab_id)).unwrap().sums_label().unwrap().starts_with("SUM: 1225"));
    // And fewer: the pick stays whole over what is left.
    app.update(visual, |this, cx| {
        this.workspace.runtime_mut(tab_id).unwrap().grid = column_pick_grid(5);
        cx.notify();
    });
    settle(visual);
    assert_eq!(app.read_with(visual, |this, _| this.selection_blocks(tab_id)[0].end.row), 4);
    assert_eq!(picked_spans(&app, visual), [(0, 0)]);
}

#[gpui::test]
fn export_and_screenshot_take_the_picked_columns_side_by_side(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = column_pick_app(cx, 8);
    let secondary = secondary_modifiers(visual);
    click_header(visual, 0, Default::default());
    click_header(visual, 3, secondary);
    app.read_with(visual, |this, _| {
        // What an export writes: the picked columns, in order, every row.
        let blocks = this.selection_blocks(tab_id);
        let data = this.collect_copy_context_blocks(tab_id, &blocks, usize::MAX, true).expect("export data");
        assert_eq!(data.columns, ["id", "note"]);
        assert_eq!(data.rows.len(), 8);
        // The picture is as wide as the two columns together.
        let widths = &this.av().grid_ui.layout.widths;
        let picture = this.prepare_selected_snapshot(tab_id).expect("a picture of the picked columns");
        assert_eq!(picture.bounds.width, widths[0].ceil() as u32 + widths[3].ceil() as u32);
    });
}

#[gpui::test]
fn a_right_click_on_a_header_picks_its_column_unless_it_is_picked_already(cx: &mut TestAppContext) {
    let (app, visual, _) = column_pick_app(cx, 12);
    let right_click = |visual: &mut gpui::VisualTestContext, column: usize| {
        let at = header_center(visual, column);
        visual.simulate_event(gpui::MouseDownEvent { button: MouseButton::Right, position: at, modifiers: Default::default(), click_count: 1, first_mouse: false });
        settle(visual);
        visual.simulate_keystrokes("escape");
        settle(visual);
    };
    click_header(visual, 0, Default::default());
    click_header(visual, 1, gpui::Modifiers::shift());
    right_click(visual, 1);
    assert_eq!(picked_spans(&app, visual), [(0, 1)], "inside the picked columns: they stay");
    right_click(visual, 3);
    assert_eq!(picked_spans(&app, visual), [(3, 3)], "outside: the column is picked");
    app.read_with(visual, |this, _| assert_eq!(this.av().grid_ui.context_header, Some(3)));
}

/// Measures a header click on a column of `rows` rows: the click, the frame after it, the model alone, and the header menu's
/// scan for identical values.
fn measure_pick(cx: &mut TestAppContext, rows: usize) {
    use std::time::Instant;
    let (app, visual, tab_id) = column_pick_app(cx, rows);
    let started = Instant::now();
    let at = header_center(visual, 1);
    visual.simulate_click(at, Default::default());
    let click = started.elapsed();
    let started = Instant::now();
    settle(visual);
    let frame = started.elapsed();
    let started = Instant::now();
    app.update(visual, |this, _| {
        for _ in 0..1000 {
            this.view(tab_id).grid_ui.selection.borrow_mut().pick_column(2, rows, crate::grid::ColumnPickMode::Replace);
            let _ = this.selection_blocks(tab_id);
        }
    });
    let model = started.elapsed() / 1000;
    assert_eq!(app.read_with(visual, |this, _| this.selection_blocks(tab_id)[0].end.row), rows - 1);
    app.update(visual, |this, _| {
        let started = Instant::now();
        let found = this.identical_value_columns(tab_id);
        let differ = started.elapsed();
        this.workspace.runtime_mut(tab_id).unwrap().grid = identical_values_grid(rows);
        this.reset_tab_view(tab_id);
        let started = Instant::now();
        let found_identical = this.identical_value_columns(tab_id);
        eprintln!(
            "PICK {rows} rows: click {click:?}, frame {frame:?}, pick + blocks {model:?}; identical scan: {differ:?} on columns that differ ({} found), {:?} with 3 identical ({} found)",
            found.len(),
            started.elapsed(),
            found_identical.len()
        );
    });
}

#[gpui::test]
#[ignore = "on-demand measurement; run with --ignored --nocapture"]
fn picking_a_column_of_forty_rows_measured(cx: &mut TestAppContext) {
    measure_pick(cx, 40);
}

#[gpui::test]
#[ignore = "on-demand measurement; run with --ignored --nocapture"]
fn picking_a_column_of_a_million_rows_measured(cx: &mut TestAppContext) {
    measure_pick(cx, 1_000_000);
}

/// What the pick costs does not depend on the rows: the same few allocations for ten rows and for a million.
#[test]
fn picking_a_column_allocates_the_same_for_ten_rows_and_for_a_million() {
    use crate::grid::{ColumnPickMode, GridSelection};
    let allocations = |rows: usize| {
        let mut selection = GridSelection::default();
        let mut run = || {
            for column in 0..100 {
                selection.pick_column(column % 4, rows, ColumnPickMode::Replace);
                selection.pick_column(6 + column % 3, rows, ColumnPickMode::Toggle);
                selection.fit_rows(rows);
                assert_eq!(selection.blocks().count(), 2);
                assert!(selection.includes(CellPosition { row: rows - 1, column: 6 + column % 3 }));
            }
        };
        // Warm-up: whatever the process allocates once.
        run();
        let before = crate::grid_bench::thread_allocation_count();
        run();
        crate::grid_bench::thread_allocation_count() - before
    };
    // The two spans of a pick over 200 picks, however many rows: nothing per row.
    let (few, many) = (allocations(10), allocations(1_000_000));
    assert!(few <= 1000 && many == few, "{few} allocations for 10 rows, {many} for a million");
}
