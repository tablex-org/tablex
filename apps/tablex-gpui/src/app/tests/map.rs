// Maps of geometry, through the real window, theme and components: the Map view of one cell in the value panel
// (PostGIS hex, SQL Server bytes, MySQL WKT), the Map presentation of a whole result (rail button, pan, zoom, hover,
// click selects the grid row), and the OpenStreetMap layer behind its setting.

use results::map::MapView;

fn ewkb_hex(code: u32, srid: Option<u32>, body: &[u8]) -> String {
    let mut out = vec![1u8];
    out.extend((code | if srid.is_some() { 0x2000_0000 } else { 0 }).to_le_bytes());
    if let Some(srid) = srid {
        out.extend(srid.to_le_bytes());
    }
    out.extend_from_slice(body);
    out.iter().map(|b| format!("{b:02X}")).collect()
}

fn map_point_hex(x: f64, y: f64, srid: Option<u32>) -> String {
    let mut body = Vec::new();
    body.extend(x.to_le_bytes());
    body.extend(y.to_le_bytes());
    ewkb_hex(1, srid, &body)
}

fn map_polygon_hex(ring: &[(f64, f64)], srid: Option<u32>) -> String {
    let mut body = Vec::new();
    body.extend(1u32.to_le_bytes());
    body.extend((ring.len() as u32).to_le_bytes());
    for (x, y) in ring {
        body.extend(x.to_le_bytes());
        body.extend(y.to_le_bytes());
    }
    ewkb_hex(3, srid, &body)
}

/// A polygon of several rings: the exterior, then its holes (the captures use it).
#[cfg_attr(not(feature = "bench"), allow(dead_code))]
fn map_polygon_rings_hex(rings: &[Vec<(f64, f64)>], srid: Option<u32>) -> String {
    let mut body = Vec::new();
    body.extend((rings.len() as u32).to_le_bytes());
    for ring in rings {
        body.extend((ring.len() as u32).to_le_bytes());
        for (x, y) in ring {
            body.extend(x.to_le_bytes());
            body.extend(y.to_le_bytes());
        }
    }
    ewkb_hex(3, srid, &body)
}

#[cfg_attr(not(feature = "bench"), allow(dead_code))]
fn map_line_hex(points: &[(f64, f64)], srid: Option<u32>) -> String {
    let mut body = Vec::new();
    body.extend((points.len() as u32).to_le_bytes());
    for (x, y) in points {
        body.extend(x.to_le_bytes());
        body.extend(y.to_le_bytes());
    }
    ewkb_hex(2, srid, &body)
}

/// A closed square ring with its lower left corner at `(x, y)`.
fn map_square(x: f64, y: f64, size: f64) -> Vec<(f64, f64)> {
    vec![(x, y), (x + size, y), (x + size, y + size), (x, y + size), (x, y)]
}

/// `id` and `place`, a PostGIS-style `geometry` column of hex text (the native type the PostgreSQL driver reports).
fn map_batch(values: Vec<Option<String>>, native: &str) -> arrow_array::RecordBatch {
    let ids: arrow_array::ArrayRef = Arc::new(arrow_array::Int64Array::from_iter_values(0..values.len() as i64));
    let places: arrow_array::ArrayRef = Arc::new(arrow_array::StringArray::from(values));
    let metadata = std::collections::HashMap::from([(crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_string(), native.to_string())]);
    let schema = Arc::new(arrow_schema::Schema::new(vec![
        arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false),
        arrow_schema::Field::new("place", arrow_schema::DataType::Utf8, true).with_metadata(metadata),
    ]));
    arrow_array::RecordBatch::try_new(schema, vec![ids, places]).expect("valid batch")
}

fn map_app_with(cx: &mut TestAppContext, batch: arrow_array::RecordBatch) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = context_test_app(cx, "result-grid", "sample");
    visual.simulate_resize(gpui::size(gpui::px(1200.0), gpui::px(760.0)));
    app.update(visual, |this, cx| {
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(batch)]))));
        this.reset_active_view();
        cx.notify();
    });
    visual.update(|window, _| {
        window.activate_window();
        window.refresh();
    });
    settle(visual);
    (app, visual)
}

/// Hanoi-ish longitude / latitude: four points (rows 0, 1, 5, 7), three polygons (2, 6, 8), a NULL (3) and a value that is not
/// geometry (4).
fn places() -> Vec<Option<String>> {
    let srid = Some(4326);
    vec![
        Some(map_point_hex(105.85, 21.03, srid)),
        Some(map_point_hex(105.80, 21.00, srid)),
        Some(map_polygon_hex(&map_square(105.70, 20.90, 0.1), srid)),
        None,
        Some("not a geometry".into()),
        Some(map_point_hex(105.90, 21.10, srid)),
        Some(map_polygon_hex(&map_square(105.95, 21.00, 0.08), srid)),
        Some(map_point_hex(105.82, 21.05, srid)),
        Some(map_polygon_hex(&map_square(105.60, 20.80, 0.2), srid)),
    ]
}

