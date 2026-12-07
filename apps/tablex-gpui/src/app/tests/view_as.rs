// "View as" in the Value panel and "Copy as Converted" in the cell menu: a value shown or copied converted, never
// stored, the choice kept per column of the tab. The conversions themselves are tested in `value_view` and
// `cell_value`; these drive the panel and the copy.

const VIEW_AS_JSON: &str = r#"{"id":42,"name":"Ada","tags":["a","b"],"active":true}"#;
const VIEW_AS_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn view_as_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, u64) {
    let (app, cx) = column_type_app(cx);
    let tab_id = app.update(cx, |this, _| {
        let tab_id = this.workspace.open_ran_query_tab("Query");
        let schema = std::sync::Arc::new(arrow_schema::Schema::new(vec![
            arrow_schema::Field::new("ts", arrow_schema::DataType::Utf8, true),
            arrow_schema::Field::new("other", arrow_schema::DataType::Utf8, true),
            arrow_schema::Field::new("pic", arrow_schema::DataType::Utf8, true),
            arrow_schema::Field::new("doc", arrow_schema::DataType::Utf8, true),
        ]));
        let column = |values: Vec<Option<&str>>| {
            std::sync::Arc::new(arrow_array::StringArray::from(values)) as arrow_array::ArrayRef
        };
        let batch = arrow_array::RecordBatch::try_new(
            schema,
            vec![
                column(vec![Some("1752033379687"), Some("1752033380000"), Some("plain")]),
                column(vec![Some("1752033379687"), Some("1752033380000"), Some("plain")]),
                column(vec![Some(VIEW_AS_PNG), Some("plain"), Some("plain")]),
                column(vec![Some(VIEW_AS_JSON), Some("plain"), Some("plain")]),
            ],
        )
        .expect("valid test batch");
        let runtime = this.workspace.runtime_mut(tab_id).expect("query runtime");
        runtime.grid = GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![std::sync::Arc::new(batch)])));
        runtime.structure_columns = ["ts", "other", "pic", "doc"]
            .iter()
            .map(|name| catalog_column(name, "text"))
            .collect();
        this.reset_active_view();
        this.select_grid_cell(this.active_id(), CellPosition { row: 0, column: 0 });
        std::sync::Arc::make_mut(&mut this.settings).results.datetime_zone = "+07:00".into();
        tab_id
    });
    cx.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(800.0)));
    app.update(cx, |this, cx| this.open_cell_detail_tab(this.active_id(), CellDetailTab::Details, cx));
    view_as_settle(cx);
    (app, cx, tab_id)
}

fn view_as_settle(cx: &mut gpui::VisualTestContext) {
    for _ in 0..2 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
}

fn view_as_select(app: &gpui::Entity<AppRoot>, cx: &mut gpui::VisualTestContext, row: usize, column: usize) {
    app.update(cx, |this, _| this.select_grid_cell(this.active_id(), CellPosition { row, column }));
    view_as_settle(cx);
}

#[gpui::test]
fn the_view_as_choice_follows_its_column_and_never_changes_the_stored_value(cx: &mut TestAppContext) {
    use crate::cell_value::ConvertKind;
    let (app, cx, _tab_id) = view_as_app(cx);
    // A Unix timestamp offers the menu; nothing is previewed until a kind is picked.
    assert!(cx.debug_bounds("cell-detail-convert").is_some());
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_none());

    app.update(cx, |this, cx| {
        this.av_mut().detail_ui.convert.insert(0, ConvertKind::UnixTimestamp);
        cx.notify();
    });
    view_as_settle(cx);
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_some(), "the chosen conversion is previewed");
    // The next cell of the column keeps it; the other column and a cell it does not apply to show the value.
    view_as_select(&app, cx, 1, 0);
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_some(), "the choice follows the column");
    view_as_select(&app, cx, 0, 1);
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_none(), "another column has its own choice");
    view_as_select(&app, cx, 2, 0);
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_none(), "a value the kind does not apply to");
    view_as_select(&app, cx, 0, 0);
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_some(), "back on the column: still chosen");

    // Read-only: the panel's value and the cell are the stored text.
    app.read_with(cx, |this, _| {
        let detail = this.selected_cell_detail(this.active_id()).expect("a selected cell");
        assert_eq!(&*detail.value, "1752033379687");
        assert!(detail.convert_options.contains(&ConvertKind::UnixTimestamp));
        assert!(this.pending_cell_text(this.active_id(), CellPosition { row: 0, column: 0 }).is_none());
    });
}

#[gpui::test]
fn the_view_as_preview_is_made_once_per_cell_and_conversion_not_on_every_frame(cx: &mut TestAppContext) {
    use crate::cell_value::ConvertKind;
    let (app, cx, tab_id) = view_as_app(cx);
    view_as_select(&app, cx, 0, 3);
    let made = |app: &gpui::Entity<AppRoot>, cx: &mut gpui::VisualTestContext, kind| {
        app.read_with(cx, |this, _| {
            let detail = this.selected_cell_detail(tab_id).expect("a selected cell");
            this.converted_preview(tab_id, detail, kind, None)
        })
    };
    let first = made(&app, cx, ConvertKind::JsonCompact).expect("the JSON converts");
    assert_eq!(&*first, VIEW_AS_JSON, "already compact");
    // Asked again (a frame), it is the text made before, not a new one.
    let again = made(&app, cx, ConvertKind::JsonCompact).expect("kept");
    assert!(std::sync::Arc::ptr_eq(&first, &again));
    // Another conversion of the same cell is made anew; so is the same one on another cell.
    let pretty = made(&app, cx, ConvertKind::JsonPretty).expect("the JSON converts");
    assert!(!std::sync::Arc::ptr_eq(&first, &pretty) && pretty.contains('\n'));
    view_as_select(&app, cx, 1, 3);
    assert!(made(&app, cx, ConvertKind::JsonPretty).is_none(), "a cell it does not apply to has no preview");
    view_as_select(&app, cx, 0, 3);
    assert_eq!(&*made(&app, cx, ConvertKind::JsonCompact).expect("back"), VIEW_AS_JSON);
}

