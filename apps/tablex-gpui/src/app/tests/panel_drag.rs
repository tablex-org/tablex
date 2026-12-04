// Real-interaction proofs for docking the side panels by dragging their header: the zones under the
// pointer, the overlay while the drag is over one, the drop, a short press, Escape and a release
// outside the window. Uses the helpers of the tab bar, cell detail, error log and history tests.

/// The area under the focused pane's tab strip, where a dragged panel picks its zone.
fn pane_content(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> gpui::Bounds<gpui::Pixels> {
    let pane = app.read_with(visual, |this, _| this.workspace.focused_pane().get());
    let pane = visual.debug_bounds(Box::leak(format!("pane-{pane}").into_boxed_str())).expect("the pane is drawn");
    let bar = visual.debug_bounds("workspace-tab-bar").expect("the tab strip is drawn");
    gpui::Bounds::from_corners(gpui::point(pane.left(), bar.bottom()), pane.bottom_right())
}

fn dragging_a_panel(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> bool {
    app.read_with(visual, |this, _| this.shell.panel_drag.dragging())
}

/// Presses the header handle `handle`, moves past the drag threshold and on to `to`, and leaves the
/// button down.
fn hold_header_at(visual: &mut gpui::VisualTestContext, handle: &'static str, to: gpui::Point<gpui::Pixels>) {
    let from = visual.debug_bounds(handle).unwrap_or_else(|| panic!("{handle} is drawn")).center();
    tb_drag(visual, from, to, false);
}

fn release_at(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    visual.simulate_mouse_up(at, gpui::MouseButton::Left, Default::default());
    tb_settle(visual);
}

fn cell_detail_placement_now(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: u64) -> CellDetailPlacement {
    app.read_with(visual, |this, _| this.tab_cell_detail(tab_id).unwrap().placement)
}

#[gpui::test]
fn dragging_the_value_panel_header_docks_it_by_zone_and_a_short_press_changes_nothing(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "populated");
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
    let tab_id = app.update(visual, |this, cx| {
        let tab_id = this.active_id();
        this.select_grid_cell(tab_id, CellPosition { row: 1, column: 1 });
        this.open_cell_detail_tab(tab_id, CellDetailTab::Details, cx);
        tab_id
    });
    settle(visual);
    let handle = "cell-detail-drag-handle";
    let area = pane_content(&app, visual);
    let right_edge = gpui::point(area.right() - gpui::px(20.0), area.center().y);
    let bottom_edge = gpui::point(area.center().x, area.bottom() - gpui::px(20.0));

    // A press that does not move, or moves under the threshold, changes nothing.
    let at = visual.debug_bounds(handle).expect("the handle").center();
    visual.simulate_mouse_down(at, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_move(at + gpui::point(gpui::px(1.0), gpui::px(0.0)), Some(gpui::MouseButton::Left), Default::default());
    assert!(!dragging_a_panel(&app, visual), "a move of one pixel starts no drag");
    visual.simulate_mouse_up(at, gpui::MouseButton::Left, Default::default());
    tb_settle(visual);
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Right);
    assert!(visual.debug_bounds("cell-detail-panel").is_some());

    // The header's own controls keep working (the place menu opens from a click).
    click_debug_button(visual, "cell-detail-placement");
    settle(visual);
    assert!(visual.debug_bounds("cell-detail-placement-bottom").is_some());
    click_debug_button(visual, "cell-detail-placement-right");
    settle(visual);

    // Dropping on the place the panel has changes nothing, and shows no zone.
    hold_header_at(visual, handle, right_edge);
    assert!(dragging_a_panel(&app, visual));
    assert!(visual.debug_bounds("panel-drop-overlay-right").is_none());
    release_at(visual, right_edge);
    assert!(!dragging_a_panel(&app, visual));
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Right);

    // The bottom edge shows its zone while the drag is over it, and docks the panel there.
    hold_header_at(visual, handle, bottom_edge);
    assert!(visual.debug_bounds("panel-drop-overlay-bottom").is_some(), "the zone is shown");
    assert!(visual.debug_bounds("panel-drop-overlay-right").is_none());
    release_at(visual, bottom_edge);
    assert!(visual.debug_bounds("panel-drop-overlay-bottom").is_none(), "the zone goes with the drag");
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Bottom);
    assert!(visual.debug_bounds("cell-detail-panel").is_some());

    // And from the bottom to the right edge.
    hold_header_at(visual, handle, right_edge);
    assert!(visual.debug_bounds("panel-drop-overlay-right").is_some());
    release_at(visual, right_edge);
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Right);

    // The middle of the area floats the panel at the pointer.
    let middle = area.center();
    hold_header_at(visual, handle, middle);
    assert!(visual.debug_bounds("panel-drop-overlay-popup").is_some());
    release_at(visual, middle);
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Popup);
    let position = app.read_with(visual, |this, _| this.tab_cell_detail(tab_id).unwrap().popup.geometry.position).expect("placed at the drop");
    assert!((position.0 + 520.0 / 2.0 - f32::from(middle.x)).abs() < 2.0, "centred on the pointer: {position:?}");
    // A popup keeps its own move by the header: no panel drag starts from it.
    let popup_handle = visual.debug_bounds(handle).expect("the popup's handle").center();
    tb_drag(visual, popup_handle, popup_handle + gpui::point(gpui::px(-60.0), gpui::px(40.0)), false);
    assert!(!dragging_a_panel(&app, visual));
    visual.simulate_mouse_up(popup_handle, gpui::MouseButton::Left, Default::default());
    tb_settle(visual);
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Popup);
    pick_cell_detail_place(visual, "right");

    // Escape cancels a drag: nothing moves, the zone goes.
    hold_header_at(visual, handle, bottom_edge);
    assert!(visual.debug_bounds("panel-drop-overlay-bottom").is_some());
    visual.simulate_keystrokes("escape");
    tb_settle(visual);
    assert!(!dragging_a_panel(&app, visual));
    assert!(visual.debug_bounds("panel-drop-overlay-bottom").is_none());
    release_at(visual, bottom_edge);
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Right, "the cancelled drag moved nothing");

    // Released over something that is not a zone (the sidebar): nothing moves.
    let sidebar = gpui::point(gpui::px(40.0), gpui::px(400.0));
    hold_header_at(visual, handle, sidebar);
    release_at(visual, sidebar);
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Right);

    // The tab strip: the panel opens in a tab, which keeps showing it.
    let strip = visual.debug_bounds("workspace-tab-bar").expect("strip").center();
    hold_header_at(visual, handle, strip);
    assert!(visual.debug_bounds("panel-drop-overlay-tab").is_some(), "the strip shows it takes the panel");
    release_at(visual, strip);
    let host = value_tab_of(&app, visual, tab_id).expect("a Value tab");
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Tab);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().map(|tab| tab.id)), Some(host));
    assert!(visual.debug_bounds("cell-detail-panel").is_some());

    // From the tab, the right edge docks it again and the tab goes.
    let area = pane_content(&app, visual);
    let right_edge = gpui::point(area.right() - gpui::px(20.0), area.center().y);
    hold_header_at(visual, handle, right_edge);
    assert!(visual.debug_bounds("panel-drop-overlay-right").is_some());
    release_at(visual, right_edge);
    assert_eq!(value_tab_count(&app, visual), 0);
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Right);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().map(|tab| tab.id)), Some(tab_id));

    // Released outside the app's window: a window of its own.
    let outside = gpui::point(gpui::px(1400.0), gpui::px(400.0));
    hold_header_at(visual, handle, outside);
    release_at(visual, outside);
    assert_eq!(cell_detail_placement_now(&app, visual, tab_id), CellDetailPlacement::Window);
    assert_eq!(window_count(visual), 2, "a window of its own");
}