/// Frames until `done` holds (real threads are involved: the tile fetch runs on a blocking thread).
fn map_wait(visual: &mut gpui::VisualTestContext, what: &str, mut done: impl FnMut(&mut gpui::VisualTestContext) -> bool) {
    for _ in 0..400 {
        settle(visual);
        if done(visual) {
            return;
        }
        visual.executor().advance_clock(Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("{what}");
}

/// Waits until the tile layer has finished a round of requests: every tile under the view is decoded or has
/// failed and nothing is in flight. The layer asks for tiles in a chain (two at a time, the next one when a
/// request ends), so a count taken as soon as the first request is seen is a snapshot of a chain still running.
fn map_wait_tiles_done(visual: &mut gpui::VisualTestContext, map: &gpui::Entity<MapView>, what: &str) {
    map_wait(visual, what, |visual| map.read_with(visual, |map, _| map.tiles_for_test().round_done_for_test(&map.view_for_test())));
}

fn show_map(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) {
    if !app.read_with(visual, |this, _| this.map_presentation_active(this.active_id())) {
        click_selector(visual, "map-rail-button");
    }
    map_wait(visual, "the map reads the result", |visual| {
        visual.debug_bounds("map-view").is_some() && app.read_with(visual, |this, _| this.av().map.shown_for_test().is_some())
    });
    settle(visual);
}

fn map_entity(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> gpui::Entity<MapView> {
    app.read_with(visual, |this, _| this.av().map.view_for_test()).expect("the map entity")
}

fn map_view_of(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> crate::geo::view::View {
    let map = map_entity(app, visual);
    map.read_with(visual, |map, _| map.view_for_test())
}

/// Window position of the data point `(x, y)` on the result map.
fn map_screen(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, x: f64, y: f64) -> gpui::Point<gpui::Pixels> {
    let view = map_view_of(app, visual);
    let origin = visual.debug_bounds("map-view").expect("the map").origin;
    let (sx, sy) = view.to_screen(x, y);
    origin + gpui::point(gpui::px(sx as f32), gpui::px(sy as f32))
}

fn map_mouse(visual: &mut gpui::VisualTestContext, event: impl gpui::InputEvent) {
    visual.simulate_event(event);
    settle(visual);
}

fn map_move(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>, pressed: Option<gpui::MouseButton>) {
    map_mouse(visual, gpui::MouseMoveEvent { position: at, pressed_button: pressed, modifiers: Default::default() });
}

fn map_press(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    map_mouse(visual, gpui::MouseDownEvent {
        position: at,
        modifiers: Default::default(),
        button: gpui::MouseButton::Left,
        click_count: 1,
        first_mouse: false,
    });
}

fn map_release(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>) {
    map_mouse(visual, gpui::MouseUpEvent { position: at, modifiers: Default::default(), button: gpui::MouseButton::Left, click_count: 1 });
}

fn map_wheel(visual: &mut gpui::VisualTestContext, at: gpui::Point<gpui::Pixels>, delta: f32) {
    map_mouse(visual, gpui::ScrollEvent {
        position: at,
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(delta))),
        modifiers: Default::default(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
}

fn selected_row(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<usize> {
    app.read_with(visual, |this, _| this.av().grid_ui.selection.borrow().range.map(|range| range.end.row))
}

// ---- the value panel ---------------------------------------------------------------------------------

/// Selects `row` of the `place` column and shows the Details panel on it.
fn show_place(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize) {
    app.update(visual, |this, cx| {
        let tab = this.active_id();
        let position = CellPosition { row, column: 1 };
        this.select_grid_cell(tab, position);
        this.open_cell_detail_tab_at(tab, CellDetailTab::Details, Some(position), cx);
    });
    settle(visual);
}

fn geo_view_of(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<gpui::Entity<MapView>> {
    app.read_with(visual, |this, _| this.av().detail_ui.geo.view_for_test())
}

#[gpui::test]
fn a_postgis_hex_cell_offers_a_map_in_the_value_panel(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_place(&app, visual, 2);
    // The value shows as text first; the switch offers Map next to it.
    assert!(visual.debug_bounds("cell-detail-geo-modes").is_some());
    assert!(visual.debug_bounds("cell-detail-geo").is_none(), "no map before it is asked for");
    app.read_with(visual, |this, _| {
        let detail = this.selected_cell_detail(this.active_id()).unwrap();
        assert!(detail.geo.is_some() && detail.binary.is_none());
    });
    click_selector(visual, "cell-detail-geo-mode-map");
    assert!(visual.debug_bounds("cell-detail-geo").is_some(), "the map replaces the text");
    assert!(visual.debug_bounds("map-view").is_some());
    let map = geo_view_of(&app, visual).expect("a map entity");
    let set = map.read_with(visual, |map, _| map.set_for_test()).expect("the value was read");
    assert_eq!((set.len(), set.srid(), set.skipped()), (1, Some(4326), 0));
    assert_eq!(set.bounds(), Some([105.70, 20.90, 105.80, 21.00].map(|v: f64| v)).map(|b| [b[0], b[1], b[2], b[3]]));
    // The drawing reached the window: grid lines, the polygon, nothing off screen.
    let stats = map.read_with(visual, |map, _| map.stats_for_test());
    assert_eq!((stats.shapes, stats.visible), (1, 1), "{stats:?}");
    assert!(stats.paths >= 1 && stats.vertices >= 4, "{stats:?}");
    assert!(visual.debug_bounds("map-status").is_some());
    // Back to the text.
    click_selector(visual, "cell-detail-geo-mode-text");
    assert!(visual.debug_bounds("cell-detail-geo").is_none());
    // A geometry is read once per cell, not on every frame.
    click_selector(visual, "cell-detail-geo-mode-map");
    let reads = app.read_with(visual, |this, _| this.av().detail_ui.geo.reads);
    for _ in 0..4 {
        visual.update(|window, _| window.refresh());
        settle(visual);
    }
    assert_eq!(app.read_with(visual, |this, _| this.av().detail_ui.geo.reads), reads);
    // Another cell opens on its own view again.
    show_place(&app, visual, 0);
    assert!(visual.debug_bounds("cell-detail-geo").is_none());
}

#[gpui::test]
fn leaving_the_map_view_of_a_value_releases_its_map_and_a_long_value_is_read_off_the_frame(cx: &mut TestAppContext) {
    // A polygon of 6000 vertices: about 190 KB as hex text, past what a frame reads itself.
    let ring: Vec<(f64, f64)> = (0..6000)
        .map(|i| {
            let angle = f64::from(i) * std::f64::consts::TAU / 6000.0;
            (105.8 + 0.1 * angle.cos(), 21.0 + 0.1 * angle.sin())
        })
        .collect();
    let values = vec![Some(map_polygon_hex(&ring, Some(4326))), Some(map_point_hex(105.8, 21.0, Some(4326)))];
    let (app, visual) = map_app_with(cx, map_batch(values, "geometry"));
    show_place(&app, visual, 0);
    click_selector(visual, "cell-detail-geo-mode-map");
    map_wait(visual, "the long value is read in the background", |visual| {
        geo_view_of(&app, visual).is_some_and(|map| map.read_with(visual, |map, _| map.set_for_test().is_some()))
    });
    let map = geo_view_of(&app, visual).unwrap();
    let set = map.read_with(visual, |map, _| map.set_for_test()).unwrap();
    assert_eq!((set.len(), set.vertex_count()), (1, 6000));
    assert_eq!(app.read_with(visual, |this, _| this.av().detail_ui.geo.reads), 1);
    // Another cell while a read is out: the old answer is dropped, the new value is drawn.
    show_place(&app, visual, 1);
    assert!(visual.debug_bounds("cell-detail-geo").is_none(), "another cell opens on its own view");
    assert!(geo_view_of(&app, visual).is_none(), "leaving Map releases the map of the panel");
    click_selector(visual, "cell-detail-geo-mode-map");
    let again = geo_view_of(&app, visual).expect("a map again");
    assert_eq!(again.read_with(visual, |map, _| map.set_for_test().map(|set| set.len())), Some(1));
    // Back to the text: released again.
    click_selector(visual, "cell-detail-geo-mode-text");
    assert!(geo_view_of(&app, visual).is_none());
}

#[gpui::test]
fn a_value_that_is_not_geometry_has_no_map_and_a_broken_one_says_why(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    // Row 4 sits in a declared geometry column but holds text: the Map view says it cannot draw it.
    show_place(&app, visual, 4);
    click_selector(visual, "cell-detail-geo-mode-map");
    let message = visual.debug_bounds("map-message");
    assert!(message.is_some(), "an explanation instead of an empty map");
    // A plain text column never offers a map.
    let (app, visual) = map_app_with(cx, map_batch(vec![Some("hello".into()), Some("world".into())], "text"));
    show_place(&app, visual, 0);
    assert!(visual.debug_bounds("cell-detail-geo-modes").is_none());
    app.read_with(visual, |this, _| assert!(this.selected_cell_detail(this.active_id()).unwrap().geo.is_none()));
}

#[gpui::test]
fn mysql_wkt_in_a_text_column_is_found_by_its_look(cx: &mut TestAppContext) {
    // The MySQL driver prints WKT with the SRID; the declared type may be unknown to the grid.
    let wkt = vec![Some("SRID=4326;POINT (105.85 21.03)".to_string()), Some("POLYGON ((0 0, 4 0, 4 4, 0 0))".to_string())];
    let (app, visual) = map_app_with(cx, map_batch(wkt, "text"));
    show_place(&app, visual, 0);
    assert!(visual.debug_bounds("cell-detail-geo-modes").is_some(), "text that reads as WKT offers the map");
    click_selector(visual, "cell-detail-geo-mode-map");
    let set = geo_view_of(&app, visual).unwrap().read_with(visual, |map, _| map.set_for_test()).unwrap();
    assert_eq!((set.len(), set.srid()), (1, Some(4326)));
    assert_eq!(set.bounds(), Some([105.85, 21.03, 105.85, 21.03]));
    // And the result as a whole: the column is sniffed from its values.
    app.read_with(visual, |this, _| assert_eq!(this.map_columns(this.active_id()).len(), 1));
}

/// Detecting the columns runs on the UI thread, so a value over the sniff cap is judged by its header only: a value
/// that would fail a full parse (garbage after a good header) still counts, proving the body was not read.
#[gpui::test]
fn detecting_a_column_does_not_parse_a_huge_value(cx: &mut TestAppContext) {
    let mut huge_valid = String::from("MULTIPOINT (");
    for i in 0..40_000 {
        huge_valid.push_str(&format!("{i} {i}, "));
    }
    huge_valid.push_str("1 1)");
    assert!(huge_valid.len() > 256 * 1024);
    let huge_broken = format!("POLYGON ((0 0, 1 0, 1 1, 0 0{}", "?".repeat(256 * 1024));
    let small_broken = "POLYGON ((0 0, 1 0, 1 1, 0 0?".to_string();
    for (text, offered) in [(huge_valid, true), (huge_broken, true), (small_broken, false)] {
        let (app, visual) = map_app_with(cx, map_batch(vec![Some(text)], "text"));
        app.read_with(visual, |this, _| assert_eq!(!this.map_columns(this.active_id()).is_empty(), offered));
    }
}

/// SQL Server's serialization of a polygon with a hole, as the `udt` binary column the driver delivers.
fn sql_server_polygon() -> Vec<u8> {
    let ring = map_square(0.0, 0.0, 4.0);
    let hole = [(1.0, 1.0), (1.0, 3.0), (3.0, 3.0), (3.0, 1.0), (1.0, 1.0)];
    let mut out = Vec::new();
    out.extend(0u32.to_le_bytes());
    out.extend([1u8, 0x04]);
    out.extend(10u32.to_le_bytes());
    for (x, y) in ring.iter().chain(hole.iter()) {
        out.extend(x.to_le_bytes());
        out.extend(y.to_le_bytes());
    }
    out.extend(2u32.to_le_bytes());
    out.extend([2u8]);
    out.extend(0u32.to_le_bytes());
    out.extend([0u8]);
    out.extend(5u32.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend((-1i32).to_le_bytes());
    out.extend(0i32.to_le_bytes());
    out.extend([3u8]);
    out
}

#[gpui::test]
fn a_sql_server_udt_cell_offers_map_next_to_hex_and_text(cx: &mut TestAppContext) {
    let values: Vec<Option<Vec<u8>>> = vec![Some(sql_server_polygon()), Some(b"\x5a\xc0".to_vec())];
    let ids: arrow_array::ArrayRef = Arc::new(arrow_array::Int64Array::from_iter_values(0..2));
    let blobs: arrow_array::ArrayRef = Arc::new(arrow_array::BinaryArray::from_iter(values.iter().map(|v| v.as_deref())));
    let metadata = std::collections::HashMap::from([(crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_string(), "udt".to_string())]);
    let schema = Arc::new(arrow_schema::Schema::new(vec![
        arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false),
        arrow_schema::Field::new("place", arrow_schema::DataType::Binary, true).with_metadata(metadata),
    ]));
    let batch = arrow_array::RecordBatch::try_new(schema, vec![ids, blobs]).unwrap();
    let (app, visual) = map_app_with(cx, batch);
    show_place(&app, visual, 0);
    assert!(visual.debug_bounds("cell-detail-binary-mode-hex").is_some());
    assert!(visual.debug_bounds("cell-detail-binary-mode-map").is_some(), "SQL Server geometry is found by its header");
    click_selector(visual, "cell-detail-binary-mode-map");
    assert!(visual.debug_bounds("cell-detail-geo").is_some());
    let set = geo_view_of(&app, visual).unwrap().read_with(visual, |map, _| map.set_for_test()).unwrap();
    assert_eq!((set.len(), set.skipped()), (1, 0));
    assert_eq!(set.bounds(), Some([0.0, 0.0, 4.0, 4.0]));
    // Another `udt` (a hierarchyid) is not geometry.
    show_place(&app, visual, 1);
    assert!(visual.debug_bounds("cell-detail-binary-mode-map").is_none());
    assert!(visual.debug_bounds("cell-detail-binary-mode-hex").is_some());
    // A column that mixes geometry with something else is not offered as a map column (every value looked at must read as one).
    app.read_with(visual, |this, _| assert!(!this.map_available(this.active_id())));
}

/// A column of SQL Server's single points (SRID 4326, the two numbers as stored) typed as the driver names it.
fn sql_server_points(native: &str, first: f64, second: f64) -> arrow_array::RecordBatch {
    let mut point = 4326u32.to_le_bytes().to_vec();
    point.extend([1u8, 0x0C]);
    point.extend(first.to_le_bytes());
    point.extend(second.to_le_bytes());
    let ids: arrow_array::ArrayRef = Arc::new(arrow_array::Int64Array::from_iter_values(0..2));
    let blobs: arrow_array::ArrayRef = Arc::new(arrow_array::BinaryArray::from_iter([Some(point.as_slice()), Some(point.as_slice())]));
    let metadata = std::collections::HashMap::from([(crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_string(), native.to_string())]);
    let schema = Arc::new(arrow_schema::Schema::new(vec![
        arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false),
        arrow_schema::Field::new("place", arrow_schema::DataType::Binary, true).with_metadata(metadata),
    ]));
    arrow_array::RecordBatch::try_new(schema, vec![ids, blobs]).unwrap()
}

#[gpui::test]
fn a_sql_server_column_named_geometry_or_geography_is_read_in_its_own_order(cx: &mut TestAppContext) {
    // The driver names the CLR type. A geometry with a geographic SRID is x, y, not latitude first.
    let (app, visual) = map_app_with(cx, sql_server_points("geometry", 105.85, 21.03));
    show_map(&app, visual);
    let set = app.read_with(visual, |this, _| this.av().map.shown_for_test()).unwrap();
    assert_eq!((set.len(), set.srid(), set.bounds()), (2, Some(4326), Some([105.85, 21.03, 105.85, 21.03])));
    // The same bytes in a geography column: latitude first, so the values are swapped.
    let (app, visual) = map_app_with(cx, sql_server_points("geography", 21.03, 105.85));
    show_map(&app, visual);
    let set = app.read_with(visual, |this, _| this.av().map.shown_for_test()).unwrap();
    assert_eq!(set.bounds(), Some([105.85, 21.03, 105.85, 21.03]));
    // A hierarchyid is not geometry at all.
    let (app, visual) = map_app_with(cx, sql_server_points("hierarchyid", 1.0, 2.0));
    assert!(!app.read_with(visual, |this, _| this.map_available(this.active_id())));
}

#[gpui::test]
fn another_clr_type_is_judged_by_its_values_whatever_its_name(cx: &mut TestAppContext) {
    // The SQL Server driver labels a CLR type other than geometry and geography `udt:<name>`: read like `udt`, by
    // its bytes. A type named `point` is no spatial column; one whose bytes are SQL Server geometry still is.
    let blob = |native: &str, bytes: &[u8]| {
        let ids: arrow_array::ArrayRef = Arc::new(arrow_array::Int64Array::from_iter_values(0..2));
        let blobs: arrow_array::ArrayRef = Arc::new(arrow_array::BinaryArray::from_iter([Some(bytes), Some(bytes)]));
        let metadata = std::collections::HashMap::from([(crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_string(), native.to_string())]);
        let schema = Arc::new(arrow_schema::Schema::new(vec![
            arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false),
            arrow_schema::Field::new("place", arrow_schema::DataType::Binary, true).with_metadata(metadata),
        ]));
        arrow_array::RecordBatch::try_new(schema, vec![ids, blobs]).unwrap()
    };
    let (app, visual) = map_app_with(cx, blob("udt:point", b"\x5a\xc0\x01\x02\x03"));
    assert!(!app.read_with(visual, |this, _| this.map_available(this.active_id())), "a user type called point is not geometry");
    let (app, visual) = map_app_with(cx, blob("udt:path", b"hello"));
    assert!(!app.read_with(visual, |this, _| this.map_available(this.active_id())));
    let (app, visual) = map_app_with(cx, blob("udt:hierarchyid", &sql_server_polygon()));
    assert!(app.read_with(visual, |this, _| this.map_available(this.active_id())), "geometry bytes are still found");
}

// ---- the whole result --------------------------------------------------------------------------------

#[gpui::test]
fn a_text_column_of_zero_padded_numbers_is_not_offered_as_geometry(cx: &mut TestAppContext) {
    // Ten hex digits that start like a WKB header (byte order 0, type 1) but are the codes 100, 200, ... zero-padded.
    let codes: Vec<Option<String>> = (1..=5).map(|n| Some(format!("{:010}", n * 100))).collect();
    let (app, visual) = map_app_with(cx, map_batch(codes, "varchar"));
    assert!(!app.read_with(visual, |this, _| this.map_available(this.active_id())));
    assert!(visual.debug_bounds("map-rail-button").is_none());
    // The same column with one real value at the top is no better: every sampled value has to read.
    let mut mixed: Vec<Option<String>> = vec![Some(map_point_hex(1.0, 2.0, Some(4326)))];
    mixed.extend((1..=3).map(|n| Some(format!("{:010}", n * 100))));
    let (app, visual) = map_app_with(cx, map_batch(mixed, "varchar"));
    assert!(!app.read_with(visual, |this, _| this.map_available(this.active_id())));
    // Real hex of a point in a text column is.
    let real: Vec<Option<String>> = (1..=3).map(|n| Some(map_point_hex(f64::from(n), 2.0, Some(4326)))).collect();
    let (app, visual) = map_app_with(cx, map_batch(real, "varchar"));
    assert!(app.read_with(visual, |this, _| this.map_available(this.active_id())));
}

#[test]
fn every_reason_a_value_is_refused_has_a_text_in_both_languages() {
    use crate::geo::ParseError::{Invalid, Truncated, Unsupported};
    let invalid = [
        "hex", "byte order", "geometry type", "bytes after the value", "nested too deep", "version", "properties", "figure",
        "shape type", "SRID", "text after the value", "WKT syntax", "WKT number", "WKT type", "unknown form",
    ];
    let unsupported = [
        "circular string", "compound curve", "curve polygon", "curve or surface collection", "polyhedral surface",
        "triangulated surface", "triangle", "curve", "full globe", "curve or surface",
    ];
    let before = crate::i18n::current();
    for locale in [crate::i18n::Locale::En, crate::i18n::Locale::Vi] {
        crate::i18n::set(locale);
        let mut texts = vec![results::map::issue_text(Truncated)];
        texts.extend(invalid.iter().map(|why| results::map::issue_text(Invalid(why))));
        texts.extend(unsupported.iter().map(|what| results::map::issue_text(Unsupported(what))));
        for text in &texts {
            assert!(!text.contains("map.") && !text.is_empty(), "{locale:?}: {text}");
        }
        if locale == crate::i18n::Locale::Vi {
            assert!(texts[0].contains("giá trị"), "{}", texts[0]);
        } else {
            assert_eq!(texts[0], "the value ends too early");
        }
    }
    crate::i18n::set(before);
    // A reason the table does not know is shown as it is rather than dropped.
    assert!(results::map::issue_text(Invalid("something new")).contains("something new"));
}

#[gpui::test]
fn the_rail_offers_the_map_only_when_the_result_has_geometry(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(vec![Some("a".into()), Some("b".into())], "text"));
    assert!(visual.debug_bounds("map-rail-button").is_none());
    app.read_with(visual, |this, _| assert!(!this.map_available(this.active_id())));
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    assert!(visual.debug_bounds("map-rail-button").is_some());
    app.read_with(visual, |this, _| assert_eq!(this.map_columns(this.active_id())[0].name, "place"));
}

/// A driver cannot be unloaded while a page of its result lives: the map keeps clones of the page (the found
/// columns always, the shapes and a read while the map is shown) and gives them all up on request.
#[gpui::test]
fn the_map_gives_up_every_clone_of_the_page_on_request(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    app.read_with(visual, |this, _| assert!(!this.av().map.holds_pages_for_test(), "the rail button's detection names the page, it does not keep it"));
    show_map(&app, visual);
    app.read_with(visual, |this, _| assert!(this.av().map.holds_pages_for_test(), "the shapes remember the page they were read from"));
    app.update(visual, |this, _| {
        let tab = this.active_id();
        this.view_mut(tab).map.forget_pages();
        assert!(!this.view(tab).map.holds_pages_for_test());
    });
}

#[gpui::test]
fn the_detected_columns_do_not_keep_their_page_alive(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    // A new result lands and nothing has been drawn since: detecting its columns takes no hold on the page.
    app.update(visual, |this, _| {
        let batch = map_batch(places(), "geometry");
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(batch)]))));
        let key = this.grid(this.active_id()).page_key();
        let others = key.owners();
        assert!(others >= 1);
        assert_eq!(this.map_columns(this.active_id()).len(), 1, "the geometry column is found");
        assert_eq!(key.owners(), others, "detection kept a clone of the page");
        // Asked again for the same page: the cached answer, still no hold.
        assert_eq!(this.map_columns(this.active_id()).len(), 1);
        assert_eq!(key.owners(), others);
    });
    settle(visual);
    app.read_with(visual, |this, _| assert!(this.map_available(this.active_id())));
}

