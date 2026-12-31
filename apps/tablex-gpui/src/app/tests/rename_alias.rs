// Rename of the alias or CTE under the caret (`rename_alias.rs`): F2, the dialog, one undo step. Which places are meant is tested in
// `completion::rename`.

#[gpui::test]
fn f2_renames_the_alias_under_the_caret_everywhere_and_undo_takes_it_back_at_once(cx: &mut TestAppContext) {
    let (app, visual, editor) = new_query_in_fixture_schema(cx);
    let sql = "select o.id, o.total from orders o where o.id > 1";
    type_in_editor(visual, sql);
    let text = |visual: &mut gpui::VisualTestContext| app.read_with(visual, |_, cx| editor.read(cx).value().to_string());
    let caret_at = |visual: &mut gpui::VisualTestContext, offset: usize| {
        visual.update(|window, cx| {
            editor.update(cx, |state, cx| {
                state.set_selected_range(offset..offset, cx);
                state.focus(window, cx);
            })
        });
        settle(visual);
    };
    // On a column there is nothing to rename.
    caret_at(visual, "select o.i".len());
    visual.simulate_keystrokes("f2");
    settle(visual);
    assert!(visual.debug_bounds("rename-alias-name").is_none());

    caret_at(visual, "select o.id, o".len());
    visual.simulate_keystrokes("f2");
    settle(visual);
    assert!(visual.debug_bounds("rename-alias-name").is_some());
    // The old name is selected, so typing replaces it; an empty one is not taken.
    visual.simulate_keystrokes("backspace enter");
    settle(visual);
    assert!(visual.debug_bounds("rename-alias-name").is_some(), "it stays open");
    visual.simulate_input("ord");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert!(visual.debug_bounds("rename-alias-name").is_none());
    assert_eq!(text(visual), "select ord.id, ord.total from orders ord where ord.id > 1");
    assert_eq!(app.read_with(visual, |_, cx| editor.read(cx).cursor()), "select ord.id, ord".len(), "the caret stays on the name");

    visual.simulate_keystrokes("secondary-z");
    settle(visual);
    assert_eq!(text(visual), sql);
}