#[gpui::test]
fn a_base64_image_is_viewed_as_the_picture_in_the_binary_view(cx: &mut TestAppContext) {
    use crate::cell_value::ConvertKind;
    let (app, cx, _tab_id) = view_as_app(cx);
    view_as_select(&app, cx, 0, 2);
    app.read_with(cx, |this, _| {
        let detail = this.selected_cell_detail(this.active_id()).expect("a selected cell");
        assert!(detail.convert_options.contains(&ConvertKind::Base64ToImage));
    });
    assert!(cx.debug_bounds("cell-detail-binary-image").is_none());
    app.update(cx, |this, cx| {
        this.av_mut().detail_ui.convert.insert(2, ConvertKind::Base64ToImage);
        cx.notify();
    });
    view_as_settle(cx);
    assert!(cx.debug_bounds("cell-detail-binary-image").is_some(), "the picture is drawn by the binary view");
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_some(), "with what the image is under it");
    // The picture is made once for the selection, not on every frame.
    app.read_with(cx, |this, _| assert!(this.av().detail_ui.converted_image.borrow().is_some()));
    // A cell that holds no image shows its text.
    view_as_select(&app, cx, 1, 2);
    assert!(cx.debug_bounds("cell-detail-binary-image").is_none());
}

#[gpui::test]
fn copy_as_converted_copies_each_selected_value_converted(cx: &mut TestAppContext) {
    use crate::cell_value::ConvertKind;
    let (app, cx, tab_id) = view_as_app(cx);
    app.update(cx, |this, _| {
        let mut selection = this.av().grid_ui.selection.borrow_mut();
        selection.select(CellPosition { row: 0, column: 0 });
        selection.extend_to(CellPosition { row: 2, column: 0 });
    });
    app.update(cx, |this, cx| {
        // Offered for the cell the menu opened on.
        this.av_mut().grid_ui.context_cell = Some(CellPosition { row: 0, column: 0 });
        let options = this.converted_copy_options(tab_id);
        assert!(options.contains(&ConvertKind::UnixTimestamp) && options.contains(&ConvertKind::RadixHex));
        assert!(!options.iter().any(|kind| kind.is_image()));
        let text = this.converted_copy_text(tab_id, ConvertKind::RadixHex).unwrap();
        assert_eq!(text, "0x197ed53c567\n0x197ed53c6a0\nplain", "{text}");
        // The date-time is written in the zone the grid shows date-times in.
        let text = this.converted_copy_text(tab_id, ConvertKind::UnixTimestamp).unwrap();
        assert!(text.starts_with("2025-07-09 10:56:19") || text.starts_with("2025-07-09T10:56:19"), "{text}");
        assert!(text.ends_with("\nplain"), "{text}");
        this.copy_converted_to_clipboard(tab_id, ConvertKind::RadixHex, cx);
    });
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
        Some("0x197ed53c567\n0x197ed53c6a0\nplain")
    );
    // Nothing is offered for a cell no conversion applies to.
    app.update(cx, |this, _| {
        this.av_mut().grid_ui.context_cell = Some(CellPosition { row: 2, column: 1 });
        assert!(this.converted_copy_options(tab_id).is_empty());
    });
}

#[gpui::test]
fn json_pretty_is_not_offered_while_the_viewer_shows_it_and_the_viewer_keeps_its_room(cx: &mut TestAppContext) {
    use crate::cell_value::{ConvertKind, ValueMode};
    let (app, cx, _tab_id) = view_as_app(cx);
    view_as_select(&app, cx, 0, 3);
    assert!(cx.debug_bounds("cell-detail-json-value").is_some(), "the viewer shows the formatted JSON");
    // Formatted JSON is on screen: "JSON pretty" would repeat it, so a choice of it shows nothing more.
    app.update(cx, |this, cx| {
        this.av_mut().detail_ui.convert.insert(3, ConvertKind::JsonPretty);
        cx.notify();
    });
    view_as_settle(cx);
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_none());
    // Raw shows the text as stored: now the pretty form is a conversion, and the viewer above it keeps room for its lines.
    app.update(cx, |this, cx| {
        this.av_mut().detail_ui.value_mode = ValueMode::Raw;
        cx.notify();
    });
    cx.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(520.0)));
    view_as_settle(cx);
    assert!(cx.debug_bounds("cell-detail-convert-preview").is_some());
    let viewer = cx.debug_bounds("cell-detail-json-value").expect("the viewer");
    assert!(f32::from(viewer.size.height) >= 150.0, "the viewer keeps room for its lines: {:?}", viewer.size);
}