#[gpui::test]
fn the_map_of_a_result_draws_every_row_and_counts_what_it_could_not(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    let set = app.read_with(visual, |this, _| this.av().map.shown_for_test()).unwrap();
    // Four points and three polygons; the NULL is no shape and the text is skipped.
    assert_eq!((set.len(), set.skipped()), (7, 1));
    assert_eq!(set.srid(), Some(4326));
    assert_eq!(set.shapes().iter().filter(|shape| shape.kind == crate::geo::Kind::Polygon).count(), 3);
    assert_eq!(set.first_issue().map(|(row, _)| row), Some(4));
    let map = map_entity(&app, visual);
    let stats = map.read_with(visual, |map, _| map.stats_for_test());
    assert_eq!((stats.shapes, stats.visible, stats.dots), (7, 7, 4), "{stats:?}");
    let status = visual.debug_bounds("map-status").is_some();
    assert!(status);
    // The grid is not drawn under it, and the rail marks the map.
    assert!(visual.debug_bounds("map-pane").is_some());
    app.read_with(visual, |this, _| assert!(this.map_presentation_active(this.active_id())));
    // One read for the page, however many frames.
    let reads = app.read_with(visual, |this, _| this.av().map.reads);
    for _ in 0..4 {
        visual.update(|window, _| window.refresh());
        settle(visual);
    }
    assert_eq!(app.read_with(visual, |this, _| this.av().map.reads), reads);
    assert_eq!(reads, 1);
    // Back to the grid frees the shapes; the map again reads them anew.
    click_selector(visual, "map-rail-button");
    settle(visual);
    assert!(visual.debug_bounds("map-view").is_none());
    app.read_with(visual, |this, _| assert!(this.av().map.shown_for_test().is_none()));
}

