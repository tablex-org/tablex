// How far apart two values are (see `value_delta`): the chip in the toolbar of the Compare tab, and the span in the footer of a grid
// selection. The Arrow page of `tz_app` has an epoch column (0), text (1), a `timestamptz` (2) and a `timestamp` (3); the cells are picked with
// real clicks and the Compare Values item of the cell menu. The reading and the arithmetic are proved in `value_delta`.

/// The delta of the compare tab `tab_id`: `(chip text, tooltip, what a click copies)`; `None` when the tab has no chip.
fn vd_delta(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab_id: ddl_compare::CompareKey) -> Option<(String, String, String)> {
    let drawn = visual.debug_bounds("compare-delta").is_some();
    let held = app.read_with(visual, |this, _| this.compare_state(tab_id).unwrap().values.as_ref().and_then(|values| values.delta.clone()));
    assert_eq!(drawn, held.is_some(), "the chip is drawn exactly when there is a delta");
    held.map(|delta| (delta.text, delta.tooltip, delta.copy))
}

/// Compares the cells from `from` to `to` of the page through the cell menu; returns the compare tab.
fn vd_compare(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, from: (usize, usize), to: (usize, usize)) -> ddl_compare::CompareKey {
    vc_menu(visual, from, to);
    vc_click(visual, "compare-values");
    let tab = vc_tab(app, visual);
    vc_wait_diffed(app, visual, tab);
    tab
}

/// Compares the cell at `at` with the clipboard `text` through the cell menu; returns the compare tab.
fn vd_compare_clipboard(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, at: (usize, usize), text: &str) -> ddl_compare::CompareKey {
    vc_click_cell(visual, at.0, at.1, Default::default());
    vc_set_clipboard(visual, text);
    vc_right_click(visual, at.0, at.1);
    vc_click(visual, "compare-with-clipboard");
    let tab = vc_tab(app, visual);
    vc_wait_diffed(app, visual, tab);
    tab
}

/// The compare of the panel of the result tab `result` closed with its tab of the panel.
fn vd_close_compare(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, result: u64, _compare: ddl_compare::CompareKey) {
    app.update(visual, |this, cx| this.close_cell_detail_tab(result, CellDetailTab::Compare, cx));
    settle(visual);
}

/// The epoch column shown as UTC dates, as its "Show as Date-Time" format does.
fn vd_epoch_columns(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab: u64) {
    app.update(visual, |this, _| {
        let format = TimeFormat { unit: Unit::Auto, target: Zone::Utc, pattern: Pattern::DateTime, ..TimeFormat::default() };
        let columns = crate::time_zone::TimeColumns::new(vec![Some(format.resolve().unwrap()), None, None, None]);
        this.grid(tab).source().set_time_columns(Some(std::sync::Arc::new(columns)));
    });
    settle(visual);
}

#[gpui::test]
fn two_timestamp_cells_show_how_far_apart_they_are_and_swap_flips_it(cx: &mut TestAppContext) {
    let (app, visual, _) = tz_app(cx);
    // `wall` of rows 0 and 1: 2024-01-02 04:04:05.25 and 2024-06-01 00:00:00.
    let tab = vd_compare(&app, visual, (0, 3), (1, 3));
    let (text, tooltip, copy) = vd_delta(&app, visual, tab).expect("two timestamps have a delta");
    assert_eq!(text, "Right is 150 days 19 h 55 m later");
    assert_eq!(copy, "P150DT19H55M54.75S");
    assert!(tooltip.contains("Exact span: 13031754.75 s (P150DT19H55M54.75S)"), "{tooltip}");
    assert!(tooltip.contains("Left (UTC): 2024-01-02T04:04:05.25Z") && tooltip.contains("Right (UTC): 2024-06-01T00:00:00Z"), "{tooltip}");

    // Swap turns it around, live; the toggles that only change the diff leave it alone.
    vc_click(visual, "compare-swap");
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vd_delta(&app, visual, tab).unwrap().0, "Right is 150 days 19 h 55 m earlier");
    assert_eq!(vd_delta(&app, visual, tab).unwrap().2, "-P150DT19H55M54.75S");
    vc_click(visual, "compare-options");
    vc_click(visual, "compare-ignore-whitespace");
    vc_wait_diffed(&app, visual, tab);
    assert_eq!(vd_delta(&app, visual, tab).unwrap().0, "Right is 150 days 19 h 55 m earlier");

    // A click on the chip copies the exact duration.
    vc_set_clipboard(visual, "before");
    vc_click(visual, "compare-delta");
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("-P150DT19H55M54.75S"));
}