#[gpui::test]
fn dragging_the_error_log_header_docks_it_in_a_tab_by_zone_or_in_a_window(cx: &mut TestAppContext) {
    let (app, visual) = error_log_app(cx);
    open_log_pane(visual);
    let handle = "error-log-notice";
    let place = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| error_log_place_of(app, visual);
    assert_eq!(place(&app, visual), crate::settings::ErrorLogPlace::Bottom);
    let area = pane_content(&app, visual);
    let right_edge = gpui::point(area.right() - gpui::px(20.0), area.center().y);

    // The right edge: shown while over it, docked on release.
    hold_header_at(visual, handle, right_edge);
    assert!(visual.debug_bounds("panel-drop-overlay-right").is_some());
    release_at(visual, right_edge);
    assert_eq!(place(&app, visual), crate::settings::ErrorLogPlace::Right);

    // A short press on the header changes nothing.
    let at = visual.debug_bounds(handle).expect("the handle").center();
    visual.simulate_mouse_down(at, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_up(at, gpui::MouseButton::Left, Default::default());
    tb_settle(visual);
    assert_eq!(place(&app, visual), crate::settings::ErrorLogPlace::Right);

    // The strip: a tab of its own.
    let strip = visual.debug_bounds("workspace-tab-bar").expect("strip").center();
    hold_header_at(visual, handle, strip);
    assert!(visual.debug_bounds("panel-drop-overlay-tab").is_some());
    release_at(visual, strip);
    assert_eq!(place(&app, visual), crate::settings::ErrorLogPlace::Tab);
    assert!(app.read_with(visual, |this, _| this.error_log.tab.is_some()));

    // The middle of the area floats it; Escape in a drag leaves it where it is.
    let area = pane_content(&app, visual);
    hold_header_at(visual, handle, area.center());
    assert!(visual.debug_bounds("panel-drop-overlay-popup").is_some());
    visual.simulate_keystrokes("escape");
    tb_settle(visual);
    release_at(visual, area.center());
    assert_eq!(place(&app, visual), crate::settings::ErrorLogPlace::Tab);
    hold_header_at(visual, handle, area.center());
    release_at(visual, area.center());
    assert_eq!(place(&app, visual), crate::settings::ErrorLogPlace::Popup);
    assert!(app.read_with(visual, |this, _| this.error_log.tab.is_none()), "the tab went");
}

#[gpui::test]
fn dragging_the_history_pane_header_docks_it_and_offers_no_tab(cx: &mut TestAppContext) {
    let (app, visual, _) = history_with_rows(cx);
    visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
    settle(visual);
    let handle = "history-preview-drag";
    assert_eq!(history_place_of(&app, visual), crate::settings::HistoryDetailPlace::Right);
    let area = pane_content(&app, visual);
    let bottom_edge = gpui::point(area.center().x, area.bottom() - gpui::px(20.0));

    hold_header_at(visual, handle, bottom_edge);
    assert!(visual.debug_bounds("panel-drop-overlay-bottom").is_some());
    release_at(visual, bottom_edge);
    assert_eq!(history_place_of(&app, visual), crate::settings::HistoryDetailPlace::Bottom);

    // The pane is in a tab already: the strip is not a zone for it.
    let strip = visual.debug_bounds("workspace-tab-bar").expect("strip").center();
    hold_header_at(visual, handle, strip);
    assert!(visual.debug_bounds("panel-drop-overlay-tab").is_none());
    release_at(visual, strip);
    assert_eq!(history_place_of(&app, visual), crate::settings::HistoryDetailPlace::Bottom);

    let right_edge = gpui::point(area.right() - gpui::px(20.0), area.center().y);
    hold_header_at(visual, handle, right_edge);
    release_at(visual, right_edge);
    assert_eq!(history_place_of(&app, visual), crate::settings::HistoryDetailPlace::Right);
}