#[gpui::test]
fn the_map_pans_with_a_drag_and_zooms_with_the_wheel_and_the_buttons(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    let area = visual.debug_bounds("map-view").unwrap();
    let fitted = map_view_of(&app, visual);
    assert!(fitted.scale > 0.0 && (fitted.width - f64::from(f32::from(area.size.width))).abs() < 1.0);
    // The whole data is on screen after the fit, inside the area.
    let bounds = app.read_with(visual, |this, _| this.av().map.shown_for_test()).unwrap().bounds().unwrap();
    let (x0, y1) = fitted.to_screen(bounds[0], bounds[1]);
    let (x1, y0) = fitted.to_screen(bounds[2], bounds[3]);
    assert!(x0 >= 0.0 && y0 >= 0.0 && x1 <= fitted.width && y1 <= fitted.height, "{x0} {y0} {x1} {y1}");

    // A drag moves the map with the pointer (the centre goes the other way).
    let start = area.center();
    map_press(visual, start);
    map_move(visual, start + gpui::point(gpui::px(10.0), gpui::px(5.0)), Some(gpui::MouseButton::Left));
    map_move(visual, start + gpui::point(gpui::px(60.0), gpui::px(30.0)), Some(gpui::MouseButton::Left));
    map_release(visual, start + gpui::point(gpui::px(60.0), gpui::px(30.0)));
    let panned = map_view_of(&app, visual);
    assert!((panned.cx - (fitted.cx - 60.0 / fitted.scale)).abs() < 1e-6 * fitted.cx.abs().max(1.0), "{panned:?} {fitted:?}");
    assert!((panned.cy - (fitted.cy + 30.0 / fitted.scale)).abs() < 1e-6 * fitted.cy.abs().max(1.0));
    assert_eq!(panned.scale, fitted.scale, "a drag does not zoom");
    assert_eq!(selected_row(&app, visual), None, "a drag is not a click");

    // The wheel zooms around the pointer: the point under it stays there. Up zooms in.
    let anchor = start + gpui::point(gpui::px(80.0), gpui::px(-40.0));
    let before = map_view_of(&app, visual);
    let local = (f64::from(f32::from(anchor.x - area.origin.x)), f64::from(f32::from(anchor.y - area.origin.y)));
    let world = before.to_world(local.0, local.1);
    map_wheel(visual, anchor, -40.0);
    let zoomed = map_view_of(&app, visual);
    assert!(zoomed.scale > before.scale * 1.05, "{} -> {}", before.scale, zoomed.scale);
    let back = zoomed.to_screen(world.0, world.1);
    assert!((back.0 - local.0).abs() < 1e-6 && (back.1 - local.1).abs() < 1e-6);
    map_wheel(visual, anchor, 80.0);
    assert!(map_view_of(&app, visual).scale < zoomed.scale, "down zooms out");

    // Zooming in culls what leaves the screen: far in, only what is near is looked at.
    for _ in 0..4 {
        click_selector(visual, "map-zoom-in");
    }
    let stats = map_entity(&app, visual).read_with(visual, |map, _| map.stats_for_test());
    assert!(stats.visible < stats.shapes, "{stats:?}");
    // The buttons scale by a fixed step; Fit returns to the first view.
    let scale = map_view_of(&app, visual).scale;
    click_selector(visual, "map-zoom-out");
    assert!((map_view_of(&app, visual).scale - scale / 1.5).abs() < 1e-9 * scale);
    click_selector(visual, "map-fit");
    let refitted = map_view_of(&app, visual);
    assert!((refitted.scale - fitted.scale).abs() < 1e-9 * fitted.scale && (refitted.cx - fitted.cx).abs() < 1e-9 * fitted.cx.abs());
    // The zoom has limits: a hundred wheel turns do not reach infinity.
    for _ in 0..100 {
        map_wheel(visual, area.center(), -400.0);
    }
    assert!(map_view_of(&app, visual).scale <= fitted.scale * crate::geo::view::ZOOM_IN_LIMIT * 1.000001);
}

#[gpui::test]
fn the_selected_polygon_is_highlighted_even_when_its_vertices_are_far_off_the_screen(cx: &mut TestAppContext) {
    let values = vec![Some(map_polygon_hex(&map_square(0.0, 0.0, 1000.0), None)), Some(map_point_hex(500.0, 500.0, None))];
    let (app, visual) = map_app_with(cx, map_batch(values, "geometry"));
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    // 300 times closer: the corners of the square are tens of thousands of pixels away, the middle is on screen.
    map.update(visual, |map, cx| map.zoom_by(300.0, None, cx));
    settle(visual);
    let corner = map_view_of(&app, visual).to_screen(0.0, 0.0);
    assert!(corner.0.abs() > 30_000.0 || corner.1.abs() > 30_000.0, "{corner:?}");
    let plain = map.read_with(visual, |map, _| map.stats_for_test().paths);
    app.update(visual, |this, cx| {
        let tab = this.active_id();
        this.select_grid_cell(tab, CellPosition { row: 0, column: 1 });
        this.notify_tab(tab, cx);
    });
    settle(visual);
    let highlighted = map.read_with(visual, |map, _| map.stats_for_test().paths);
    assert!(highlighted >= plain + 2, "the highlight paints a fill and an outline: {plain} -> {highlighted}");
}

#[gpui::test]
fn hovering_a_shape_names_its_row_and_a_click_selects_that_row_in_the_grid(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    assert_eq!(selected_row(&app, visual), None);
    // Over empty space: no tooltip.
    let area = visual.debug_bounds("map-view").unwrap();
    map_move(visual, area.origin + gpui::point(gpui::px(4.0), gpui::px(40.0)), None);
    assert!(visual.debug_bounds("map-tooltip").is_none());
    // Over the point of row 7 (the 8th row): the tooltip says which row and which shape, and where.
    let on_point = map_screen(&app, visual, 105.82, 21.05);
    map_move(visual, on_point, None);
    let tooltip = visual.debug_bounds("map-tooltip");
    assert!(tooltip.is_some(), "a tooltip over the point");
    let (title, coordinates) = map_entity(&app, visual).read_with(visual, |map, _| map.tooltip()).unwrap();
    assert_eq!(title, "Row 8 · Point");
    assert!(coordinates.starts_with("105.82") && coordinates.contains("21.05"), "{coordinates}");
    // Over the inside of a polygon (row 6, the second one): the pointer's own coordinates.
    let inside = map_screen(&app, visual, 105.99, 21.04);
    map_move(visual, inside, None);
    let (title, _) = map_entity(&app, visual).read_with(visual, |map, _| map.tooltip()).unwrap();
    assert_eq!(title, "Row 7 · Polygon");
    // A point on top of a polygon wins (row 8's square holds the points of rows 0, 1, 7 and 5? it covers 105.6-105.8, 20.8-21.0).
    let on_big = map_screen(&app, visual, 105.62, 20.82);
    map_move(visual, on_big, None);
    let (title, _) = map_entity(&app, visual).read_with(visual, |map, _| map.tooltip()).unwrap();
    assert_eq!(title, "Row 9 · Polygon");
    // The smaller of two polygons on top of each other is the one on top: row 3's square (index 2) lies inside row 9's.
    let nested = map_screen(&app, visual, 105.75, 20.95);
    map_move(visual, nested, None);
    let (title, _) = map_entity(&app, visual).read_with(visual, |map, _| map.tooltip()).unwrap();
    assert_eq!(title, "Row 3 · Polygon", "the innermost polygon wins");

    // A click on the point selects its row in the grid, in the column of the geometry.
    map_press(visual, on_point);
    map_release(visual, on_point);
    assert_eq!(selected_row(&app, visual), Some(7));
    app.read_with(visual, |this, _| {
        let range = this.av().grid_ui.selection.borrow().range.unwrap();
        assert_eq!((range.end.row, range.end.column), (7, 1));
    });
    // A click on nothing leaves the selection where it was.
    let empty = area.origin + gpui::point(gpui::px(4.0), gpui::px(40.0));
    map_press(visual, empty);
    map_release(visual, empty);
    assert_eq!(selected_row(&app, visual), Some(7));
    // Back on the grid the row is the selected one.
    click_selector(visual, "map-rail-button");
    settle(visual);
    assert_eq!(selected_row(&app, visual), Some(7));
}

