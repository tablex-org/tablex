// Column comments in the header's sort menu and the filter's column list: under the column's name when it has one.

/// Gives columns of the active tab's table a comment (the table metadata the app already loads).
fn comment_columns(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, comments: &[(&str, &str)]) {
    app.update(visual, |this, _| {
        let tab_id = this.active_id();
        for column in &mut this.workspace.runtime_mut(tab_id).unwrap().structure_columns {
            if let Some((_, comment)) = comments.iter().find(|(name, _)| *name == column.name) {
                column.comment = Some((*comment).to_owned());
            }
        }
    });
    settle(visual);
}

#[gpui::test]
fn the_sort_menu_of_a_column_with_a_comment_shows_it_under_the_name(cx: &mut TestAppContext) {
    let (app, visual, _) = sql_table_app(cx);
    visual.update(|window, _| window.activate_window());
    settle(visual);
    comment_columns(&app, visual, &[("name", "Who placed the order")]);
    app.read_with(visual, |this, _| {
        let comments = this.column_comments(this.active_id());
        assert_eq!(comments.get("name"), Some(&"Who placed the order"));
        assert_eq!(comments.len(), 1, "a column with no comment is not in the map");
    });
    let commented = column_named(&app, visual, "name");
    open_header_sort_menu(visual, commented);
    assert!(visual.debug_bounds("grid-header-menu-comment").is_some(), "the comment is the menu's first row");
    visual.simulate_keystrokes("escape");
    settle(visual);
    // A column with none has the plain menu.
    let plain = column_named(&app, visual, "id");
    open_header_sort_menu(visual, plain);
    assert!(visual.debug_bounds("grid-header-menu-comment").is_none());
}

#[gpui::test]
fn the_filters_column_list_shows_comments_and_searches_them(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual, _) = sql_table_app(cx);
    comment_columns(&app, visual, &[("status", "Lifecycle state of the order")]);
    open_filter_popover(visual);
    click_selector(visual, "sql-filter-column-1");
    assert!(visual.debug_bounds("sql-filter-column-comment").is_some(), "the list has the comment line");
    // The comment is searched too: typing a word of it finds the column.
    visual.simulate_input("lifecycle");
    settle(visual);
    // The first match is the highlighted row; the typed text, as a name to use, is the one under it.
    visual.simulate_keystrokes("enter");
    settle(visual);
    let rules = filter_tab(&app, visual).table_filter.rules;
    assert_eq!(rules[0].column, "status", "found by its comment");
}

#[test]
fn a_filter_column_matches_by_name_or_comment() {
    use gpui_component::select::SelectItem as _;
    let choice = results::column_pick::ColumnChoice::new("status", Some("Lifecycle state"), true);
    assert_eq!(choice.title().as_ref(), "status");
    assert_eq!(choice.value(), "status");
    assert!(choice.matches("STAT") && choice.matches("lifecycle") && !choice.matches("price"));
    let plain = results::column_pick::ColumnChoice::new("id", None, true);
    assert!(plain.matches("id") && !plain.matches("lifecycle"));
}
