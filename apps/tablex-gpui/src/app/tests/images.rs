// "Copy as Image" and "Save as Image": the selected grid cells (the page when none are) and the selected SQL of the
// editor, as PNGs on the clipboard or in a file the user names. The picture's make-up is tested in `sql_image` and
// `snapshot`; these drive the commands.

/// The PNG on the clipboard, if it holds an image.
fn clipboard_png(visual: &mut gpui::VisualTestContext) -> Option<Vec<u8>> {
    visual.cx.read_from_clipboard().and_then(|item| {
        item.entries().iter().find_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(image.bytes().to_vec()),
            _ => None,
        })
    })
}

#[gpui::test]
fn copy_as_image_puts_the_selected_cells_on_the_clipboard_and_the_page_when_none_are(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    app.update(visual, |this, cx| {
        let mut selected = this.av().grid_ui.selection.borrow_mut();
        selected.select(CellPosition { row: 0, column: 1 });
        selected.extend_to(CellPosition { row: 1, column: 2 });
        drop(selected);
        this.copy_snapshot_image(this.active_id(), cx);
    });
    visual.run_until_parked();
    let selected = image::load_from_memory(&clipboard_png(visual).expect("an image on the clipboard")).unwrap();
    // A header row and two rows of two columns.
    assert!(selected.width() > 0 && selected.height() >= 3 * crate::theme::ROW_HEIGHT as u32);

    // Nothing selected: the whole page, which is more than two rows of two columns.
    app.update(visual, |this, cx| {
        this.av().grid_ui.selection.borrow_mut().clear();
        this.copy_snapshot_image(this.active_id(), cx);
    });
    visual.run_until_parked();
    let page = image::load_from_memory(&clipboard_png(visual).expect("an image on the clipboard")).unwrap();
    assert!(page.height() > selected.height(), "{}x{} against {}x{}", page.width(), page.height(), selected.width(), selected.height());
    app.update(visual, |this, _| assert!(this.av().detail_ui.error.is_none(), "{:?}", this.av().detail_ui.error));
}

#[gpui::test]
fn copy_as_image_of_a_page_wider_than_a_picture_holds_takes_the_columns_that_fit(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    app.update(visual, |this, cx| {
        let columns = this.display_column_count(this.active_id());
        assert!(columns >= 3, "the sample has several columns");
        // Together the columns are far wider than the 8192px a picture can be.
        for column in 0..columns {
            let tab = this.active_id();
            this.view_mut(tab).grid_ui.layout.set_width(column, 4000.0);
        }
        this.av().grid_ui.selection.borrow_mut().clear();
        this.copy_snapshot_image(this.active_id(), cx);
    });
    visual.run_until_parked();
    app.update(visual, |this, _| assert!(this.av().detail_ui.error.is_none(), "{:?}", this.av().detail_ui.error));
    let image = image::load_from_memory(&clipboard_png(visual).expect("an image on the clipboard")).unwrap();
    assert!(image.width() <= 8192 && image.width() >= 4000, "the first column at least: {}", image.width());
}

#[gpui::test]
fn save_as_image_writes_a_png_to_the_chosen_path_and_cancel_writes_nothing(cx: &mut TestAppContext) {
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    let path = std::env::temp_dir().join(format!("tablex-as-image-{}.png", uuid::Uuid::new_v4()));
    app.update(visual, |this, cx| {
        this.av().grid_ui.selection.borrow_mut().select(CellPosition { row: 0, column: 1 });
        this.save_snapshot_image(this.active_id(), cx);
    });
    visual.run_until_parked();
    assert!(visual.did_prompt_for_new_path());
    visual.simulate_new_path_selection(|_| None);
    visual.run_until_parked();
    assert!(!path.exists());
    app.update(visual, |this, cx| this.save_snapshot_image(this.active_id(), cx));
    visual.run_until_parked();
    visual.simulate_new_path_selection(|_| Some(path.clone()));
    visual.run_until_parked();
    let decoded = image::load_from_memory(&std::fs::read(&path).unwrap()).unwrap();
    assert!(decoded.width() > 0 && decoded.height() > 0);
    std::fs::remove_file(path).unwrap();
}

#[gpui::test]
fn the_selected_sql_is_a_picture_on_the_clipboard_or_in_a_file(cx: &mut TestAppContext) {
    use super::sql_image::ImageTarget;
    let mut rig = ExplainRig::new(cx);
    let tab = rig.tab(ConnectionKind::Postgres, "select a,\n  b\nfrom t where x = 'y'");
    // No selection: a note, and nothing on the clipboard.
    sql_select(&mut rig, tab, 3..3);
    rig.app.update_in(rig.visual, |this, window, cx| this.editor_selection_as_image(ImageTarget::Clipboard, window, cx));
    rig.visual.run_until_parked();
    assert!(clipboard_png(rig.visual).is_none());

    sql_select(&mut rig, tab, 0..33);
    rig.app.update_in(rig.visual, |this, window, cx| this.editor_selection_as_image(ImageTarget::Clipboard, window, cx));
    // The picture is rasterised in the background.
    for _ in 0..200 {
        rig.visual.run_until_parked();
        if clipboard_png(rig.visual).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let picture = image::load_from_memory(&clipboard_png(rig.visual).expect("a picture on the clipboard")).unwrap();
    // Three lines at the diagram export's 2x scale.
    assert_eq!(picture.height(), ((3.0 * 19.0 + 28.0) * 2.0_f32).ceil() as u32);

    let path = std::env::temp_dir().join(format!("tablex-sql-image-{}.png", uuid::Uuid::new_v4()));
    rig.app.update_in(rig.visual, |this, window, cx| this.editor_selection_as_image(ImageTarget::File, window, cx));
    for _ in 0..200 {
        rig.visual.run_until_parked();
        if rig.visual.did_prompt_for_new_path() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    rig.visual.simulate_new_path_selection(|_| Some(path.clone()));
    rig.visual.run_until_parked();
    assert!(image::load_from_memory(&std::fs::read(&path).unwrap()).is_ok());
    std::fs::remove_file(path).unwrap();
}