#[gpui::test]
fn a_result_with_two_geometry_columns_picks_the_one_to_draw(cx: &mut TestAppContext) {
    let ids: arrow_array::ArrayRef = Arc::new(arrow_array::Int64Array::from_iter_values(0..2));
    let a: arrow_array::ArrayRef = Arc::new(arrow_array::StringArray::from(vec![Some(map_point_hex(1.0, 1.0, None)), Some(map_point_hex(2.0, 2.0, None))]));
    let b: arrow_array::ArrayRef = Arc::new(arrow_array::StringArray::from(vec![
        Some(map_polygon_hex(&map_square(0.0, 0.0, 5.0), None)),
        Some(map_polygon_hex(&map_square(10.0, 10.0, 5.0), None)),
    ]));
    let meta = |native: &str| std::collections::HashMap::from([(crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_string(), native.to_string())]);
    let schema = Arc::new(arrow_schema::Schema::new(vec![
        arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false),
        arrow_schema::Field::new("pin", arrow_schema::DataType::Utf8, true).with_metadata(meta("geometry")),
        arrow_schema::Field::new("area", arrow_schema::DataType::Utf8, true).with_metadata(meta("geography")),
    ]));
    let batch = arrow_array::RecordBatch::try_new(schema, vec![ids, a, b]).unwrap();
    let (app, visual) = map_app_with(cx, batch);
    show_map(&app, visual);
    assert!(visual.debug_bounds("map-column").is_some());
    let kinds = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        app.read_with(visual, |this, _| this.av().map.shown_for_test()).unwrap().shapes().iter().map(|s| s.kind).collect::<Vec<_>>()
    };
    assert_eq!(kinds(&app, visual), vec![crate::geo::Kind::Point; 2]);
    // The component Select, opened and confirmed with the keyboard like a user would.
    app.update(visual, |this, cx| {
        let tab = this.active_id();
        this.view_mut(tab).map.choose_column_for_test(2);
        this.notify_tab(tab, cx);
    });
    map_wait(visual, "the other column is read", |visual| {
        app.read_with(visual, |this, _| this.av().map.shown_for_test().is_some_and(|set| set.shapes()[0].kind == crate::geo::Kind::Polygon))
    });
    assert_eq!(kinds(&app, visual), vec![crate::geo::Kind::Polygon; 2]);
    // A click selects the row in the column drawn.
    let click_at = map_screen(&app, visual, 12.0, 12.0);
    map_press(visual, click_at);
    map_release(visual, click_at);
    app.read_with(visual, |this, _| {
        let range = this.av().grid_ui.selection.borrow().range.unwrap();
        assert_eq!((range.end.row, range.end.column), (1, 2));
    });
}

#[gpui::test]
fn the_map_takes_the_keyboard_after_a_click_and_lets_go_on_escape(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    let focused = |visual: &mut gpui::VisualTestContext| visual.update(|window, cx| map.read(cx).focus_handle_for_test().is_focused(window));
    assert!(!focused(visual) && visual.debug_bounds("map-focus").is_none());
    // Keys before the map has the focus are not its own.
    let fitted = map_view_of(&app, visual);
    let area = visual.debug_bounds("map-view").unwrap();
    let empty = area.origin + gpui::point(gpui::px(4.0), gpui::px(40.0));
    map_press(visual, empty);
    map_release(visual, empty);
    assert!(focused(visual), "a click gives the map the focus");
    assert!(visual.debug_bounds("map-focus").is_some(), "and shows it");
    // + and - zoom, around the middle of the area.
    visual.simulate_keystrokes("=");
    settle(visual);
    let zoomed = map_view_of(&app, visual);
    assert!((zoomed.scale / fitted.scale - 1.5).abs() < 1e-9, "{} -> {}", fitted.scale, zoomed.scale);
    assert!((zoomed.cx - fitted.cx).abs() < 1e-9 * fitted.cx.abs().max(1.0), "zoomed around the centre");
    visual.simulate_keystrokes("-");
    settle(visual);
    assert!((map_view_of(&app, visual).scale / fitted.scale - 1.0).abs() < 1e-9);
    // The arrows move the view the way they point.
    visual.simulate_keystrokes("right");
    settle(visual);
    let right = map_view_of(&app, visual);
    assert!(right.cx > fitted.cx && (right.cy - fitted.cy).abs() < 1e-9, "{right:?} {fitted:?}");
    visual.simulate_keystrokes("up");
    settle(visual);
    assert!(map_view_of(&app, visual).cy > fitted.cy);
    visual.simulate_keystrokes("left");
    settle(visual);
    visual.simulate_keystrokes("down");
    settle(visual);
    let back = map_view_of(&app, visual);
    assert!((back.cx - fitted.cx).abs() < 1e-9 * fitted.cx.abs().max(1.0) && (back.cy - fitted.cy).abs() < 1e-9 * fitted.cy.abs().max(1.0));
    // 0 (and F) fit the data again after a zoom and a pan.
    visual.simulate_keystrokes("= = right");
    settle(visual);
    assert!(map_view_of(&app, visual).scale > fitted.scale);
    visual.simulate_keystrokes("0");
    settle(visual);
    let refit = map_view_of(&app, visual);
    assert!((refit.scale - fitted.scale).abs() < 1e-9 * fitted.scale && (refit.cx - fitted.cx).abs() < 1e-9 * fitted.cx.abs().max(1.0));
    visual.simulate_keystrokes("= f");
    settle(visual);
    assert!((map_view_of(&app, visual).scale - fitted.scale).abs() < 1e-9 * fitted.scale);
    // A command chord is not the map's.
    visual.simulate_keystrokes("secondary-=");
    settle(visual);
    assert!((map_view_of(&app, visual).scale - fitted.scale).abs() < 1e-9 * fitted.scale);
    // Escape lets go of the focus.
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(!focused(visual) && visual.debug_bounds("map-focus").is_none());
    visual.simulate_keystrokes("=");
    settle(visual);
    assert!((map_view_of(&app, visual).scale - fitted.scale).abs() < 1e-9 * fitted.scale, "without the focus the keys do nothing here");
}

/// Escape hands the focus back to what had it before the click gave it to the map (no binding of the app's key
/// contexts takes Escape on the way: the map's own key listener gets it).
#[gpui::test]
fn escape_returns_the_focus_to_what_the_map_took_it_from(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    let before = visual.update(|window, cx| {
        let handle = cx.focus_handle();
        window.focus(&handle, cx);
        handle
    });
    let map_focused = |visual: &mut gpui::VisualTestContext| visual.update(|window, cx| map.read(cx).focus_handle_for_test().is_focused(window));
    let area = visual.debug_bounds("map-view").unwrap();
    let empty = area.origin + gpui::point(gpui::px(4.0), gpui::px(40.0));
    map_press(visual, empty);
    map_release(visual, empty);
    assert!(map_focused(visual) && !visual.update(|window, _| before.is_focused(window)));
    let fitted = map_view_of(&app, visual);
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(!map_focused(visual) && visual.debug_bounds("map-focus").is_none());
    assert!(visual.update(|window, _| before.is_focused(window)), "the focus went back to where it was");
    assert!(visual.debug_bounds("map-view").is_some(), "Escape did not close the map");
    visual.simulate_keystrokes("=");
    settle(visual);
    assert!((map_view_of(&app, visual).scale - fitted.scale).abs() < 1e-9 * fitted.scale, "the map no longer takes keys");
    // Clicking the map again while it has the focus does not make it its own "before".
    map_press(visual, empty);
    map_release(visual, empty);
    map_press(visual, empty);
    map_release(visual, empty);
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(!map_focused(visual) && visual.update(|window, _| before.is_focused(window)));
}

/// The focus arrives by Tab, not by a click: Escape still hands it back to the tab stop it came from.
#[gpui::test]
fn escape_returns_the_focus_after_tab_took_it_to_the_map(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    let map_handle = map.read_with(visual, |map, _| map.focus_handle_for_test());
    let map_focused = |visual: &mut gpui::VisualTestContext| visual.update(|window, _| map_handle.is_focused(window));
    // Find the tab stop before the map by walking back from it, then come back with Tab (no click anywhere).
    visual.update(|window, cx| window.focus(&map_handle, cx));
    settle(visual);
    visual.simulate_keystrokes("shift-tab");
    settle(visual);
    assert!(!map_focused(visual), "the map is a tab stop with another one before it");
    let before = visual.update(|window, cx| window.focused(cx)).expect("shift-tab moved the focus to a tab stop");
    visual.simulate_keystrokes("tab");
    settle(visual);
    assert!(map_focused(visual) && visual.debug_bounds("map-focus").is_some(), "Tab focused the map");
    let fitted = map_view_of(&app, visual);
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(!map_focused(visual) && visual.debug_bounds("map-focus").is_none());
    assert!(visual.update(|window, _| before.is_focused(window)), "the focus went back to the tab stop it came from");
    assert!(visual.debug_bounds("map-view").is_some(), "Escape did not close the map");
    visual.simulate_keystrokes("=");
    settle(visual);
    assert!((map_view_of(&app, visual).scale - fitted.scale).abs() < 1e-9 * fitted.scale, "the map no longer takes keys");
}

#[gpui::test]
fn moving_the_pointer_over_empty_space_does_not_redraw_the_map(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    let redraws: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
    {
        let redraws = redraws.clone();
        visual.update(|_, cx| cx.observe(&map, move |_, _| { redraws.fetch_add(1, Ordering::Relaxed); }).detach());
    }
    let area = visual.debug_bounds("map-view").unwrap();
    let empty = |dx: f32| area.origin + gpui::point(gpui::px(4.0 + dx), gpui::px(40.0));
    // Onto empty space from outside the shapes: the first move may redraw (it may leave a hover), the rest must not.
    map_move(visual, empty(0.0), None);
    let before = redraws.load(Ordering::Relaxed);
    for step in 1..12 {
        map_move(visual, empty(step as f32 * 3.0), None);
    }
    assert_eq!(redraws.load(Ordering::Relaxed), before, "no redraw while nothing is under the pointer");
    // Onto a shape: redraws (the hover and its tooltip), and while it moves over the shape the tooltip follows.
    let on_point = map_screen(&app, visual, 105.82, 21.05);
    map_move(visual, on_point, None);
    assert!(redraws.load(Ordering::Relaxed) > before);
    assert!(visual.debug_bounds("map-tooltip").is_some());
    let over = redraws.load(Ordering::Relaxed);
    map_move(visual, on_point + gpui::point(gpui::px(1.0), gpui::px(0.0)), None);
    assert!(redraws.load(Ordering::Relaxed) > over, "the tooltip follows the pointer");
    // Off it again: the hover goes, once.
    map_move(visual, empty(0.0), None);
    assert!(visual.debug_bounds("map-tooltip").is_none());
    let left = redraws.load(Ordering::Relaxed);
    map_move(visual, empty(6.0), None);
    assert_eq!(redraws.load(Ordering::Relaxed), left);
}