#[gpui::test]
fn an_integer_is_a_number_until_its_column_is_shown_as_dates(cx: &mut TestAppContext) {
    let (app, visual, result) = tz_app(cx);
    // The epoch column holds 1752033379 (seconds) and 1752033379687 (milliseconds).
    let tab = vd_compare(&app, visual, (0, 0), (1, 0));
    let (text, _, copy) = vd_delta(&app, visual, tab).expect("two integers are numbers");
    assert_eq!(text, "Right − Left = +1750281346308 (+99900.0%)");
    assert_eq!(copy, "1750281346308");
    vc_click(visual, "compare-delta");
    assert_eq!(visual.cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("1750281346308"), "a number is copied as plain decimal");

    // Shown as dates, the same two cells are two points in time 687 ms apart.
    vd_close_compare(&app, visual, result, tab);
    vd_epoch_columns(&app, visual, result);
    let tab = vd_compare(&app, visual, (0, 0), (1, 0));
    let (text, tooltip, copy) = vd_delta(&app, visual, tab).expect("two dates have a delta");
    assert_eq!(text, "Right is 687 ms later");
    assert_eq!(copy, "PT0.687S");
    assert!(tooltip.contains("Left (UTC): 2025-07-09T03:56:19Z"), "{tooltip}");
}

#[gpui::test]
fn values_that_are_not_two_scalars_of_one_kind_have_no_chip(cx: &mut TestAppContext) {
    let (app, visual, result) = tz_app(cx);
    // Text against JSON from the clipboard: no chip, and no empty place for it.
    let tab = vd_compare_clipboard(&app, visual, (1, 1), "{\"a\": 1, \"b\": [2, 3]}");
    assert_eq!(vd_delta(&app, visual, tab), None);
    vd_close_compare(&app, visual, result, tab);
    // A timestamp against the clipboard's integer: different kinds.
    let tab = vd_compare_clipboard(&app, visual, (0, 3), "1752033379");
    assert_eq!(vd_delta(&app, visual, tab), None);
    vd_close_compare(&app, visual, result, tab);
    // A value of several lines is never parsed.
    let tab = vd_compare_clipboard(&app, visual, (0, 0), "1\n2");
    assert_eq!(vd_delta(&app, visual, tab), None);
}

#[gpui::test]
fn the_same_number_written_two_ways_is_equal_as_numbers(cx: &mut TestAppContext) {
    let (app, visual, _) = tz_app(cx);
    let tab = vd_compare_clipboard(&app, visual, (0, 0), "1752033379.0");
    assert_eq!(vd_delta(&app, visual, tab).unwrap().0, "Equal as numbers", "1752033379 and 1752033379.0 differ as text only");
}

fn vd_footer_has_span(visual: &mut gpui::VisualTestContext) -> bool {
    visual.debug_bounds("result-status-span").is_some()
}

#[gpui::test]
fn the_footer_gives_the_span_of_the_selected_date_times_and_a_gap_for_two(cx: &mut TestAppContext) {
    let (app, visual, tab) = tz_app(cx);
    // One cell has no span; text is not a date-time.
    vc_click_cell(visual, 0, 3, Default::default());
    assert!(!vd_footer_has_span(visual));
    vc_click_cell(visual, 1, 1, Default::default());
    vc_click_cell(visual, 0, 1, gpui::Modifiers::shift());
    assert!(!vd_footer_has_span(visual), "a text column is not a date-time column");

    // Two `timestamp` cells: a gap.
    vc_click_cell(visual, 0, 3, Default::default());
    vc_click_cell(visual, 1, 3, gpui::Modifiers::shift());
    assert!(vd_footer_has_span(visual));
    let temporal = app.update(visual, |this, _| this.selection_stats(tab).and_then(|stats| stats.temporal)).expect("two date-times");
    assert_eq!(temporal.count, 2);
    assert_eq!(crate::value_delta::span_label(temporal.earliest, temporal.latest, temporal.count, temporal.date_only), "Gap 150 days 19 h 55 m");

    // The `timestamptz` and `timestamp` columns together: three date-times (the NULL is skipped), so a span.
    vc_click_cell(visual, 0, 2, Default::default());
    vc_click_cell(visual, 1, 3, gpui::Modifiers::shift());
    let temporal = app.update(visual, |this, _| this.selection_stats(tab).and_then(|stats| stats.temporal)).expect("three date-times");
    assert_eq!(temporal.count, 3);
    assert_eq!(crate::value_delta::span_label(temporal.earliest, temporal.latest, temporal.count, temporal.date_only), "Span 150 days 20 h 55 m");
    assert!(vd_footer_has_span(visual));
}

#[gpui::test]
fn an_epoch_column_shown_as_dates_gives_a_span_of_the_dates_next_to_its_numbers(cx: &mut TestAppContext) {
    let (app, visual, tab) = tz_app(cx);
    vc_click_cell(visual, 0, 0, Default::default());
    vc_click_cell(visual, 1, 0, gpui::Modifiers::shift());
    assert!(!vd_footer_has_span(visual), "an integer column is numbers until it is shown as dates");
    vd_epoch_columns(&app, visual, tab);
    vc_click_cell(visual, 0, 0, Default::default());
    vc_click_cell(visual, 1, 0, gpui::Modifiers::shift());
    assert!(vd_footer_has_span(visual));
    let stats = app.update(visual, |this, _| this.selection_stats(tab)).expect("stats");
    let temporal = stats.temporal.expect("two dates");
    assert_eq!(crate::value_delta::span_label(temporal.earliest, temporal.latest, temporal.count, temporal.date_only), "Gap 687 ms");
    assert_eq!(stats.sum_label(), "1753785413066", "the numbers of the column still add up");
}