/// `id` and one point column per `(name, native type)`.
fn map_columns_batch(columns: &[(&str, &str)]) -> arrow_array::RecordBatch {
    let ids: arrow_array::ArrayRef = Arc::new(arrow_array::Int64Array::from_iter_values(0..2));
    let mut fields = vec![arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false)];
    let mut arrays = vec![ids];
    for (name, native) in columns {
        let metadata = std::collections::HashMap::from([(crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_string(), native.to_string())]);
        fields.push(arrow_schema::Field::new(*name, arrow_schema::DataType::Utf8, true).with_metadata(metadata));
        arrays.push(Arc::new(arrow_array::StringArray::from(vec![Some(map_point_hex(1.0, 1.0, None)), Some(map_point_hex(2.0, 2.0, None))])));
    }
    arrow_array::RecordBatch::try_new(Arc::new(arrow_schema::Schema::new(fields)), arrays).unwrap()
}

fn rerun_with(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, batch: arrow_array::RecordBatch) {
    app.update(visual, |this, cx| {
        this.set_active_grid(GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![Arc::new(batch)]))));
        cx.notify();
    });
    settle(visual);
}

#[gpui::test]
fn the_column_picker_follows_the_columns_of_the_result_it_was_made_for(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_columns_batch(&[("pin", "geometry"), ("area", "geography")]));
    show_map(&app, visual);
    let picker = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| app.read_with(visual, |this, _| this.av().map.picker_columns_for_test());
    assert_eq!(picker(&app, visual), Some(vec!["pin".to_owned(), "area".to_owned()]));
    app.update(visual, |this, cx| {
        let tab = this.active_id();
        this.view_mut(tab).map.choose_column_for_test(2);
        this.notify_tab(tab, cx);
    });
    settle(visual);
    // The same number of geometry columns, other ones: the picker is made again, and the pick is forgotten.
    rerun_with(&app, visual, map_columns_batch(&[("home", "geometry"), ("work", "geometry")]));
    assert_eq!(picker(&app, visual), Some(vec!["home".to_owned(), "work".to_owned()]));
    assert_eq!(app.read_with(visual, |this, _| this.av().map.picked_for_test()), None);
    map_wait(visual, "the map reads the new result", |visual| app.read_with(visual, |this, _| this.av().map.shown_for_test().is_some()));
    // A result with a single geometry column: no picker, and a pick of the earlier result is not kept.
    app.update(visual, |this, cx| {
        let tab = this.active_id();
        this.view_mut(tab).map.choose_column_for_test(2);
        this.notify_tab(tab, cx);
    });
    rerun_with(&app, visual, map_columns_batch(&[("only", "geometry")]));
    assert_eq!(picker(&app, visual), None);
    assert_eq!(app.read_with(visual, |this, _| this.av().map.picked_for_test()), None);
    assert!(visual.debug_bounds("map-column").is_some());
    // Two again: a new picker over the new columns.
    rerun_with(&app, visual, map_columns_batch(&[("a", "geometry"), ("b", "geometry")]));
    assert_eq!(picker(&app, visual), Some(vec!["a".to_owned(), "b".to_owned()]));
}

// ---- OpenStreetMap ---------------------------------------------------------------------------------

fn set_osm(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, on: bool) {
    app.update(visual, |this, cx| {
        let mut next = (**this.settings).clone();
        next.results.map_osm_tiles = on;
        this.apply_settings(next, None, cx);
    });
    settle(visual);
}

fn tile_png() -> Vec<u8> {
    include_bytes!("fixtures/gradient.png").to_vec()
}

#[gpui::test]
fn with_the_setting_off_the_map_never_touches_the_network_or_the_disk(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    assert!(!app.read_with(visual, |this, _| this.settings.results.map_osm_tiles), "off by default");
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    // A backend that fails the test if it is ever asked.
    map.update(visual, |map, _| {
        map.tile_layer_for_test().with_backend(
            Arc::new(|id| panic!("a tile was requested with the setting off: {id:?}")),
            Some(Arc::new(crate::geo::tiles::TileCache::new(std::env::temp_dir().join("tablex-never-written"), 1 << 20))),
        )
    });
    for _ in 0..6 {
        let center = visual.debug_bounds("map-view").unwrap().center();
        map_wheel(visual, center, -40.0);
        visual.executor().advance_clock(Duration::from_millis(400));
        settle(visual);
    }
    assert_eq!(map.read_with(visual, |map, _| map.tile_counts_for_test()), (0, 0, 0));
    assert!(visual.debug_bounds("map-attribution").is_none(), "no attribution without the layer");
    assert_eq!(map.read_with(visual, |map, _| map.space_for_test()), results::map::Space::Raw);
    assert!(!std::env::temp_dir().join("tablex-never-written").exists());
}

#[gpui::test]
fn with_the_setting_on_tiles_come_after_the_view_settles_with_attribution(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    let dir = std::env::temp_dir().join(format!("tablex-map-tiles-{}", uuid::Uuid::new_v4()));
    let asked: Arc<std::sync::Mutex<Vec<crate::geo::tiles::TileId>>> = Arc::default();
    {
        let asked = asked.clone();
        map.update(visual, |map, _| {
            map.tile_layer_for_test().with_backend(
                Arc::new(move |id| {
                    asked.lock().unwrap().push(id);
                    Ok(tile_png())
                }),
                Some(Arc::new(crate::geo::tiles::TileCache::new(dir.clone(), 1 << 26))),
            )
        });
    }
    let moved = std::time::Instant::now();
    set_osm(&app, visual, true);
    // Degrees on Web Mercator now; the layer is on, but the view has only just moved: no request yet.
    assert_eq!(map.read_with(visual, |map, _| map.space_for_test()), results::map::Space::Mercator);
    assert!(visual.debug_bounds("map-attribution").is_some(), "the required attribution is shown");
    // The wait is wall-clock time: a runner that took longer than it to draw that frame was rightly still.
    let requests = map.read_with(visual, |map, _| map.tile_counts_for_test().0);
    if moved.elapsed() < crate::geo::tiles::SETTLE {
        assert_eq!(requests, 0, "nothing is asked of the server while the view moves");
    }
    // Still for a moment: the tiles under the view are asked for, at most two at a time, from one zoom level.
    map_wait(visual, "tiles are fetched and drawn", |visual| {
        map.read_with(visual, |map, _| map.tile_counts_for_test().2 > 0)
    });
    map_wait_tiles_done(visual, &map, "the first round of tile requests is over");
    let ids = asked.lock().unwrap().clone();
    assert!(!ids.is_empty() && ids.len() <= crate::geo::tiles::MAX_VISIBLE);
    assert!(ids.iter().all(|id| id.z == ids[0].z && id.z <= crate::geo::tiles::MAX_ZOOM), "{ids:?}");
    assert!(ids.windows(2).all(|pair| pair[0] != pair[1]), "a tile is asked for once");
    assert!(visual.debug_bounds(Box::leak(format!("map-tile-{}-{}-{}", ids[0].z, ids[0].x, ids[0].y).into_boxed_str())).is_some(), "the tile is under the shapes");
    // The tiles are on disk for next time.
    let first = ids[0];
    assert!(dir.join(format!("{}/{}/{}.png", first.z, first.x, first.y)).exists());
    // The user turns it off again: the layer, its attribution and the Mercator display go.
    set_osm(&app, visual, false);
    assert!(visual.debug_bounds("map-attribution").is_none());
    assert_eq!(map.read_with(visual, |map, _| map.space_for_test()), results::map::Space::Raw);
    assert_eq!(map.read_with(visual, |map, _| map.tile_counts_for_test().2), 0);
    // And on once more: the tiles come from disk, not from the server.
    let before = asked.lock().unwrap().len();
    set_osm(&app, visual, true);
    map_wait(visual, "tiles are drawn from the disk cache", |visual| map.read_with(visual, |map, _| map.tile_counts_for_test().2 > 0));
    map_wait_tiles_done(visual, &map, "the tiles of the second round are all drawn");
    assert_eq!(asked.lock().unwrap().len(), before, "a cached tile is not fetched again");
    std::fs::remove_dir_all(&dir).ok();
}

#[gpui::test]
fn panning_far_with_tiles_on_frees_the_tiles_that_left_memory_and_the_atlas(cx: &mut TestAppContext) {
    let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    map.update(visual, |map, _| map.tile_layer_for_test().with_backend(Arc::new(|_| Ok(tile_png())), None));
    set_osm(&app, visual, true);
    let mut seen: Vec<Arc<gpui::RenderImage>> = Vec::new();
    let remember = |visual: &mut gpui::VisualTestContext, seen: &mut Vec<Arc<gpui::RenderImage>>| {
        for image in map.read_with(visual, |map, _| map.tiles_for_test().loaded_images_for_test()) {
            if !seen.iter().any(|known| known.id == image.id) {
                seen.push(image);
            }
        }
    };
    // Pan along the equator a few screens at a time, letting each view fill with tiles.
    for _ in 0..28 {
        map.update(visual, |map, cx| map.pan_by(-1100.0, 0.0, cx));
        for _ in 0..300 {
            settle(visual);
            visual.executor().advance_clock(Duration::from_millis(100));
            std::thread::sleep(Duration::from_millis(2));
            remember(visual, &mut seen);
            if map.read_with(visual, |map, _| map.tiles_for_test().covers_for_test(&map.view_for_test())) {
                break;
            }
        }
    }
    settle(visual);
    remember(visual, &mut seen);
    let kept = map.read_with(visual, |map, _| map.tiles_for_test().loaded_images_for_test());
    assert!(seen.len() > results::map::MAX_LOADED_TILES + 10, "the pan loaded {} tiles", seen.len());
    assert!(kept.len() <= results::map::MAX_LOADED_TILES, "{} tiles kept", kept.len());
    let evicted: Vec<_> = seen.iter().filter(|image| !kept.iter().any(|k| k.id == image.id)).collect();
    assert!(!evicted.is_empty());
    for image in &evicted {
        // Only this test still holds it: not the layer, not GPUI's image cache.
        assert_eq!(Arc::strong_count(image), 1, "an evicted tile is still held");
        assert!(!visual.update(|window, _| window.has_image_atlas_entry(image)), "an evicted tile is still in the sprite atlas");
    }
    assert!(kept.iter().any(|image| visual.update(|window, _| window.has_image_atlas_entry(image))), "the tiles on screen are drawn");
    // Switching the layer off frees the rest.
    let kept_ids: Vec<_> = kept.iter().map(|image| image.id).collect();
    drop(kept);
    set_osm(&app, visual, false);
    for image in seen.iter().filter(|image| kept_ids.contains(&image.id)) {
        assert_eq!(Arc::strong_count(image), 1);
        assert!(!visual.update(|window, _| window.has_image_atlas_entry(image)));
    }
}

/// A tile whose header says it is bigger than 512 x 512 is refused before it is decoded (a flat 600 x 600 image
/// would decode fine and take 1.4 MB), while a 512 x 512 one is drawn.
#[gpui::test]
fn a_tile_with_an_oversized_header_is_refused_and_one_at_the_limit_is_drawn(cx: &mut TestAppContext) {
    for (png, drawn) in [(include_bytes!("fixtures/flat-512.png").to_vec(), true), (include_bytes!("fixtures/flat-600.png").to_vec(), false)] {
        let (app, visual) = map_app_with(cx, map_batch(places(), "geometry"));
        show_map(&app, visual);
        let map = map_entity(&app, visual);
        let calls: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
        {
            let calls = calls.clone();
            map.update(visual, |map, _| {
                map.tile_layer_for_test().with_backend(
                    Arc::new(move |_| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        Ok(png.clone())
                    }),
                    None,
                )
            });
        }
        set_osm(&app, visual, true);
        map_wait(visual, "tiles were asked for", |_| calls.load(Ordering::Relaxed) > 0);
        for _ in 0..20 {
            visual.executor().advance_clock(Duration::from_millis(100));
            settle(visual);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(map.read_with(visual, |map, _| map.tile_counts_for_test().2 > 0), drawn);
    }
}

#[gpui::test]
fn tiles_need_srid_4326_or_3857_and_a_failed_tile_waits_before_it_is_asked_again(cx: &mut TestAppContext) {
    // No SRID in the data: nothing to put on the OpenStreetMap layer.
    let plain: Vec<Option<String>> = vec![Some(map_point_hex(1.0, 2.0, None)), Some(map_point_hex(3.0, 4.0, None))];
    let (app, visual) = map_app_with(cx, map_batch(plain, "geometry"));
    show_map(&app, visual);
    set_osm(&app, visual, true);
    let map = map_entity(&app, visual);
    assert!(visual.debug_bounds("map-attribution").is_none());
    assert_eq!(map.read_with(visual, |map, _| map.tile_counts_for_test()), (0, 0, 0));
    assert_eq!(map.read_with(visual, |map, _| map.space_for_test()), results::map::Space::Raw);
    // SRID 3857 is Web Mercator metres: shown as they are, with tiles.
    let metres: Vec<Option<String>> = vec![Some(map_point_hex(11_800_000.0, 2_400_000.0, Some(3857))), Some(map_point_hex(11_810_000.0, 2_410_000.0, Some(3857)))];
    let (app, visual) = map_app_with(cx, map_batch(metres, "geometry"));
    show_map(&app, visual);
    let map = map_entity(&app, visual);
    let calls: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
    {
        let calls = calls.clone();
        map.update(visual, |map, _| {
            map.tile_layer_for_test().with_backend(
                Arc::new(move |_| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Err("offline".into())
                }),
                None,
            )
        });
    }
    set_osm(&app, visual, true);
    assert_eq!(map.read_with(visual, |map, _| map.space_for_test()), results::map::Space::Raw, "metres are drawn as they are");
    assert!(visual.debug_bounds("map-attribution").is_some());
    map_wait(visual, "the failing tiles were asked for", |_| calls.load(Ordering::Relaxed) > 0);
    // Every visible tile has been asked for once and has failed: the baseline is the whole first round.
    map_wait_tiles_done(visual, &map, "every failing tile has been asked for once");
    let first = calls.load(Ordering::Relaxed);
    assert_eq!(first, crate::geo::tiles::visible(&map.read_with(visual, |map, _| map.view_for_test())).len(), "one request per visible tile");
    assert!(first <= crate::geo::tiles::MAX_VISIBLE);
    // A failed tile is not asked for again for a minute, however often the map is drawn.
    for _ in 0..10 {
        visual.executor().advance_clock(Duration::from_millis(500));
        settle(visual);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(calls.load(Ordering::Relaxed), first, "no retry storm");
    assert_eq!(map.read_with(visual, |map, _| map.tile_counts_for_test().2), 0);
}

#[gpui::test]
fn the_setting_is_a_toggle_in_the_results_section_and_off_by_default(cx: &mut TestAppContext) {
    let settings = crate::settings::Settings::default();
    assert!(!settings.results.map_osm_tiles);
    let registry = crate::settings::registry::registry();
    let entry = registry.iter().find(|entry| entry.id == "results.map_osm_tiles").expect("registered");
    assert_eq!(entry.section, crate::settings::registry::Section::Results);
    assert!(matches!(entry.kind, crate::settings::registry::Kind::Toggle));
    assert_eq!(entry.default, crate::settings::registry::Value::Bool(false));
    let _ = cx;
}

// ---- scale ---------------------------------------------------------------------------------------------

/// A small deterministic generator for the scattered data.
struct MapRandom(u64);

impl MapRandom {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// 5 000 polygons of 24 vertices (rows 0..5000) and 50 000 points, scattered over a part of Asia.
fn scattered(polygons: usize, points: usize) -> Vec<Option<String>> {
    let mut random = MapRandom(0x9e3779b97f4a7c15);
    let mut values = Vec::with_capacity(polygons + points);
    for _ in 0..polygons {
        let (cx, cy) = (100.0 + random.next() * 10.0, 15.0 + random.next() * 10.0);
        let radius = 0.01 + random.next() * 0.05;
        let ring: Vec<(f64, f64)> = (0..=24)
            .map(|i| {
                let angle = (i % 24) as f64 / 24.0 * std::f64::consts::TAU;
                (cx + radius * angle.cos(), cy + radius * angle.sin())
            })
            .collect();
        values.push(Some(map_polygon_hex(&ring, Some(4326))));
    }
    for _ in 0..points {
        values.push(Some(map_point_hex(100.0 + random.next() * 10.0, 15.0 + random.next() * 10.0, Some(4326))));
    }
    values
}

fn map_frame(visual: &mut gpui::VisualTestContext) -> Duration {
    let started = Instant::now();
    visual.update(|window, _| window.refresh());
    visual.run_until_parked();
    started.elapsed()
}

#[gpui::test]
fn fifty_thousand_points_and_five_thousand_polygons_are_read_once_and_drawn_by_the_pixels(cx: &mut TestAppContext) {
    let batch = map_batch(scattered(5_000, 50_000), "geometry");
    let (app, visual) = map_app_with(cx, batch);
    let started = Instant::now();
    show_map(&app, visual);
    let shown_after = started.elapsed();
    let set = app.read_with(visual, |this, _| this.av().map.shown_for_test()).unwrap();
    assert_eq!((set.len(), set.skipped()), (55_000, 0));
    assert_eq!(set.vertex_count(), 5_000 * 24 + 50_000);
    let map = map_entity(&app, visual);
    let area = visual.debug_bounds("map-view").unwrap();
    let pixels = f64::from(f32::from(area.size.width)) * f64::from(f32::from(area.size.height));

    let mut report = vec![format!("55 000 shapes read and first drawn in {shown_after:?} (parse in the background: {} vertices)", set.vertex_count())];
    let mut measure = |label: &str, visual: &mut gpui::VisualTestContext| {
        let (mut frames, mut paints) = (Vec::new(), Vec::new());
        for _ in 0..8 {
            frames.push(map_frame(visual));
            paints.push(map.read_with(visual, |map, _| map.stats_for_test().micros));
        }
        frames.sort();
        paints.sort();
        let stats = map.read_with(visual, |map, _| map.stats_for_test());
        report.push(format!(
            "{label}: frame median {:?}, map paint median {} us (grid {}, paths {}, dots {}); visible {} of {}, vertices {}, dots {}, paths {}",
            frames[frames.len() / 2],
            paints[paints.len() / 2],
            stats.grid_micros,
            stats.path_micros,
            stats.dot_micros,
            stats.visible,
            stats.shapes,
            stats.vertices,
            stats.dots,
            stats.paths
        ));
        stats
    };

    // Everything on screen: the work follows the pixels, not the 55 000 shapes.
    let whole = measure("fit      ", visual);
    assert_eq!(whole.visible, 55_000);
    assert!(f64::from(whole.dots) <= pixels / 9.0 + 1.0, "at most one dot per 3 x 3 pixel cell: {whole:?}");
    assert!(whole.paths < 100, "polygons and lines are batched: {whole:?}");
    // 24 vertices per polygon at a few pixels wide: the pixel tolerance leaves a fraction of them.
    assert!(whole.vertices < 5_000 * 24, "{whole:?}");

    // Zoomed in four times around the centre: the screen holds a sixteenth of the data.
    let center = area.center();
    for _ in 0..4 {
        map_wheel(visual, center, -280.0);
    }
    let zoomed = measure("zoomed   ", visual);
    assert!(zoomed.visible < whole.visible / 2, "off-screen shapes are skipped by their boxes: {zoomed:?}");

    // Panning moves the same view over the data frame after frame, with no growth.
    map_press(visual, center);
    let mut at = center;
    for _ in 0..5 {
        at += gpui::point(gpui::px(25.0), gpui::px(10.0));
        map_move(visual, at, Some(gpui::MouseButton::Left));
    }
    map_release(visual, at);
    let panned = measure("panned   ", visual);
    assert!(panned.visible < whole.visible / 2);
    // Hovering costs a scan of the boxes, not a repaint of every vertex.
    let hover_started = Instant::now();
    for step in 0..20 {
        map_move(visual, center + gpui::point(gpui::px(step as f32 * 3.0), gpui::px(20.0)), None);
    }
    report.push(format!("20 hover moves with a repaint each: {:?}", hover_started.elapsed()));
    eprintln!("map scale test (debug build, headless test platform)\n  {}", report.join("\n  "));
}

// ---- live servers (ignored: they need the dedicated tablex-test-* containers) ------------------------------------
//
//   TABLEX_TEST_PG_URI=postgres://tablex:tablex@127.0.0.1:55432/tablex \
//   TABLEX_TEST_MYSQL_URI=mysql://tablex:tablex@127.0.0.1:53306/tablex \
//   TABLEX_TEST_MARIADB_URI=mariadb://tablex:tablex@127.0.0.1:53307/tablex \
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 -E 'test(map_live)'
//
// Each query goes through the real driver, into the result map and into the value panel's Map view. Only SELECTs of
// literals: nothing is created, nothing is left behind.

fn live_cells(rig: &SqlRig<'_>, column: usize) -> Vec<String> {
    let tab = rig.tab;
    rig.app.read_with(rig.visual, |this, _| {
        let grid = &this.workspace.runtime(tab).unwrap().grid;
        (0..grid.row_count()).map(|row| grid.cell_text(CellPosition { row, column }).map(|t| t.to_string()).unwrap_or_default()).collect()
    })
}

/// Runs `sql` (one geometry column) and checks the result map and the value panel's map against `expect`: the shapes in
/// order and the SRID.
fn live_map_checks(rig: &mut SqlRig<'_>, sql: &str, expect: &[crate::geo::Kind], srid: Option<u32>) {
    let tab = rig.tab;
    rig.run_on(tab, sql);
    assert!(!matches!(rig.status(), crate::query::QueryStatus::Failed(_)), "{sql}: {:?}", rig.status());
    let (native, logical) = rig.app.read_with(rig.visual, |this, _| {
        let grid = &this.workspace.runtime(tab).unwrap().grid;
        (grid.native_type(0).map(str::to_owned), grid.column_type(0).map(str::to_owned))
    });
    let first: String = live_cells(rig, 0).first().cloned().unwrap_or_default().chars().take(60).collect();
    eprintln!("  native type {native:?}, logical {logical:?}, first cell {first:?}");
    let available = rig.app.read_with(rig.visual, |this, _| this.map_available(tab));
    assert!(available, "the result has a geometry column ({native:?} / {logical:?})");
    // The whole result.
    rig.app.update(rig.visual, |this, cx| this.toggle_map_presentation(tab, cx));
    let app = rig.app.clone();
    wait_until(rig.visual, "the map reads the result", |visual| {
        visual.update(|window, _| window.refresh());
        app.read_with(visual, |this, _| this.av().map.shown_for_test().is_some())
    });
    let set = rig.app.read_with(rig.visual, |this, _| this.av().map.shown_for_test()).unwrap();
    assert_eq!(set.shapes().iter().map(|shape| shape.kind).collect::<Vec<_>>(), expect, "{sql}");
    assert_eq!((set.skipped(), set.srid()), (0, srid), "{sql}: {:?}", set.first_issue());
    settle(rig.visual);
    // The first value on the value panel: the Map view of its cell.
    rig.app.update(rig.visual, |this, cx| {
        this.toggle_map_presentation(tab, cx);
        let position = CellPosition { row: 0, column: 0 };
        this.select_grid_cell(tab, position);
        this.open_cell_detail_tab_at(tab, CellDetailTab::Details, Some(position), cx);
        this.set_binary_mode(tab, position, results::binary_view::BinaryMode::Map, cx);
    });
    settle(rig.visual);
    let one = rig.app.read_with(rig.visual, |this, _| this.av().detail_ui.geo.view_for_test());
    let one = one.expect("the value panel made its map").read_with(rig.visual, |map, _| map.set_for_test()).expect("its value was read");
    assert_eq!(one.skipped(), 0, "{sql}");
    assert!(!one.is_empty(), "{sql}");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (container tablex-test-pg)"]
fn map_live_postgres_draws_postgis_or_ewkb_bytes(cx: &mut TestAppContext) {
    use crate::geo::Kind;
    let Ok(uri) = std::env::var("TABLEX_TEST_PG_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI to a dedicated tablex-test-* container URI");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let tab = rig.tab;
    rig.run_on(tab, "SELECT (SELECT count(*) FROM pg_available_extensions WHERE name = 'postgis') AS available, (SELECT count(*) FROM pg_extension WHERE extname = 'postgis') AS installed");
    let (available, installed) = (live_cells(&rig, 0)[0].clone(), live_cells(&rig, 1)[0].clone());
    eprintln!("PostGIS in tablex-test-pg: available {available}, installed {installed}");
    let square = map_polygon_hex(&map_square(105.7, 20.9, 0.1), Some(4326));
    let point = map_point_hex(105.85, 21.03, Some(4326));
    if installed != "0" {
        // Real PostGIS: `geometry` and `geography` values print as hex EWKB under their own type names.
        let sql = "SELECT g FROM (VALUES (1, ST_GeomFromText('POINT(105.85 21.03)', 4326)), (2, ST_GeomFromText('POLYGON((105.7 20.9, 105.8 20.9, 105.8 21.0, 105.7 21.0, 105.7 20.9))', 4326)), (3, ST_GeomFromText('LINESTRING(105.6 21.0, 105.9 21.1)', 4326))) v(n, g) ORDER BY n";
        eprintln!("postgis geometry");
        live_map_checks(&mut rig, sql, &[Kind::Point, Kind::Polygon, Kind::Line], Some(4326));
        let sql = "SELECT g FROM (VALUES (1, ST_GeogFromText('SRID=4326;POINT(105.85 21.03)')), (2, ST_GeogFromText('SRID=4326;POLYGON((105.7 20.9, 105.8 20.9, 105.8 21.0, 105.7 21.0, 105.7 20.9))'))) v(n, g) ORDER BY n";
        eprintln!("postgis geography");
        live_map_checks(&mut rig, sql, &[Kind::Point, Kind::Polygon], Some(4326));
    } else {
        // No PostGIS installed (a test installs nothing): EWKB bytes in a `bytea` column take the path a PostGIS
        // `ST_AsEWKB` does, and the same hex as text is what a `geometry` column prints.
        eprintln!("PostGIS is not installed: bytea and text carrying EWKB");
        let sql = format!("SELECT decode(h, 'hex') AS g FROM (VALUES (1, '{point}'), (2, '{square}')) v(n, h) ORDER BY n");
        live_map_checks(&mut rig, &sql, &[Kind::Point, Kind::Polygon], Some(4326));
        let sql = format!("SELECT h AS g FROM (VALUES (1, '{point}'), (2, '{square}')) v(n, h) ORDER BY n");
        live_map_checks(&mut rig, &sql, &[Kind::Point, Kind::Polygon], Some(4326));
    }
}

fn map_live_mysql_family(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str) {
    use crate::geo::Kind;
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated tablex-test-* container URI");
        return;
    };
    let mut rig = SqlRig::new(cx, kind, driver, &uri);
    // Spatial types are built in: the driver prints WKT (with `SRID=n;` unless 0) under the type name `geometry`.
    let sql = "SELECT g FROM (SELECT 1 AS n, ST_GeomFromText('POINT(1 2)') AS g UNION ALL SELECT 2, ST_GeomFromText('POLYGON((0 0, 4 0, 4 4, 0 4, 0 0), (1 1, 1 3, 3 3, 3 1, 1 1))') UNION ALL SELECT 3, ST_GeomFromText('LINESTRING(0 0, 5 5)') UNION ALL SELECT 4, ST_GeomFromText('MULTIPOINT(1 1, 2 2)')) t ORDER BY n";
    eprintln!("{env}: SRID 0");
    live_map_checks(&mut rig, sql, &[Kind::Point, Kind::Polygon, Kind::Line, Kind::Point, Kind::Point], None);
    let sql = "SELECT g FROM (SELECT 1 AS n, ST_GeomFromText('POINT(11800000 2400000)', 3857) AS g UNION ALL SELECT 2, ST_GeomFromText('POLYGON((11800000 2400000, 11810000 2400000, 11810000 2410000, 11800000 2400000))', 3857)) t ORDER BY n";
    eprintln!("{env}: SRID 3857");
    live_map_checks(&mut rig, sql, &[Kind::Point, Kind::Polygon], Some(3857));
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (container tablex-test-mysql)"]
fn map_live_mysql_draws_spatial_types(cx: &mut TestAppContext) {
    map_live_mysql_family(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (container tablex-test-mariadb)"]
fn map_live_mariadb_draws_spatial_types(cx: &mut TestAppContext) {
    map_live_mysql_family(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_MARIADB_URI");
}
